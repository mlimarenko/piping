//! Typed Zabbix 7+ provisioning contract and desired-state resolution.
//!
//! A policy is a sparse, typed overlay. Policies are combined from the broadest
//! scope to the most specific one (`global < tenant < site < role < object`):
//! scalar fields are replaced by the most specific value, managed collections
//! apply explicit add/remove operations in that order, and mappings (tags,
//! macros, inventory fields) keep a per-key override plus an explicit removal
//! list. The result is one [`DesiredZabbixHost`]; the writer compares it with
//! the real Zabbix host and applies only the delta it owns.
//!
//! Secrets never enter a policy or its hash: SNMP authentication, PSK and
//! secret macros are named-secret references resolved immediately before the
//! provider call.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const PROVISIONING_SCOPE_TYPES: &[&str] = &[
    "global",
    "tenant",
    "site",
    "role",
    "device",
    "virtual_machine",
];
pub const TEMPLATE_REMOVAL_MODES: &[&str] = &["keep", "unlink", "clear"];
pub const INTERFACE_ROLES: &[&str] = &["agent", "snmp", "jmx", "ipmi"];
pub const INVENTORY_MODES: &[&str] = &["disabled", "manual"];
pub const MAX_COLLECTION_ITEMS: usize = 200;
pub const MAX_MACROS: usize = 200;
pub const MAX_TAGS: usize = 100;
pub const MAX_NAME_LEN: usize = 255;
pub const MAX_TEMPLATE_LEN: usize = 1024;

/// Reserved tag namespace used for ownership markers. A policy may not set or
/// remove these names.
pub const OWNERSHIP_TAG_PREFIX: &str = "piping.";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CollectionSpec {
    #[serde(default)]
    pub add: Vec<String>,
    #[serde(default)]
    pub remove: Vec<String>,
}

impl CollectionSpec {
    fn is_empty(&self) -> bool {
        self.add.is_empty() && self.remove.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TagSpec {
    pub tag: String,
    #[serde(default)]
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MacroSpec {
    pub key: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub secret_ref: Option<Uuid>,
    /// Zabbix macro type: `0` text, `1` secret text, `2` vault. Secret refs
    /// force `1`; a plain value cannot claim to be secret.
    #[serde(default)]
    pub macro_type: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SnmpSpec {
    /// `1`, `2` or `3`.
    pub version: String,
    /// Zabbix macro reference (for example `{$SNMP_COMMUNITY}`) used as the
    /// community. Literal community text is rejected; use
    /// `community_secret_ref` for an actual named secret.
    #[serde(default)]
    pub community_macro_ref: Option<String>,
    #[serde(default)]
    pub community_secret_ref: Option<Uuid>,
    #[serde(default)]
    pub security_name: Option<String>,
    /// Zabbix security level: `0` no auth/no priv, `1` auth/no priv,
    /// `2` auth/priv.
    #[serde(default)]
    pub security_level: Option<i64>,
    #[serde(default)]
    pub auth_protocol: Option<i64>,
    #[serde(default)]
    pub auth_passphrase_secret_ref: Option<Uuid>,
    #[serde(default)]
    pub priv_protocol: Option<i64>,
    #[serde(default)]
    pub priv_passphrase_secret_ref: Option<Uuid>,
    #[serde(default)]
    pub context_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct InterfaceSpec {
    /// `agent`, `snmp`, `jmx` or `ipmi`.
    pub role: String,
    /// When true and `ip` is absent, the object's primary address is used.
    #[serde(default = "default_true")]
    pub use_ip: bool,
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default)]
    pub dns: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub snmp: Option<SnmpSpec>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct InventorySpec {
    /// `disabled` or `manual`.
    pub mode: String,
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
    #[serde(default)]
    pub remove: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TlsSpec {
    /// Zabbix `tls_connect`: `1` unencrypted, `2` PSK, `4` certificate.
    #[serde(default)]
    pub connect: Option<i64>,
    /// Zabbix `tls_accept`: a bit mask of `1`, `2` and `4`.
    #[serde(default)]
    pub accept: Option<i64>,
    #[serde(default)]
    pub issuer: Option<String>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub psk_identity: Option<String>,
    #[serde(default)]
    pub psk_secret_ref: Option<Uuid>,
}

impl TlsSpec {
    fn is_empty(&self) -> bool {
        self.connect.is_none()
            && self.accept.is_none()
            && self.issuer.is_none()
            && self.subject.is_none()
            && self.psk_identity.is_none()
            && self.psk_secret_ref.is_none()
    }
}

/// Where Zabbix monitors the host. Exactly one choice is active; a more
/// specific policy replaces the broader one atomically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CollectorChoice {
    Server,
    Proxy { proxy: String },
    ProxyGroup { proxy_group: String },
}

impl Default for CollectorChoice {
    fn default() -> Self {
        Self::Server
    }
}

/// One sparse policy overlay. `None` means "inherit the broader scope".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicySpec {
    #[serde(default)]
    pub display_name_template: Option<String>,
    #[serde(default)]
    pub host_enabled: Option<bool>,
    #[serde(default)]
    pub groups: Option<CollectionSpec>,
    #[serde(default)]
    pub templates: Option<CollectionSpec>,
    #[serde(default)]
    pub interfaces: Option<Vec<InterfaceSpec>>,
    #[serde(default)]
    pub collector: Option<CollectorChoice>,
    #[serde(default)]
    pub tags: Option<Vec<TagSpec>>,
    #[serde(default)]
    pub tag_remove: Vec<String>,
    #[serde(default)]
    pub macros: Option<Vec<MacroSpec>>,
    #[serde(default)]
    pub macro_remove: Vec<String>,
    #[serde(default)]
    pub inventory: Option<InventorySpec>,
    #[serde(default)]
    pub inventory_remove: Vec<String>,
    #[serde(default)]
    pub tls: Option<TlsSpec>,
    #[serde(default)]
    pub template_removal: Option<String>,
    #[serde(default)]
    pub auto_create_groups: Option<bool>,
    #[serde(default)]
    pub group_name_template: Option<String>,
}

/// Effective desired host after every matching policy is applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredZabbixHost {
    pub name: String,
    pub enabled: bool,
    pub groups: Vec<String>,
    pub templates: Vec<String>,
    pub interfaces: Vec<InterfaceSpec>,
    pub collector: CollectorChoice,
    pub tags: Vec<TagSpec>,
    pub macros: Vec<MacroSpec>,
    pub inventory: Option<InventorySpec>,
    pub tls: TlsSpec,
    pub template_removal: String,
    pub auto_create_groups: bool,
    pub group_name_template: Option<String>,
}

/// Inventory facts a policy resolves against. UUID identity is canonical;
/// names and addresses are only resolved values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryFacts {
    pub kind: String,
    pub object_id: Uuid,
    pub name: String,
    pub primary_ip: Option<String>,
    pub site_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub enabled: bool,
}

impl InventoryFacts {
    fn scope_matches(&self, scope_type: &str, scope_id: Option<Uuid>) -> bool {
        match scope_type {
            "global" => true,
            "tenant" => scope_id.is_some() && scope_id == self.tenant_id,
            "site" => scope_id.is_some() && scope_id == self.site_id,
            "role" => scope_id.is_some() && scope_id == self.role_id,
            "device" => self.kind == "device" && scope_id == Some(self.object_id),
            "virtual_machine" => self.kind == "virtual_machine" && scope_id == Some(self.object_id),
            _ => false,
        }
    }

    fn scope_rank(scope_type: &str) -> u8 {
        match scope_type {
            "global" => 0,
            "tenant" => 1,
            "site" => 2,
            "role" => 3,
            "device" | "virtual_machine" => 4,
            _ => u8::MAX,
        }
    }
}

/// A policy row as loaded from storage, already validated.
#[derive(Debug, Clone)]
pub struct PolicyLayer {
    pub id: Uuid,
    pub scope_type: String,
    pub scope_id: Option<Uuid>,
    pub enabled: bool,
    pub writer_enabled: bool,
    pub revision: i64,
    pub spec: PolicySpec,
}

#[derive(Debug, Clone)]
pub struct ResolvedPolicy {
    pub desired: DesiredZabbixHost,
    pub writer_enabled: bool,
    pub policy_revision: i64,
    pub matching_policy_ids: Vec<Uuid>,
}

/// Resolve every matching policy into one desired host.
///
/// An object with no enabled policy has no desired state; that is not an error.
pub fn resolve_desired_host(
    facts: &InventoryFacts,
    policies: &[PolicyLayer],
) -> Result<Option<ResolvedPolicy>, String> {
    let mut matching: Vec<&PolicyLayer> = policies
        .iter()
        .filter(|policy| policy.enabled && facts.scope_matches(&policy.scope_type, policy.scope_id))
        .collect();
    if matching.is_empty() {
        return Ok(None);
    }
    matching.sort_by_key(|policy| {
        (
            InventoryFacts::scope_rank(&policy.scope_type),
            policy.revision,
            policy.id,
        )
    });

    let mut display_name = None;
    let mut enabled = None;
    let mut groups = CollectionState::default();
    let mut templates = CollectionState::default();
    let mut interfaces: Option<Vec<InterfaceSpec>> = None;
    let mut collector = None;
    let mut tags = BTreeMap::<String, TagSpec>::new();
    let mut tag_remove = BTreeSet::new();
    let mut macros = BTreeMap::<String, MacroSpec>::new();
    let mut macro_remove = BTreeSet::new();
    let mut inventory_mode = None;
    let mut inventory_fields = BTreeMap::new();
    let mut inventory_remove = BTreeSet::new();
    let mut tls = TlsSpec {
        connect: None,
        accept: None,
        issuer: None,
        subject: None,
        psk_identity: None,
        psk_secret_ref: None,
    };
    let mut template_removal = None;
    let mut auto_create_groups = None;
    let mut group_name_template = None;
    let mut writer_enabled = false;
    let mut policy_revision = 0i64;
    let mut matching_policy_ids = Vec::with_capacity(matching.len());

    for policy in matching {
        let spec = &policy.spec;
        writer_enabled |= policy.writer_enabled;
        policy_revision = policy_revision.max(policy.revision);
        matching_policy_ids.push(policy.id);
        if let Some(value) = &spec.display_name_template {
            display_name = Some(value.clone());
        }
        if let Some(value) = spec.host_enabled {
            enabled = Some(value);
        }
        if let Some(value) = &spec.groups {
            groups.apply(value);
        }
        if let Some(value) = &spec.templates {
            templates.apply(value);
        }
        if let Some(value) = &spec.interfaces {
            interfaces = Some(value.clone());
        }
        if let Some(value) = &spec.collector {
            collector = Some(value.clone());
        }
        if let Some(value) = &spec.tags {
            for tag in value {
                tags.insert(tag.tag.clone(), tag.clone());
            }
        }
        for name in &spec.tag_remove {
            tag_remove.insert(name.clone());
        }
        if let Some(value) = &spec.macros {
            for macro_spec in value {
                macros.insert(macro_spec.key.clone(), macro_spec.clone());
            }
        }
        for key in &spec.macro_remove {
            macro_remove.insert(key.clone());
        }
        if let Some(value) = &spec.inventory {
            inventory_mode = Some(value.mode.clone());
            for (key, field) in &value.fields {
                inventory_fields.insert(key.clone(), field.clone());
            }
            for key in &value.remove {
                inventory_remove.insert(key.clone());
            }
        }
        for key in &spec.inventory_remove {
            inventory_remove.insert(key.clone());
        }
        if let Some(value) = &spec.tls
            && !value.is_empty()
        {
            if value.connect.is_some() {
                tls.connect = value.connect;
            }
            if value.accept.is_some() {
                tls.accept = value.accept;
            }
            if value.issuer.is_some() {
                tls.issuer = value.issuer.clone();
            }
            if value.subject.is_some() {
                tls.subject = value.subject.clone();
            }
            if value.psk_identity.is_some() {
                tls.psk_identity = value.psk_identity.clone();
            }
            if value.psk_secret_ref.is_some() {
                tls.psk_secret_ref = value.psk_secret_ref;
            }
        }
        if let Some(value) = &spec.template_removal {
            template_removal = Some(value.clone());
        }
        if let Some(value) = spec.auto_create_groups {
            auto_create_groups = Some(value);
        }
        if let Some(value) = &spec.group_name_template {
            group_name_template = Some(value.clone());
        }
    }

    let template = display_name.unwrap_or_else(|| "{name}".to_string());
    let name = render_name_template(&template, facts)?;

    for key in &tag_remove {
        tags.remove(key);
    }
    for key in &macro_remove {
        macros.remove(key);
    }
    for key in &inventory_remove {
        inventory_fields.remove(key);
    }

    let mut interfaces = interfaces.unwrap_or_default();
    for interface in &mut interfaces {
        if interface.use_ip && interface.ip.is_none() {
            interface.ip = facts.primary_ip.clone();
        }
    }
    let inventory = inventory_mode.map(|mode| InventorySpec {
        mode,
        fields: inventory_fields,
        remove: Vec::new(),
    });

    let desired = DesiredZabbixHost {
        name,
        enabled: enabled.unwrap_or(facts.enabled),
        groups: groups.into_vec(),
        templates: templates.into_vec(),
        interfaces,
        collector: collector.unwrap_or_default(),
        tags: tags.into_values().collect(),
        macros: macros.into_values().collect(),
        inventory,
        tls,
        template_removal: template_removal.unwrap_or_else(|| "keep".to_string()),
        auto_create_groups: auto_create_groups.unwrap_or(false),
        group_name_template,
    };
    validate_desired_host(&desired)?;

    Ok(Some(ResolvedPolicy {
        desired,
        writer_enabled,
        policy_revision,
        matching_policy_ids,
    }))
}

fn render_name_template(template: &str, facts: &InventoryFacts) -> Result<String, String> {
    let rendered = template
        .replace("{name}", &facts.name)
        .replace("{uuid}", &facts.object_id.to_string())
        .replace("{address}", facts.primary_ip.as_deref().unwrap_or_default());
    let rendered = rendered.trim();
    if rendered.is_empty() {
        return Err("display_name_template rendered an empty host name".to_string());
    }
    if rendered.len() > MAX_NAME_LEN {
        return Err(format!(
            "display_name_template rendered a name longer than {MAX_NAME_LEN} characters"
        ));
    }
    Ok(rendered.to_string())
}

#[derive(Debug, Clone, Default)]
struct CollectionState {
    items: BTreeSet<String>,
}

impl CollectionState {
    fn apply(&mut self, operation: &CollectionSpec) {
        for value in &operation.add {
            self.items.insert(value.clone());
        }
        for value in &operation.remove {
            self.items.remove(value);
        }
    }

    fn into_vec(self) -> Vec<String> {
        self.items.into_iter().collect()
    }
}

fn valid_zabbix_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 20 && value.bytes().all(|b| b.is_ascii_digit())
}

fn valid_macro_key(value: &str) -> bool {
    value.len() >= 4
        && value.len() <= 128
        && value.starts_with("{$")
        && value.ends_with('}')
        && value[2..value.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_' || b == b'.')
}

fn validate_port(role: &str, port: Option<u16>) -> Result<(), String> {
    let Some(port) = port else {
        return Ok(());
    };
    let allowed = match role {
        "agent" => 1..=65535,
        "snmp" => 1..=65535,
        "jmx" => 1..=65535,
        "ipmi" => 1..=65535,
        _ => return Err(format!("unsupported interface role `{role}`")),
    };
    if !allowed.contains(&port) {
        return Err("interface port must be between 1 and 65535".to_string());
    }
    Ok(())
}

fn validate_snmp(spec: &SnmpSpec) -> Result<(), String> {
    match spec.version.as_str() {
        "1" | "2" => {
            if spec.community_macro_ref.is_some() == spec.community_secret_ref.is_some() {
                return Err(
                    "SNMP v1/v2 needs exactly one of community_macro_ref or community_secret_ref"
                        .to_string(),
                );
            }
            if let Some(macro_ref) = &spec.community_macro_ref
                && !valid_macro_key(macro_ref)
            {
                return Err(
                    "SNMP community_macro_ref must be a Zabbix macro such as {$SNMP_COMMUNITY}; literal communities belong in community_secret_ref"
                        .to_string(),
                );
            }
            if spec.security_name.is_some()
                || spec.auth_passphrase_secret_ref.is_some()
                || spec.priv_passphrase_secret_ref.is_some()
            {
                return Err("SNMP v3 fields are not valid for SNMP v1/v2".to_string());
            }
        }
        "3" => {
            if spec.community_macro_ref.is_some() || spec.community_secret_ref.is_some() {
                return Err("SNMP v1/v2 community is not valid for SNMP v3".to_string());
            }
            if spec
                .security_name
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
            {
                return Err("SNMP v3 requires security_name".to_string());
            }
            let level = spec.security_level.unwrap_or(0);
            if !(0..=2).contains(&level) {
                return Err("SNMP security_level must be 0, 1 or 2".to_string());
            }
            if level >= 1 {
                if spec.auth_protocol.is_none() {
                    return Err("SNMP v3 auth requires auth_protocol".to_string());
                }
                if spec.auth_passphrase_secret_ref.is_none() {
                    return Err("SNMP v3 auth requires auth_passphrase_secret_ref".to_string());
                }
            }
            if level >= 2 {
                if spec.priv_protocol.is_none() {
                    return Err("SNMP v3 privacy requires priv_protocol".to_string());
                }
                if spec.priv_passphrase_secret_ref.is_none() {
                    return Err("SNMP v3 privacy requires priv_passphrase_secret_ref".to_string());
                }
            }
        }
        other => return Err(format!("unsupported SNMP version `{other}`")),
    }
    Ok(())
}

/// Validate one policy overlay before it is persisted.
pub fn validate_policy_spec(spec: &PolicySpec) -> Result<(), String> {
    if let Some(template) = &spec.display_name_template {
        if template.trim().is_empty() || template.len() > MAX_TEMPLATE_LEN {
            return Err("display_name_template must be a non-empty template".to_string());
        }
        render_name_template(
            template,
            &InventoryFacts {
                kind: "device".to_string(),
                object_id: Uuid::nil(),
                name: "host".to_string(),
                primary_ip: None,
                site_id: None,
                tenant_id: None,
                role_id: None,
                enabled: true,
            },
        )?;
    }
    for collection in [spec.groups.as_ref(), spec.templates.as_ref()]
        .into_iter()
        .flatten()
    {
        if !collection.is_empty()
            && collection.add.len() + collection.remove.len() > MAX_COLLECTION_ITEMS
        {
            return Err(format!(
                "collection operation exceeds {MAX_COLLECTION_ITEMS} entries"
            ));
        }
        for value in collection.add.iter().chain(collection.remove.iter()) {
            if !valid_zabbix_id(value) {
                return Err(format!("`{value}` is not a Zabbix object id"));
            }
        }
        if collection
            .add
            .iter()
            .any(|value| collection.remove.contains(value))
        {
            return Err("a collection operation cannot add and remove the same id".to_string());
        }
    }
    if let Some(collector) = &spec.collector {
        match collector {
            CollectorChoice::Server => {}
            CollectorChoice::Proxy { proxy } if valid_zabbix_id(proxy) => {}
            CollectorChoice::ProxyGroup { proxy_group } if valid_zabbix_id(proxy_group) => {}
            CollectorChoice::Proxy { .. } | CollectorChoice::ProxyGroup { .. } => {
                return Err("collector proxy and proxy_group must be Zabbix object ids".to_string());
            }
        }
    }
    if let Some(interfaces) = &spec.interfaces {
        if interfaces.len() > 8 {
            return Err("at most 8 interfaces are managed per host".to_string());
        }
        let mut seen = BTreeSet::new();
        for interface in interfaces {
            if !INTERFACE_ROLES.contains(&interface.role.as_str()) {
                return Err(format!("unsupported interface role `{}`", interface.role));
            }
            if !seen.insert(interface.role.clone()) {
                return Err(format!("duplicate `{}` interface", interface.role));
            }
            if interface.ip.is_none() && !interface.use_ip && interface.dns.is_none() {
                return Err("interface needs an ip or dns value".to_string());
            }
            if interface.role == "snmp" {
                let Some(snmp) = &interface.snmp else {
                    return Err("SNMP interface requires SNMP details".to_string());
                };
                validate_snmp(snmp)?;
            } else if interface.snmp.is_some() {
                return Err("SNMP details are only valid for the snmp interface".to_string());
            }
            validate_port(&interface.role, interface.port)?;
        }
    }
    if let Some(tags) = &spec.tags {
        if tags.len() > MAX_TAGS {
            return Err(format!("at most {MAX_TAGS} tags are managed per host"));
        }
        let mut seen = BTreeSet::new();
        for tag in tags {
            if tag.tag.trim().is_empty() || tag.tag.len() > 255 {
                return Err("tag names must be non-empty and at most 255 characters".to_string());
            }
            if tag.tag.starts_with(OWNERSHIP_TAG_PREFIX) {
                return Err(format!(
                    "tag names starting with `{OWNERSHIP_TAG_PREFIX}` are reserved"
                ));
            }
            if !seen.insert(tag.tag.clone()) {
                return Err(format!("duplicate tag `{}`", tag.tag));
            }
        }
    }
    for name in &spec.tag_remove {
        if name.starts_with(OWNERSHIP_TAG_PREFIX) {
            return Err(format!(
                "tag names starting with `{OWNERSHIP_TAG_PREFIX}` are reserved"
            ));
        }
    }
    if let Some(macros) = &spec.macros {
        if macros.len() > MAX_MACROS {
            return Err(format!("at most {MAX_MACROS} macros are managed per host"));
        }
        let mut seen = BTreeSet::new();
        for macro_spec in macros {
            if !valid_macro_key(&macro_spec.key) {
                return Err(format!(
                    "`{}` is not a valid Zabbix macro key",
                    macro_spec.key
                ));
            }
            if !seen.insert(macro_spec.key.clone()) {
                return Err(format!("duplicate macro `{}`", macro_spec.key));
            }
            match (&macro_spec.value, macro_spec.secret_ref) {
                (Some(_), Some(_)) => {
                    return Err(format!(
                        "macro `{}` must use either value or secret_ref",
                        macro_spec.key
                    ));
                }
                (None, None) => {
                    return Err(format!(
                        "macro `{}` needs a value or secret_ref",
                        macro_spec.key
                    ));
                }
                (Some(_), None) => {
                    if macro_spec.macro_type.is_some_and(|kind| kind != 0) {
                        return Err(format!(
                            "macro `{}` has a plain value but a secret macro type",
                            macro_spec.key
                        ));
                    }
                }
                (None, Some(_)) => {
                    if macro_spec.macro_type.is_some_and(|kind| kind != 1) {
                        return Err(format!(
                            "macro `{}` uses a secret ref and must use secret macro type",
                            macro_spec.key
                        ));
                    }
                }
            }
        }
    }
    if let Some(inventory) = &spec.inventory {
        if !INVENTORY_MODES.contains(&inventory.mode.as_str()) {
            return Err(format!(
                "inventory mode must be one of: {}",
                INVENTORY_MODES.join(", ")
            ));
        }
        if inventory.fields.len() > 100 {
            return Err("at most 100 inventory fields are managed per host".to_string());
        }
    }
    if let Some(mode) = &spec.template_removal
        && !TEMPLATE_REMOVAL_MODES.contains(&mode.as_str())
    {
        return Err(format!(
            "template_removal must be one of: {}",
            TEMPLATE_REMOVAL_MODES.join(", ")
        ));
    }
    if let Some(tls) = &spec.tls {
        validate_tls(tls)?;
    }
    Ok(())
}

fn validate_tls(tls: &TlsSpec) -> Result<(), String> {
    for (name, value) in [("tls connect", tls.connect), ("tls accept", tls.accept)] {
        if let Some(value) = value {
            if name == "tls connect" && ![1, 2, 4].contains(&value) {
                return Err("tls connect must be 1, 2 or 4".to_string());
            }
            if name == "tls accept" && !(1..=7).contains(&value) {
                return Err("tls accept must be a bit mask between 1 and 7".to_string());
            }
        }
    }
    if tls.psk_identity.is_some() != tls.psk_secret_ref.is_some() {
        return Err("TLS PSK requires both psk_identity and psk_secret_ref".to_string());
    }
    if tls.connect == Some(2) || tls.accept.is_some_and(|mask| mask & 2 != 0) {
        if tls.psk_identity.is_none() {
            return Err("TLS PSK encryption requires psk_identity and psk_secret_ref".to_string());
        }
    }
    Ok(())
}

/// Validate the fully resolved host. This catches combinations that a single
/// overlay cannot see, such as a PSK reference inherited from one scope and a
/// plain connection type from another.
pub fn validate_desired_host(desired: &DesiredZabbixHost) -> Result<(), String> {
    if desired.name.trim().is_empty() || desired.name.len() > MAX_NAME_LEN {
        return Err("resolved host name must be non-empty and at most 255 characters".to_string());
    }
    if desired.groups.len() > MAX_COLLECTION_ITEMS || desired.templates.len() > MAX_COLLECTION_ITEMS
    {
        return Err("resolved group or template collection is too large".to_string());
    }
    if !TEMPLATE_REMOVAL_MODES.contains(&desired.template_removal.as_str()) {
        return Err("resolved template_removal mode is invalid".to_string());
    }
    for interface_spec in &desired.interfaces {
        let address = if interface_spec.use_ip {
            interface_spec.ip.as_deref()
        } else {
            interface_spec.dns.as_deref()
        };
        if address.is_none_or(|value| value.trim().is_empty()) {
            return Err(format!(
                "{} interface requires {}",
                interface_spec.role,
                if interface_spec.use_ip {
                    "an explicit IP or an inventory primary IP"
                } else {
                    "an explicit DNS name"
                },
            ));
        }
    }
    validate_tls(&desired.tls)?;
    Ok(())
}

/// Stable hash of the desired configuration used for idempotent no-op checks.
/// The value contains no secret material, only secret references.
pub fn desired_hash(desired: &DesiredZabbixHost) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(desired).map_err(|error| error.to_string())?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn facts() -> InventoryFacts {
        InventoryFacts {
            kind: "device".to_string(),
            object_id: Uuid::parse_str("00000000-0000-4000-8000-000000000001").unwrap(),
            name: "edge-1".to_string(),
            primary_ip: Some("192.0.2.10".to_string()),
            site_id: Some(Uuid::parse_str("00000000-0000-4000-8000-000000000002").unwrap()),
            tenant_id: None,
            role_id: Some(Uuid::parse_str("00000000-0000-4000-8000-000000000003").unwrap()),
            enabled: true,
        }
    }

    fn policy(scope: &str, spec: serde_json::Value) -> PolicyLayer {
        PolicyLayer {
            id: Uuid::new_v4(),
            scope_type: scope.to_string(),
            scope_id: match scope {
                "site" => facts().site_id,
                "role" => facts().role_id,
                _ => None,
            },
            enabled: true,
            writer_enabled: false,
            revision: 1,
            spec: serde_json::from_value(spec).unwrap(),
        }
    }

    #[test]
    fn specific_scalars_and_collection_operations_win() {
        let policies = vec![
            policy(
                "global",
                json!({"groups":{"add":["1","2"]},"templates":{"add":["10"]},"tags":[{"tag":"env","value":"prod"}],"host_enabled":true}),
            ),
            policy(
                "site",
                json!({"groups":{"add":["3"],"remove":["2"]},"templates":{"add":["11"]},"tags":[{"tag":"env","value":"stage"}]}),
            ),
            policy("role", json!({"display_name_template":"{name}.role"})),
        ];
        let resolved = resolve_desired_host(&facts(), &policies).unwrap().unwrap();
        assert_eq!(resolved.desired.name, "edge-1.role");
        assert_eq!(resolved.desired.groups, vec!["1", "3"]);
        assert_eq!(resolved.desired.templates, vec!["10", "11"]);
        assert_eq!(
            resolved.desired.tags,
            vec![TagSpec {
                tag: "env".to_string(),
                value: "stage".to_string()
            }]
        );
    }

    #[test]
    fn object_scope_only_matches_its_own_kind_and_id() {
        let other = InventoryFacts {
            object_id: Uuid::new_v4(),
            ..facts()
        };
        let policies = vec![policy("device", json!({"display_name_template":"owned"}))];
        assert!(resolve_desired_host(&other, &policies).unwrap().is_none());
    }

    #[test]
    fn interface_addresses_resolve_from_inventory_before_validation_and_hashing() {
        let policies = [policy(
            "global",
            json!({
                "interfaces":[{"role":"agent","use_ip":true,"port":10050}]
            }),
        )];
        for kind in ["device", "virtual_machine"] {
            let inventory = InventoryFacts {
                kind: kind.to_owned(),
                ..facts()
            };
            let first = resolve_desired_host(&inventory, &policies)
                .unwrap()
                .unwrap()
                .desired;
            assert_eq!(first.interfaces[0].ip.as_deref(), Some("192.0.2.10"));
            let moved = InventoryFacts {
                primary_ip: Some("2001:db8::10".to_owned()),
                ..inventory.clone()
            };
            let second = resolve_desired_host(&moved, &policies)
                .unwrap()
                .unwrap()
                .desired;
            assert_eq!(second.interfaces[0].ip.as_deref(), Some("2001:db8::10"));
            assert_ne!(
                desired_hash(&first).unwrap(),
                desired_hash(&second).unwrap()
            );
            let missing = InventoryFacts {
                primary_ip: None,
                ..inventory
            };
            assert!(resolve_desired_host(&missing, &policies).is_err());
        }
    }

    #[test]
    fn explicit_interface_addresses_and_dns_mode_are_not_replaced_by_inventory() {
        let policies = [policy(
            "global",
            json!({
                "interfaces":[
                    {"role":"agent","use_ip":true,"ip":"192.0.2.20"},
                    {"role":"jmx","use_ip":false,"ip":"192.0.2.30","dns":"agent.example"}
                ]
            }),
        )];
        let desired = resolve_desired_host(&facts(), &policies)
            .unwrap()
            .unwrap()
            .desired;
        assert_eq!(desired.interfaces[0].ip.as_deref(), Some("192.0.2.20"));
        assert!(!desired.interfaces[1].use_ip);
        assert_eq!(desired.interfaces[1].dns.as_deref(), Some("agent.example"));
    }

    #[test]
    fn secret_macro_cannot_carry_a_plain_value() {
        let spec: PolicySpec = serde_json::from_value(json!({
            "macros":[{"key":"{$TOKEN}","value":"plain","secret_ref":Uuid::nil()}]
        }))
        .unwrap();
        assert!(validate_policy_spec(&spec).is_err());
    }

    #[test]
    fn snmp_community_rejects_a_literal_and_accepts_a_macro_or_secret() {
        let literal = serde_json::from_value::<PolicySpec>(json!({
            "interfaces":[{"role":"snmp","use_ip":true,"snmp":{"version":"2","community":"public"}}]
        }));
        assert!(literal.is_err(), "literal communities must not deserialize");

        let macro_ref: PolicySpec = serde_json::from_value(json!({
            "interfaces":[{"role":"snmp","use_ip":true,"snmp":{"version":"2","community_macro_ref":"{$SNMP_COMMUNITY}"}}]
        }))
        .unwrap();
        validate_policy_spec(&macro_ref)
            .expect("a community macro reference is not secret material");

        let secret_ref = Uuid::new_v4();
        let secret: PolicySpec = serde_json::from_value(json!({
            "interfaces":[{"role":"snmp","use_ip":true,"snmp":{"version":"2","community_secret_ref":secret_ref}}]
        }))
        .unwrap();
        validate_policy_spec(&secret).expect("a named-secret community reference is accepted");
    }

    #[test]
    fn more_specific_collector_choice_replaces_the_broader_proxy() {
        let policies = vec![
            policy("global", json!({"collector":{"kind":"proxy","proxy":"2"}})),
            policy("role", json!({"collector":{"kind":"server"}})),
        ];
        let resolved = resolve_desired_host(&facts(), &policies).unwrap().unwrap();
        assert_eq!(resolved.desired.collector, CollectorChoice::Server);
    }

    #[test]
    fn conflicting_or_legacy_collector_fields_are_rejected_before_persistence() {
        for value in [
            json!({"collector":{"kind":"proxy","proxy":"2","proxy_group":"1"}}),
            json!({"collector":{"kind":"proxy","proxy":"2","server":true}}),
            json!({"server":null,"proxy":"2"}),
        ] {
            assert!(
                serde_json::from_value::<PolicySpec>(value).is_err(),
                "collector shape must be exclusive and canonical"
            );
        }
    }

    #[test]
    fn reserved_ownership_tags_are_rejected() {
        let spec: PolicySpec = serde_json::from_value(json!({
            "tags":[{"tag":"piping.owner","value":"spoof"}]
        }))
        .unwrap();
        assert!(validate_policy_spec(&spec).is_err());
    }
}
