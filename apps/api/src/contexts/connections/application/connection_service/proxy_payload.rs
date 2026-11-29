use super::*;
use crate::contexts::connection_config::CREDENTIAL_SECRET_FIELDS;
use serde::{Deserialize, Serialize};

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommonLaunchParamsInput {
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    probe_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    color: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SshCredentialsInput {
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    private_key: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RdpCredentialsInput {
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    domain: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VncCredentialsInput {
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RdpOptionsInput {
    #[serde(skip_serializing_if = "Option::is_none")]
    color_depth: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dpi: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ignore_cert: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    disable_auth: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    disable_gfx: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    force_lossless: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    security: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enable_drive: Option<bool>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VncOptionsInput {
    #[serde(skip_serializing_if = "Option::is_none")]
    color_depth: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    force_lossless: Option<bool>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SshOptionsInput {
    /// Shell semantics of the SSH endpoint. Windows OpenSSH states
    /// `powershell` explicitly; nothing is inferred from a hostname.
    #[serde(skip_serializing_if = "Option::is_none")]
    shell: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    openssh: Option<BTreeMap<String, String>>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SshLaunchParamsInput {
    #[serde(flatten)]
    common: CommonLaunchParamsInput,
    #[serde(skip_serializing_if = "Option::is_none")]
    credentials: Option<SshCredentialsInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<SshOptionsInput>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RdpLaunchParamsInput {
    #[serde(flatten)]
    common: CommonLaunchParamsInput,
    #[serde(skip_serializing_if = "Option::is_none")]
    credentials: Option<RdpCredentialsInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<RdpOptionsInput>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VncLaunchParamsInput {
    #[serde(flatten)]
    common: CommonLaunchParamsInput,
    #[serde(skip_serializing_if = "Option::is_none")]
    credentials: Option<VncCredentialsInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<VncOptionsInput>,
}

pub(crate) fn normalize_launch_params(
    protocol: &ConnectionProtocol,
    params: Option<Value>,
) -> Result<Option<ConnectionLaunchParams>, AppError> {
    let Some(raw) = params.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let normalized = match protocol {
        ConnectionProtocol::Ssh => {
            parse_typed_launch_params::<SshLaunchParamsInput>(protocol, raw)?
        }
        ConnectionProtocol::Rdp => {
            parse_typed_launch_params::<RdpLaunchParamsInput>(protocol, raw)?
        }
        ConnectionProtocol::Vnc => {
            parse_typed_launch_params::<VncLaunchParamsInput>(protocol, raw)?
        }
        ConnectionProtocol::App => {
            return Err(AppError::Validation(
                "APP protocol does not create connection sessions; use direct app launch flow"
                    .to_string(),
            ));
        }
        ConnectionProtocol::Cctv => return Err(AppError::Validation(
            "VIDEO protocol does not create connection sessions; use the device-management flow"
                .to_string(),
        )),
        ConnectionProtocol::Winrm | ConnectionProtocol::Psrp => {
            return Err(AppError::Validation(
                "Windows transports do not accept typed launch params; configure credentials on the connection record"
                    .to_string(),
            ));
        }
    };
    Ok(Some(normalized))
}

fn parse_typed_launch_params<T: for<'de> Deserialize<'de> + Serialize>(
    protocol: &ConnectionProtocol,
    raw: Value,
) -> Result<ConnectionLaunchParams, AppError> {
    let typed = serde_json::from_value::<T>(raw).map_err(|error| {
        AppError::Validation(format!(
            "Connection params for protocol '{}' are invalid: {}",
            protocol.as_str(),
            error
        ))
    })?;
    let encoded = serde_json::to_value(typed).map_err(|error| {
        AppError::Internal(format!(
            "Failed to encode normalized '{}' params: {}",
            protocol.as_str(),
            error
        ))
    })?;
    match encoded {
        Value::Object(map) => Ok(map),
        _ => Err(AppError::Internal(format!(
            "Failed to encode normalized '{}' params: expected object",
            protocol.as_str()
        ))),
    }
}

use uuid::Uuid;

use super::connconf_resolve::SecretLeafAttribution;
use super::routing::resolve_proxy_host;
use piping_inventory_domain::observability::{EventFields, LogLevel, log_event};
use piping_inventory_domain::secrets::application::{
    CONNECTION_CONFIG_RECORD_CONSUMER_TYPE, CONNECTION_TARGET_SECRET_CONSUMER_TYPE,
};
use piping_inventory_domain::shared::host_key_pins;

pub(super) fn parse_secret_link_id(value: &str) -> Result<Option<Uuid>, AppError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    if let Ok(secret_id) = Uuid::parse_str(trimmed) {
        return Ok(Some(secret_id));
    }

    Ok(None)
}

/// Collects all UUID-like string values from a JSON subtree (e.g. piping.connections).
/// Used to allow resolution of secrets that appear in the host's materialized config
/// (Constitution 3.2: connect flow driven by materialized config + secrets).
pub(super) fn collect_uuid_values_from_config(value: &Value, out: &mut HashSet<Uuid>) {
    match value {
        Value::String(raw) => {
            if let Ok(Some(secret_id)) = parse_secret_link_id(raw) {
                out.insert(secret_id);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_uuid_values_from_config(item, out);
            }
        }
        Value::Object(map) => {
            for child in map.values() {
                collect_uuid_values_from_config(child, out);
            }
        }
        _ => {}
    }
}

pub(super) fn collect_secret_link_ids(
    value: &Value,
    allowed: &HashSet<Uuid>,
    ids: &mut HashSet<Uuid>,
) {
    match value {
        Value::String(raw) => {
            if let Ok(Some(secret_id)) = parse_secret_link_id(raw)
                && allowed.contains(&secret_id)
            {
                ids.insert(secret_id);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_secret_link_ids(item, allowed, ids);
            }
        }
        Value::Object(map) => {
            for child in map.values() {
                collect_secret_link_ids(child, allowed, ids);
            }
        }
        _ => {}
    }
}

pub(super) fn replace_secret_link_values(
    value: &mut Value,
    resolved_values: &HashMap<Uuid, String>,
) {
    match value {
        Value::String(raw) => {
            if let Ok(Some(secret_id)) = parse_secret_link_id(raw)
                && let Some(resolved) = resolved_values.get(&secret_id)
            {
                *value = Value::String(resolved.clone());
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                replace_secret_link_values(item, resolved_values);
            }
        }
        Value::Object(map) => {
            for child in map.values_mut() {
                replace_secret_link_values(child, resolved_values);
            }
        }
        _ => {}
    }
}

fn connconf_source_accessible(
    record: Option<&ConnConfRecord>,
    user_id: Option<Uuid>,
    active_credential: bool,
) -> Result<bool, AppError> {
    let accessible = record.is_some_and(|record| {
        record
            .owner_user_id
            .is_none_or(|owner| Some(owner) == user_id)
    });
    if !accessible && active_credential {
        return Err(AppError::Validation(
            "Connection credential source is unavailable".to_string(),
        ));
    }
    Ok(accessible)
}

/// The `(host, port)` SSH endpoints a proxy payload must pin: the primary
/// endpoint followed by every `jump` hop. A missing, non-numeric or
/// out-of-range port is [`host_key_pins::DEFAULT_SSH_PORT`] (22), matching how
/// the proxy interprets an omitted port.
pub(super) fn payload_host_key_endpoints(payload: &Value) -> Vec<(String, u16)> {
    let Some(map) = payload.as_object() else {
        return Vec::new();
    };

    let mut endpoints = Vec::new();
    if let Some(host) = map
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|host| !host.is_empty())
    {
        endpoints.push((host.to_string(), payload_endpoint_port(map.get("port"))));
    }

    if let Some(Value::Array(hops)) = map.get("jump") {
        for hop in hops {
            let Some(hop) = hop.as_object() else {
                continue;
            };
            let Some(host) = hop
                .get("host")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|host| !host.is_empty())
            else {
                continue;
            };
            endpoints.push((host.to_string(), payload_endpoint_port(hop.get("port"))));
        }
    }

    endpoints
}

fn payload_endpoint_port(value: Option<&Value>) -> u16 {
    value
        .and_then(Value::as_u64)
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port > 0)
        .unwrap_or(host_key_pins::DEFAULT_SSH_PORT)
}

/// Insert the resolved `known_hosts` lines for `payload`'s endpoints under
/// [`host_key_pins::PROXY_PAYLOAD_KNOWN_HOSTS_LINES`]. Always writes an array —
/// empty when no endpoint is pinned — so the proxy and the worker read one
/// stable shape. First-seen order is preserved and duplicate lines are dropped.
pub(super) fn merge_known_hosts_lines_into_payload(payload: &mut Value, lines: Vec<String>) {
    let mut merged: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines {
        if !merged.contains(&line) {
            merged.push(line);
        }
    }
    if let Value::Object(map) = payload {
        map.insert(
            host_key_pins::PROXY_PAYLOAD_KNOWN_HOSTS_LINES.to_string(),
            Value::Array(merged.into_iter().map(Value::String).collect()),
        );
    }
}

/// Resolve the pins for every endpoint in `payload` and inject them as
/// `known_hosts_lines`. The proxy trusts only what this list carries, so an
/// unpinned endpoint contributes nothing and an empty list is still written.
pub(super) async fn resolve_and_inject_host_key_pins<R>(
    mut payload: Value,
    repository: &R,
) -> Result<Value, AppError>
where
    R: ConnectionRepository + ?Sized,
{
    let endpoints = payload_host_key_endpoints(&payload);
    let mut lines = Vec::new();
    for (host, port) in endpoints {
        lines.extend(repository.resolve_host_key_lines(&host, port).await?);
    }
    merge_known_hosts_lines_into_payload(&mut payload, lines);
    Ok(payload)
}

/// Credential inputs for the prepared launch. Stored user credentials require
/// proof for the target and actor; service principals use their own read gate.
pub(super) struct ProxySecretResolution<'a> {
    pub target_id: Uuid,
    /// Owner of the personal credential set, not an authorization decision.
    pub user_id: Option<Uuid>,
    /// Actor authorized to export stored credentials. Never inferred from `user_id`.
    pub authority_actor_id: Option<Uuid>,
    pub protocol: &'a ConnectionProtocol,
    pub host_config: Option<&'a Value>,
    /// Match each UUID to its producing record and exact field binding.
    pub connconf_secret_attributions: Option<&'a HashMap<Uuid, Vec<SecretLeafAttribution>>>,
    /// Only an exact non-UUID literal counts as caller-supplied.
    pub caller_overrides: Option<&'a Map<String, Value>>,
    /// Only owned field secrets in this set qualify for the owner exemption.
    pub owner_credential_set_id: Option<Uuid>,
    pub access_control: Option<&'a dyn SecretVisibilityChecker>,
    pub request_context: Option<&'a RequestContext>,
    /// Which live target actions an internal caller must satisfy.
    pub delegation: Option<StoredCredentialDelegation>,
}

fn non_empty_credential(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Every credential leaf the payload would fill, with its payload path: the
/// top-level `credentials` object and every SSH `jump` hop.
///
/// A leaf is caller-supplied only when the caller passed that exact non-UUID
/// literal in its own overrides. A UUID-shaped value can name a stored secret,
/// so echoing one back never grants authority. A jump hop is always a stored
/// connection-config record; the caller can reference it, never fill it.
///
/// A service-principal launch calls this with no caller overrides and no owner
/// set, which returns every leaf: it accepts none of them without a bound,
/// gated secret id.
fn stored_credential_leaves<'a>(
    payload: &'a Value,
    caller_overrides: Option<&Map<String, Value>>,
    owner_authorized_secret_ids: &HashSet<Uuid>,
) -> Vec<(String, &'a str)> {
    let caller_credentials = caller_overrides
        .and_then(|overrides| overrides.get("credentials"))
        .and_then(Value::as_object);
    let mut leaves = Vec::new();
    if let Some(credentials) = payload.get("credentials").and_then(Value::as_object) {
        for field in CREDENTIAL_SECRET_FIELDS {
            let Some(value) = non_empty_credential(credentials.get(field)) else {
                continue;
            };
            let referenced_secret = Uuid::parse_str(value).ok();
            if referenced_secret.is_some_and(|id| owner_authorized_secret_ids.contains(&id)) {
                continue;
            }
            let caller_supplied_literal = referenced_secret.is_none()
                && non_empty_credential(caller_credentials.and_then(|map| map.get(field)))
                    == Some(value);
            if !caller_supplied_literal {
                leaves.push((format!("credentials.{field}"), value));
            }
        }
    }
    if let Some(Value::Array(hops)) = payload.get("jump") {
        for (index, hop) in hops.iter().enumerate() {
            let Some(credentials) = hop.get("credentials").and_then(Value::as_object) else {
                continue;
            };
            for field in CREDENTIAL_SECRET_FIELDS {
                if let Some(value) = non_empty_credential(credentials.get(field)) {
                    leaves.push((format!("jump.{index}.credentials.{field}"), value));
                }
            }
        }
    }
    leaves
}

/// The stored subset of `stored_credential_leaves`: leaves the server fills
/// from its own storage rather than a literal the caller supplied.
fn stored_credential_paths(
    payload: &Value,
    caller_overrides: Option<&Map<String, Value>>,
    owner_authorized_secret_ids: &HashSet<Uuid>,
) -> Vec<String> {
    stored_credential_leaves(payload, caller_overrides, owner_authorized_secret_ids)
        .into_iter()
        .map(|(path, _)| path)
        .collect()
}

/// Build the attributed references a service-principal gate authorizes and
/// reads: every requested id, in a stable order, with the bindings that admitted
/// it. A reference with no binding is a provenance loss, so it denies.
fn attributed_secret_references(
    payload: &Value,
    attributions: Option<&HashMap<Uuid, Vec<SecretLeafAttribution>>>,
) -> Result<Vec<AttributedSecretReference>, AppError> {
    let mut references = Vec::new();
    for (path, value) in service_principal_credential_leaves(payload)? {
        let secret_id = parse_secret_link_id(value)?.ok_or_else(|| {
            AppError::Forbidden("Service principal credential is not a secret reference".into())
        })?;
        let mut sources = attributions
            .and_then(|sources| sources.get(&secret_id))
            .into_iter()
            .flatten()
            .filter(|source| source.payload_path == path);
        let Some(source) = sources.next() else {
            return Err(AppError::Forbidden(
                "SSH credential requires an exact shared record field".into(),
            ));
        };
        if sources.next().is_some() {
            return Err(AppError::Forbidden(
                "Ambiguous SSH credential source".into(),
            ));
        }
        references.push(AttributedSecretReference {
            secret_id,
            payload_path: path,
            record_id: source.record_id,
            field_key: source.field_key.clone(),
        });
    }
    Ok(references)
}

fn service_principal_credential_leaves(payload: &Value) -> Result<Vec<(String, &str)>, AppError> {
    let mut leaves = Vec::new();
    if payload
        .get("credentials")
        .is_some_and(|value| !value.is_null() && !value.is_object())
    {
        return Err(AppError::Forbidden("Invalid credentials".into()));
    }
    if payload
        .get("jump")
        .is_some_and(|value| !value.is_null() && !value.is_array())
    {
        return Err(AppError::Forbidden("Invalid jump route".into()));
    }
    if let Some(credentials) = payload.get("credentials").and_then(Value::as_object) {
        for field in CREDENTIAL_SECRET_FIELDS {
            if credentials
                .get(field)
                .is_some_and(|value| !value.is_null() && !value.is_string())
            {
                return Err(AppError::Forbidden("Invalid credential leaf".into()));
            }
            if let Some(value) = non_empty_credential(credentials.get(field)) {
                leaves.push((format!("credentials.{field}"), value));
            }
        }
    }
    if let Some(hops) = payload.get("jump").and_then(Value::as_array) {
        for (index, hop) in hops.iter().enumerate() {
            let credential = hop
                .get("credentials")
                .and_then(Value::as_object)
                .and_then(|credentials| credentials.get("private_key"));
            if credential.is_some_and(|value| !value.is_null() && !value.is_string()) {
                return Err(AppError::Forbidden("Invalid jump credential leaf".into()));
            }
            if let Some(value) = non_empty_credential(credential) {
                leaves.push((format!("jump.{index}.credentials.private_key"), value));
            }
        }
    }
    Ok(leaves)
}

fn replace_service_principal_leaves(
    payload: &mut Value,
    references: &[AttributedSecretReference],
    values: &HashMap<Uuid, String>,
) -> Result<(), AppError> {
    for reference in references {
        let pointer = format!("/{}", reference.payload_path.replace('.', "/"));
        let leaf = payload
            .pointer_mut(&pointer)
            .ok_or_else(|| AppError::Forbidden("Credential leaf disappeared".into()))?;
        let actual = leaf
            .as_str()
            .and_then(|value| parse_secret_link_id(value).ok().flatten());
        if actual != Some(reference.secret_id) {
            return Err(AppError::Forbidden("Credential leaf changed".into()));
        }
        let value = values
            .get(&reference.secret_id)
            .ok_or_else(|| AppError::Forbidden("Credential value unavailable".into()))?;
        *leaf = Value::String(value.clone());
    }
    Ok(())
}

/// Deny stored credentials unless this launch carries authority for exactly this
/// target and actor. The proof is minted by the connection service after a live
/// target-scoped policy evaluation; there is no boolean path.
fn ensure_stored_credentials_authorized(
    target_id: Uuid,
    user_id: Option<Uuid>,
    stored_paths: &[String],
    authority: Option<&StoredCredentialAuthority>,
) -> Result<(), AppError> {
    if stored_paths.is_empty() || authority.is_some_and(|proof| proof.covers(target_id, user_id)) {
        return Ok(());
    }
    Err(stored_credential_denied(target_id, user_id, stored_paths))
}

impl<R, P, A, M, SR, SS> ConnectionService<R, P, A, M, SR, SS>
where
    R: ConnectionRepository,
    P: ProxyClient,
    A: AuditRecorder,
    M: TargetMaterializer,
    SR: SecretRepository,
    SS: SecretStore,
{
    /// Populate `cache` with `record_id`'s `(field_key, secret_id)` bindings once,
    /// reusing the existing entry on repeat leaves of the same record.
    async fn ensure_record_bindings(
        &self,
        cache: &mut HashMap<Uuid, Vec<(String, Uuid)>>,
        record_id: Uuid,
    ) -> Result<(), AppError> {
        if let std::collections::hash_map::Entry::Vacant(entry) = cache.entry(record_id) {
            let loaded = self
                .secret_repository
                .list_usage_bindings_for_consumer(CONNECTION_CONFIG_RECORD_CONSUMER_TYPE, record_id)
                .await?
                .into_iter()
                .map(|b| (b.field_key, b.secret_id))
                .collect();
            entry.insert(loaded);
        }
        Ok(())
    }

    /// Admit only UUIDs bound to their producing connection-config record and field.
    async fn allowed_connconf_secret_ids(
        &self,
        attributions: &HashMap<Uuid, Vec<SecretLeafAttribution>>,
        user_id: Option<Uuid>,
        payload: &Value,
    ) -> Result<HashSet<Uuid>, AppError> {
        let mut allowed = HashSet::new();
        let mut payload_ids = HashSet::new();
        collect_uuid_values_from_config(payload, &mut payload_ids);
        let mut records_by_id: HashMap<Uuid, Option<ConnConfRecord>> = HashMap::new();
        // Cache bindings per record to avoid repeated lookups across leaves.
        let mut bindings_by_record: HashMap<Uuid, Vec<(String, Uuid)>> = HashMap::new();
        for (candidate_secret_id, sources) in attributions {
            for source in sources {
                if !records_by_id.contains_key(&source.record_id) {
                    records_by_id.insert(
                        source.record_id,
                        self.connconf_records.find(source.record_id).await?,
                    );
                }
                let active_credential = payload_ids.contains(candidate_secret_id)
                    && source
                        .field_key
                        .split('.')
                        .any(|segment| segment == "credentials");
                let source_record = records_by_id
                    .get(&source.record_id)
                    .and_then(Option::as_ref);
                if !connconf_source_accessible(source_record, user_id, active_credential)? {
                    continue;
                }
                self.ensure_record_bindings(&mut bindings_by_record, source.record_id)
                    .await?;
                let bound = bindings_by_record
                    .get(&source.record_id)
                    .is_some_and(|bindings| {
                        bindings.iter().any(|(field_key, secret_id)| {
                            field_key == &source.field_key && secret_id == candidate_secret_id
                        })
                    });
                if bound {
                    allowed.insert(*candidate_secret_id);
                }
            }
        }
        Ok(allowed)
    }

    /// Secret link ids referenced by any of `user_id`'s credential sets, and the
    /// ids of those sets. Unpaged: every set can carry a secret link that must
    /// stay resolvable.
    async fn allowed_user_credential_sets(
        &self,
        user_id: Option<Uuid>,
    ) -> Result<(HashSet<Uuid>, HashSet<Uuid>), AppError> {
        let mut set_ids = HashSet::new();
        let mut allowed = HashSet::new();
        // A `None` credential user applies no personal overlay, so no set is scanned.
        let Some(user_id) = user_id else {
            return Ok((set_ids, allowed));
        };
        for set in self
            .repository
            .list_user_credential_sets(
                UserCredentialSetFilter {
                    user_id: vec![user_id],
                    protocol: Vec::new(),
                    is_default: Vec::new(),
                    sort: None,
                },
                None,
                None,
            )
            .await?
            .0
        {
            set_ids.insert(set.id);
            for binding in self
                .secret_repository
                .list_usage_bindings_for_consumer(
                    USER_CONNECTION_CREDENTIAL_SET_CONSUMER_TYPE,
                    set.id,
                )
                .await?
            {
                allowed.insert(binding.secret_id);
            }
        }
        Ok((set_ids, allowed))
    }

    /// Add every UUID-like value under `piping.connections` in the host's
    /// materialized config (Constitution 3.2).
    fn collect_config_secret_ids(config: &Value, allowed: &mut HashSet<Uuid>) {
        if let Some(connections) = config
            .get("piping")
            .and_then(|p| p.get("connections"))
            .and_then(Value::as_object)
        {
            for connections_value in connections.values() {
                collect_uuid_values_from_config(connections_value, allowed);
            }
        }
    }

    /// Resolve every secret link id through the secret store, mapping a missing
    /// secret to a validation error.
    async fn resolve_secret_values(
        &self,
        secret_ids: HashSet<Uuid>,
    ) -> Result<HashMap<Uuid, String>, AppError> {
        let mut resolved_values = HashMap::new();
        for secret_id in secret_ids {
            let value = self
                .secret_store
                .get_secret(secret_id)
                .await
                .map_err(|error| {
                    if matches!(error, AppError::MissingSecret(_)) {
                        AppError::Validation(format!(
                            "Secret value for {} is missing or unavailable",
                            secret_id
                        ))
                    } else {
                        error
                    }
                })?;
            resolved_values.insert(secret_id, value);
        }
        Ok(resolved_values)
    }

    /// Resolves secret-link UUIDs in the proxy payload with values from the secret store.
    /// Allowed secrets: (1) connection-target scope bindings for this connection target,
    /// (2) user credential-set bindings, (3) any secret ID present in the target's
    /// materialized config under piping.connections
    /// (Constitution 3.2: connect flow driven by materialized config + secrets; all entries/protocols),
    /// (4) connection-config-sourced secrets, allowed ONLY when the record that
    /// actually contributed that leaf has a matching `secret_usage_binding`
    /// (consumer_type `connection_config:record`, field_key = the leaf path).
    ///
    /// Stored credentials are a separate authority from Connect/Execute: a
    /// credential leaf the server fills from its own storage is materialized
    /// only after the service mints a target-scoped proof (Secret on the
    /// concrete target, or the named delegation set) for this target and actor.
    /// Only a literal the caller supplied itself, or a secret bound by the
    /// caller's own credential set, is exempt. The check runs before the
    /// early return, so a stored plaintext credential is gated too.
    pub(super) async fn resolve_proxy_payload_secrets(
        &self,
        mut payload: Value,
        input: ProxySecretResolution<'_>,
    ) -> Result<Value, AppError> {
        let ProxySecretResolution {
            target_id,
            user_id,
            authority_actor_id,
            protocol,
            host_config,
            connconf_secret_attributions,
            caller_overrides,
            owner_credential_set_id,
            access_control,
            request_context,
            delegation,
        } = input;
        let mut allowed_secret_ids = HashSet::new();
        for binding in self
            .secret_repository
            .list_usage_bindings_for_consumer(CONNECTION_TARGET_SECRET_CONSUMER_TYPE, target_id)
            .await?
        {
            allowed_secret_ids.insert(binding.secret_id);
        }
        if let Some(attributions) = connconf_secret_attributions {
            let fence = self
                .allowed_connconf_secret_ids(attributions, user_id, &payload)
                .await?;
            if matches!(
                payload.get("connection_type").and_then(Value::as_str),
                Some("vnc" | "rdp")
            ) && let Some(credentials) = payload.get("credentials").and_then(Value::as_object)
            {
                for (key, value) in credentials {
                    let Some(id) = value
                        .as_str()
                        .and_then(|raw| Uuid::parse_str(raw.trim()).ok())
                    else {
                        continue;
                    };
                    let is_record_reference = attributions.get(&id).is_some_and(|sources| {
                        sources
                            .iter()
                            .any(|source| source.field_key == format!("credentials.{key}"))
                    });
                    if is_record_reference && !fence.contains(&id) {
                        return Err(AppError::Validation(
                            "Connection credential reference is no longer bound to its source"
                                .to_string(),
                        ));
                    }
                }
            }
            allowed_secret_ids.extend(fence);
        }
        // Include secret links from user credential sets so selected-set launches resolve
        // private_key/password UUID links before proxy execution.
        // Unpaged: every set can carry a secret link that must stay resolvable.
        let (owned_set_ids, personal_set_secret_ids) =
            self.allowed_user_credential_sets(user_id).await?;
        allowed_secret_ids.extend(personal_set_secret_ids);
        if let Some(config) = host_config {
            Self::collect_config_secret_ids(config, &mut allowed_secret_ids);
        }

        // The selected personal set is the only owner-authorized credential
        // source; its bindings belong to the launching user. Only a field secret
        // bound to this exact set and owned by this user is exempt: a named or
        // shared secret must never ride the owner exemption after it was bound
        // (an older row would otherwise follow the shared rotation with no grant).
        let owner_authorized_secret_ids = match (owner_credential_set_id, user_id) {
            (Some(set_id), Some(actor_id)) if owned_set_ids.contains(&set_id) => {
                let mut ids = HashSet::new();
                for binding in self
                    .secret_repository
                    .list_usage_bindings_for_consumer(
                        USER_CONNECTION_CREDENTIAL_SET_CONSUMER_TYPE,
                        set_id,
                    )
                    .await?
                {
                    if binding.owner_scope_type
                        != piping_inventory_domain::secrets::domain::user_connection_credentials::USER_CONNECTION_CREDENTIAL_OWNER_SCOPE_TYPE
                        || binding.owner_scope_id != actor_id
                    {
                        continue;
                    }
                    let Some(variable) = self
                        .secret_repository
                        .get_variable_by_id(binding.secret_id)
                        .await?
                    else {
                        continue;
                    };
                    if variable.kind == piping_inventory_domain::secrets::domain::SECRET_KIND_FIELD
                    {
                        ids.insert(binding.secret_id);
                    }
                }
                ids
            }
            _ => HashSet::new(),
        };
        let mut secret_ids = HashSet::new();
        collect_secret_link_ids(&payload, &allowed_secret_ids, &mut secret_ids);

        {
            let stored_paths =
                stored_credential_paths(&payload, caller_overrides, &owner_authorized_secret_ids);
            if !stored_paths.is_empty() {
                // Stored credentials are a separate authority from Connect/Execute.
                // Mint the proof here, against the concrete target, so nothing can
                // carry a decision in from outside.
                let Some(actor_id) = authority_actor_id else {
                    return Err(stored_credential_denied(target_id, None, &stored_paths));
                };
                let authority = match delegation {
                    Some(kind) => {
                        self.authorize_delegated_stored_credentials(
                            target_id,
                            protocol,
                            actor_id,
                            access_control,
                            request_context,
                            kind,
                        )
                        .await
                    }
                    None => {
                        self.authorize_stored_credentials(
                            target_id,
                            protocol,
                            actor_id,
                            access_control,
                            request_context,
                        )
                        .await
                    }
                }
                .map_err(|_| stored_credential_denied(target_id, Some(actor_id), &stored_paths))?;
                ensure_stored_credentials_authorized(
                    target_id,
                    authority_actor_id,
                    &stored_paths,
                    Some(&authority),
                )?;
            }
        }

        let creds_before = payload.get("credentials").and_then(Value::as_object);
        let password_before = creds_before
            .and_then(|c| c.get("password"))
            .and_then(Value::as_str);
        let password_before_is_uuid =
            password_before.is_some_and(|s| Uuid::parse_str(s.trim()).is_ok());
        let password_before_in_allowed = password_before
            .and_then(|s| Uuid::parse_str(s.trim()).ok())
            .is_some_and(|id| allowed_secret_ids.contains(&id));

        log_event(
            LogLevel::Debug,
            "connection.secrets.resolve.debug",
            EventFields::default()
                .with_operation("resolve_proxy_payload_secrets")
                .with_resource("target_id", target_id.to_string())
                .with_context(
                    "user_id",
                    user_id.map_or_else(|| "none".to_string(), |id| id.to_string()),
                )
                .with_context(
                    "allowed_secrets_count",
                    allowed_secret_ids.len().to_string(),
                )
                .with_context("collected_secret_ids_count", secret_ids.len().to_string())
                .with_context(
                    "credentials_has_password",
                    password_before.is_some().to_string(),
                )
                .with_context(
                    "password_value_is_uuid",
                    password_before_is_uuid.to_string(),
                )
                .with_context(
                    "password_uuid_in_allowed",
                    password_before_in_allowed.to_string(),
                ),
        );

        if secret_ids.is_empty() {
            return Ok(payload);
        }
        let values = self.resolve_secret_values(secret_ids).await?;
        replace_secret_link_values(&mut payload, &values);

        let creds_after = payload.get("credentials").and_then(Value::as_object);
        let password_after = creds_after
            .and_then(|c| c.get("password"))
            .and_then(Value::as_str);
        let password_after_still_uuid =
            password_after.is_some_and(|s| Uuid::parse_str(s.trim()).is_ok());
        log_event(
            LogLevel::Debug,
            "connection.secrets.resolve.after",
            EventFields::default()
                .with_operation("resolve_proxy_payload_secrets")
                .with_resource("target_id", target_id.to_string())
                .with_context(
                    "credentials_password_set",
                    password_after.is_some().to_string(),
                )
                .with_context(
                    "password_still_uuid_after_replace",
                    password_after_still_uuid.to_string(),
                ),
        );

        Ok(payload)
    }

    /// Export shared SSH record credentials through the live gate, never the user store.
    pub(super) async fn resolve_service_principal_proxy_payload_secrets(
        &self,
        mut payload: Value,
        input: ProxySecretResolution<'_>,
        authority: ServicePrincipalLaunchAuthority<'_>,
        route: &LaunchRouteEvidence,
    ) -> Result<Value, AppError> {
        let target_id = input.target_id;
        let principal = authority.principal;
        if input.user_id.is_some()
            || input.owner_credential_set_id.is_some()
            || input.authority_actor_id.is_some()
            || input.delegation.is_some()
            || input.caller_overrides.is_some()
        {
            return Err(service_principal_secret_denied(
                target_id,
                principal,
                "user_overlay",
                &[],
            ));
        }
        let references =
            attributed_secret_references(&payload, input.connconf_secret_attributions)?;
        let requested: HashSet<_> = references
            .iter()
            .map(|reference| reference.secret_id)
            .collect();
        let values = authority
            .secret_gate
            .read_secret_values(principal, target_id, input.protocol, route, &references)
            .await
            .map_err(|_| {
                service_principal_secret_denied(target_id, principal, "gate_denied", &[])
            })?;
        if values.len() != requested.len() || !values.keys().all(|id| requested.contains(id)) {
            return Err(service_principal_secret_denied(
                target_id,
                principal,
                "incomplete_read",
                &[],
            ));
        }
        replace_service_principal_leaves(&mut payload, &references, &values)?;
        Ok(payload)
    }

    pub(super) fn build_proxy_payload(
        protocol: ConnectionProtocol,
        template_defaults: Option<ConnectionLaunchParams>,
        protocol_params: Option<ConnectionLaunchParams>,
    ) -> Result<Value, AppError> {
        let mut params_map = template_defaults.unwrap_or_default();
        if let Some(params) = protocol_params {
            Self::merge_launch_params_map(
                &mut params_map,
                params,
                UserCredentialSetMergePolicy::OverrideExisting,
            );
        }

        let host = resolve_proxy_host(Self::extract_string(&params_map, &["host"]))?;
        let port = Self::extract_optional_port(&params_map, "port")?;
        // The connection-config resolver emits `timeout_secs`; the proxy contract
        // consumes `timeout`. Accept either, preferring the explicit `timeout`.
        let timeout = Self::extract_optional_f64(&params_map, &["timeout", "timeout_secs"])?;
        let probe_only =
            Self::extract_optional_bool(&params_map, &["probe_only"])?.unwrap_or(false);
        // Keep the route for record expansion and secret fencing before transport.
        let jump = params_map.remove("jump");
        if let Some(jump) = jump.as_ref() {
            if protocol != ConnectionProtocol::Ssh {
                return Err(AppError::Validation("Jump routes require SSH".to_string()));
            }
            connconf_resolve::validate_jump_shape(jump)?;
        }
        let credentials_map = Self::extract_normalized_credentials(&protocol, &mut params_map)?;
        let options_map = Self::extract_normalized_options(&protocol, &mut params_map)?;

        let mut payload = Map::new();
        payload.insert(
            "connection_type".to_string(),
            Value::String(protocol.as_str().to_string()),
        );
        payload.insert("host".to_string(), Value::String(host));
        if let Some(port) = port {
            payload.insert("port".to_string(), Value::Number(port.into()));
        }
        if let Some(timeout) = timeout {
            payload.insert(
                "timeout".to_string(),
                Value::Number(
                    serde_json::Number::from_f64(timeout)
                        .ok_or_else(|| AppError::Validation("Invalid timeout value".to_string()))?,
                ),
            );
        }
        if probe_only {
            payload.insert("probe_only".to_string(), Value::Bool(true));
        }
        payload.insert("credentials".to_string(), Value::Object(credentials_map));
        if !options_map.is_empty() {
            payload.insert("options".to_string(), Value::Object(options_map));
        }
        // Forward a non-empty jump chain to the proxy verbatim (SSH consumes it).
        if let Some(Value::Array(hops)) = jump
            && !hops.is_empty()
        {
            payload.insert("jump".to_string(), Value::Array(hops));
        }

        params_map.remove("host");
        params_map.remove("port");
        params_map.remove("timeout");
        params_map.remove("timeout_secs");
        params_map.remove("probe_only");
        // UI metadata keys are allowed in host-config entries and ignored for launch payload.
        params_map.remove("label");
        params_map.remove("name");
        params_map.remove("icon");
        params_map.remove("color");

        Self::reject_unknown_launch_params(&protocol, &params_map)?;
        Ok(Value::Object(payload))
    }

    pub(super) fn ensure_required_proxy_payload_credentials(
        protocol: &ConnectionProtocol,
        payload: &Value,
    ) -> Result<(), AppError> {
        let Some(payload) = payload.as_object() else {
            return Err(AppError::Validation(
                "Proxy payload must be a JSON object".to_string(),
            ));
        };
        let empty_credentials = Map::new();
        let empty_options = Map::new();
        let credentials = payload
            .get("credentials")
            .and_then(Value::as_object)
            .unwrap_or(&empty_credentials);
        let options = payload
            .get("options")
            .and_then(Value::as_object)
            .unwrap_or(&empty_options);
        ensure_required_proxy_credentials(protocol, credentials, options)
    }

    fn extract_string(map: &Map<String, Value>, keys: &[&str]) -> Option<String> {
        keys.iter().find_map(|key| match map.get(*key) {
            Some(Value::String(value)) if !value.trim().is_empty() => {
                Some(value.trim().to_string())
            }
            _ => None,
        })
    }

    fn extract_optional_f64(
        map: &Map<String, Value>,
        keys: &[&str],
    ) -> Result<Option<f64>, AppError> {
        for key in keys {
            if let Some(value) = map.get(*key) {
                return match value {
                    Value::Number(number) => number
                        .as_f64()
                        .filter(|parsed| *parsed > 0.0)
                        .ok_or_else(|| AppError::Validation(format!("Invalid {} value", key)))
                        .map(Some),
                    Value::Null => Ok(None),
                    _ => Err(AppError::Validation(format!("Invalid {} value", key))),
                };
            }
        }
        Ok(None)
    }

    fn extract_optional_bool(
        map: &Map<String, Value>,
        keys: &[&str],
    ) -> Result<Option<bool>, AppError> {
        for key in keys {
            if let Some(value) = map.get(*key) {
                return match value {
                    Value::Bool(parsed) => Ok(Some(*parsed)),
                    Value::Null => Ok(None),
                    _ => Err(AppError::Validation(format!("Invalid {} value", key))),
                };
            }
        }
        Ok(None)
    }

    fn extract_optional_port(map: &Map<String, Value>, key: &str) -> Result<Option<i64>, AppError> {
        let Some(value) = map.get(key) else {
            return Ok(None);
        };

        let parsed = match value {
            Value::Number(number) => number
                .as_i64()
                .ok_or_else(|| AppError::Validation(format!("Invalid {} value", key)))?,
            Value::Null => return Ok(None),
            _ => return Err(AppError::Validation(format!("Invalid {} value", key))),
        };

        if !(1..=65535).contains(&parsed) {
            return Err(AppError::Validation(format!("Invalid {} value", key)));
        }
        Ok(Some(parsed))
    }

    pub(super) fn extract_normalized_credentials(
        protocol: &ConnectionProtocol,
        params_map: &mut Map<String, Value>,
    ) -> Result<Map<String, Value>, AppError> {
        let credentials_map = match params_map.remove("credentials") {
            Some(Value::Object(map)) => map,
            Some(Value::Null) | None => Map::new(),
            Some(_) => {
                return Err(AppError::Validation(
                    "Connection credentials must be a JSON object".to_string(),
                ));
            }
        };

        Self::normalize_credentials_map(protocol, credentials_map)
    }

    pub(super) fn extract_normalized_options(
        protocol: &ConnectionProtocol,
        params_map: &mut Map<String, Value>,
    ) -> Result<Map<String, Value>, AppError> {
        let options_map = match params_map.remove("options") {
            Some(Value::Object(map)) => map,
            Some(Value::Null) | None => Map::new(),
            Some(_) => {
                return Err(AppError::Validation(
                    "Connection options must be a JSON object".to_string(),
                ));
            }
        };

        Self::normalize_options_map(protocol, options_map)
    }

    pub(super) fn normalize_credentials_map(
        protocol: &ConnectionProtocol,
        credentials: Map<String, Value>,
    ) -> Result<Map<String, Value>, AppError> {
        let allowed: &[&str] = match protocol {
            ConnectionProtocol::Ssh => &["username", "password", "private_key"],
            ConnectionProtocol::Rdp | ConnectionProtocol::Winrm | ConnectionProtocol::Psrp => {
                &["username", "password", "domain"]
            }
            ConnectionProtocol::Vnc => &["password"],
            ConnectionProtocol::App | ConnectionProtocol::Cctv => &[],
        };

        let mut normalized = Map::new();
        for (key, value) in credentials {
            if !allowed.contains(&key.as_str()) {
                return Err(AppError::Validation(format!(
                    "Unsupported credential key '{}' for protocol '{}'",
                    key,
                    protocol.as_str()
                )));
            }

            match key.as_str() {
                "username" | "domain" => {
                    if let Some(value) =
                        Self::parse_trimmed_string_value(&value, &format!("credentials.{key}"))?
                    {
                        normalized.insert(key, Value::String(value));
                    }
                }
                "password" | "private_key" => {
                    if let Some(value) =
                        Self::parse_string_value(&value, &format!("credentials.{key}"))?
                    {
                        normalized.insert(key, Value::String(value));
                    }
                }
                _ => {}
            }
        }
        if *protocol == ConnectionProtocol::Rdp {
            normalize_rdp_credentials_map(&mut normalized)?;
        }
        Ok(normalized)
    }

    pub(super) fn normalize_options_map(
        protocol: &ConnectionProtocol,
        options: Map<String, Value>,
    ) -> Result<Map<String, Value>, AppError> {
        if options.is_empty() {
            return Ok(Map::new());
        }
        let allowed: &[&str] = match protocol {
            ConnectionProtocol::Rdp => &[
                "color_depth",
                "width",
                "height",
                "dpi",
                "ignore_cert",
                "disable_auth",
                "disable_gfx",
                "force_lossless",
                "security",
                "enable_drive",
            ],
            ConnectionProtocol::Vnc => &["color_depth", "force_lossless"],
            ConnectionProtocol::Ssh => &["shell", "openssh"],
            ConnectionProtocol::Winrm | ConnectionProtocol::Psrp => {
                &["scheme", "transport", "ca_cert"]
            }
            ConnectionProtocol::App | ConnectionProtocol::Cctv => {
                let mut keys: Vec<&str> = options.keys().map(String::as_str).collect();
                keys.sort_unstable();
                return Err(AppError::Validation(format!(
                    "Unsupported connection options for protocol '{}': {}",
                    protocol.as_str(),
                    keys.join(", ")
                )));
            }
        };

        let mut normalized = Map::new();
        for (key, value) in options {
            if !allowed.contains(&key.as_str()) {
                return Err(AppError::Validation(format!(
                    "Unsupported connection option '{}' for protocol '{}'",
                    key,
                    protocol.as_str()
                )));
            }

            match key.as_str() {
                "color_depth" => {
                    if let Some(value) =
                        Self::parse_color_depth_value(&value, "options.color_depth")?
                    {
                        normalized.insert(key, Value::Number(value.into()));
                    }
                }
                "width" | "height" | "dpi" => {
                    if let Some(value) =
                        Self::parse_positive_i64_value(&value, &format!("options.{key}"))?
                    {
                        normalized.insert(key, Value::Number(value.into()));
                    }
                }
                "ignore_cert" | "disable_auth" | "disable_gfx" | "force_lossless"
                | "enable_drive" => {
                    if let Some(value) = Self::parse_bool_value(&value, &format!("options.{key}"))?
                    {
                        normalized.insert(key, Value::Bool(value));
                    }
                }
                "security" => {
                    if let Some(value) = Self::parse_rdp_security_value(&value, "options.security")?
                    {
                        normalized.insert(key, Value::String(value));
                    }
                }
                "shell" => {
                    if let Some(value) = Self::parse_trimmed_string_value(&value, "options.shell")?
                    {
                        if !matches!(value.as_str(), "sh" | "powershell" | "cmd") {
                            return Err(AppError::Validation(
                                "options.shell must be sh, powershell or cmd".to_string(),
                            ));
                        }
                        normalized.insert(key, Value::String(value));
                    }
                }
                "openssh" => {
                    let map = piping_contracts::ssh_options::validate_openssh_value(&value)
                        .map_err(|e| AppError::Validation(e.to_string()))?;
                    let mut obj = Map::new();
                    for (k, v) in map {
                        obj.insert(k, Value::String(v));
                    }
                    normalized.insert(key, Value::Object(obj));
                }
                "scheme" => {
                    if let Some(value) = Self::parse_trimmed_string_value(&value, "options.scheme")?
                    {
                        if !matches!(value.as_str(), "http" | "https") {
                            return Err(AppError::Validation(
                                "options.scheme must be http or https".to_string(),
                            ));
                        }
                        normalized.insert(key, Value::String(value));
                    }
                }
                "transport" => {
                    if let Some(value) =
                        Self::parse_trimmed_string_value(&value, "options.transport")?
                    {
                        if !matches!(value.as_str(), "basic" | "ntlm") {
                            return Err(AppError::Validation(
                                "options.transport must be basic or ntlm".to_string(),
                            ));
                        }
                        normalized.insert(key, Value::String(value));
                    }
                }
                "ca_cert" => {
                    if let Some(value) = Self::parse_string_value(&value, "options.ca_cert")? {
                        normalized.insert(key, Value::String(value));
                    }
                }
                _ => {}
            }
        }
        Ok(normalized)
    }

    fn parse_trimmed_string_value(value: &Value, field: &str) -> Result<Option<String>, AppError> {
        match value {
            Value::Null => Ok(None),
            Value::String(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Ok(None);
                }
                Ok(Some(trimmed.to_string()))
            }
            _ => Err(AppError::Validation(format!("Invalid {field} value"))),
        }
    }

    fn parse_string_value(value: &Value, field: &str) -> Result<Option<String>, AppError> {
        match value {
            Value::Null => Ok(None),
            Value::String(raw) => {
                if raw.trim().is_empty() {
                    return Ok(None);
                }
                Ok(Some(raw.clone()))
            }
            _ => Err(AppError::Validation(format!("Invalid {field} value"))),
        }
    }

    fn parse_positive_i64_value(value: &Value, field: &str) -> Result<Option<i64>, AppError> {
        match value {
            Value::Null => Ok(None),
            Value::Number(number) => number
                .as_i64()
                .filter(|value| *value > 0)
                .map(Some)
                .ok_or_else(|| AppError::Validation(format!("Invalid {field} value"))),
            _ => Err(AppError::Validation(format!("Invalid {field} value"))),
        }
    }

    fn parse_color_depth_value(value: &Value, field: &str) -> Result<Option<i64>, AppError> {
        let Some(value) = Self::parse_positive_i64_value(value, field)? else {
            return Ok(None);
        };
        if matches!(value, 8 | 16 | 24 | 32) {
            Ok(Some(value))
        } else {
            Err(AppError::Validation(format!("Invalid {field} value")))
        }
    }

    fn parse_bool_value(value: &Value, field: &str) -> Result<Option<bool>, AppError> {
        match value {
            Value::Null => Ok(None),
            Value::Bool(value) => Ok(Some(*value)),
            _ => Err(AppError::Validation(format!("Invalid {field} value"))),
        }
    }

    fn parse_rdp_security_value(value: &Value, field: &str) -> Result<Option<String>, AppError> {
        match value {
            Value::Null => Ok(None),
            Value::String(raw) => {
                let normalized = raw.trim().to_ascii_lowercase();
                if normalized.is_empty() {
                    return Ok(None);
                }
                match normalized.as_str() {
                    "any" | "nla" | "rdp" | "tls" => Ok(Some(normalized)),
                    _ => Err(AppError::Validation(format!("Invalid {field} value"))),
                }
            }
            _ => Err(AppError::Validation(format!("Invalid {field} value"))),
        }
    }

    fn reject_unknown_launch_params(
        protocol: &ConnectionProtocol,
        params: &Map<String, Value>,
    ) -> Result<(), AppError> {
        if params.is_empty() {
            return Ok(());
        }

        let mut keys: Vec<&str> = params.keys().map(String::as_str).collect();
        keys.sort_unstable();
        Err(AppError::Validation(format!(
            "Unsupported launch params for protocol '{}': {}",
            protocol.as_str(),
            keys.join(", ")
        )))
    }
}

fn credential_leaf_present(credentials: &Map<String, Value>, key: &str) -> bool {
    credentials
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
}

fn rdp_disable_auth_enabled(options: &Map<String, Value>) -> bool {
    matches!(options.get("disable_auth"), Some(Value::Bool(true)))
}

fn normalize_rdp_credentials_map(credentials: &mut Map<String, Value>) -> Result<(), AppError> {
    let username = credentials
        .remove("username")
        .and_then(|value| value.as_str().map(str::to_string));
    let domain = credentials
        .remove("domain")
        .and_then(|value| value.as_str().map(str::to_string));
    let (username, domain) =
        crate::contexts::connections::domain::normalize_rdp_username_domain(username, domain)
            .map_err(|message| AppError::Validation(message.to_string()))?;
    if let Some(username) = username {
        credentials.insert("username".to_string(), Value::String(username));
    }
    if let Some(domain) = domain {
        credentials.insert("domain".to_string(), Value::String(domain));
    }
    Ok(())
}

fn ensure_required_proxy_credentials(
    protocol: &ConnectionProtocol,
    credentials: &Map<String, Value>,
    options: &Map<String, Value>,
) -> Result<(), AppError> {
    match protocol {
        ConnectionProtocol::Ssh if !credential_leaf_present(credentials, "username") => Err(
            AppError::Validation("SSH credentials.username is required".to_string()),
        ),
        ConnectionProtocol::Rdp
            if !rdp_disable_auth_enabled(options)
                && !credential_leaf_present(credentials, "password") =>
        {
            Err(AppError::Validation(
                "RDP credentials.password is required".to_string(),
            ))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("test object")
    }

    #[test]
    fn service_principal_replaces_only_attributed_credential_leaves() {
        let id = Uuid::new_v4();
        let mut payload = json!({
            "host": id.to_string(),
            "credentials": {"password": id.to_string(), "username": id.to_string()},
            "options": {"shell": id.to_string()}
        });
        let source = SecretLeafAttribution {
            record_id: Uuid::new_v4(),
            field_key: "credentials.password".into(),
            payload_path: "credentials.password".into(),
        };
        let attributions = [(id, vec![source])].into_iter().collect();
        let references = attributed_secret_references(&payload, Some(&attributions)).unwrap();
        let values = [(id, String::from("inert-fixture"))].into_iter().collect();
        replace_service_principal_leaves(&mut payload, &references, &values).unwrap();
        assert_eq!(payload["credentials"]["password"], "inert-fixture");
        assert_eq!(payload["host"], id.to_string());
        assert_eq!(payload["credentials"]["username"], id.to_string());
        assert_eq!(payload["options"]["shell"], id.to_string());
    }

    #[test]
    fn service_principal_rejects_wrong_field_and_unattributed_jump() {
        let id = Uuid::new_v4();
        let payload = json!({"credentials": {"password": id.to_string()}});
        let main_record = Uuid::new_v4();
        let main_key = SecretLeafAttribution {
            record_id: main_record,
            field_key: "credentials.private_key".into(),
            payload_path: "credentials.private_key".into(),
        };
        let attributions = [(id, vec![main_key.clone()])].into_iter().collect();
        assert!(attributed_secret_references(&payload, Some(&attributions)).is_err());

        let jump = json!({"jump": [{"credentials": {"private_key": id.to_string()}}]});
        assert!(attributed_secret_references(&jump, Some(&attributions)).is_err());
        let hop_record = Uuid::new_v4();
        let hop_key = SecretLeafAttribution {
            record_id: hop_record,
            field_key: "credentials.private_key".into(),
            payload_path: "jump.0.credentials.private_key".into(),
        };
        let attributions = [(id, vec![main_key, hop_key])].into_iter().collect();
        let matches = attributed_secret_references(&jump, Some(&attributions)).unwrap();
        assert_eq!(matches[0].record_id, hop_record);
        assert_eq!(matches[0].field_key, "credentials.private_key");
        assert_eq!(matches[0].payload_path, "jump.0.credentials.private_key");
    }

    #[test]
    fn service_principal_rejects_non_string_credential() {
        let payload = json!({"credentials": {"passphrase": 42}});
        assert!(attributed_secret_references(&payload, None).is_err());
    }

    #[test]
    fn inherited_target_secret_source_must_be_shared_or_owned_by_credential_user() {
        use crate::contexts::connection_config::{ConnConfProtocol, resolve_record_params};

        let user = Uuid::new_v4();
        let foreign = Uuid::new_v4();
        let base = ConnConfRecord {
            id: Uuid::new_v4(),
            name: "private base".to_string(),
            description: String::new(),
            protocol: ConnConfProtocol::Ssh,
            base_record_id: None,
            enabled: true,
            owner_user_id: Some(foreign),
            params: json!({"credentials": {"private_key": Uuid::new_v4()}}),
            custom_field_data: json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let mut child = base.clone();
        child.id = Uuid::new_v4();
        child.owner_user_id = None;
        child.base_record_id = Some(base.id);
        child.params = json!({"host": "192.0.2.1"});
        let records = [(base.id, &base), (child.id, &child)].into_iter().collect();
        let resolved = resolve_record_params(&child, &records).unwrap();
        let source_id = resolved.attribution["credentials.private_key"].record_id;
        assert_eq!(source_id, base.id);
        assert!(
            connconf_source_accessible(records.get(&source_id).copied(), Some(user), true).is_err()
        );
        assert!(
            connconf_source_accessible(records.get(&source_id).copied(), Some(foreign), true)
                .unwrap()
        );
        let mut shared = base.clone();
        shared.owner_user_id = None;
        assert!(connconf_source_accessible(Some(&shared), Some(user), true).unwrap());
        assert!(connconf_source_accessible(None, Some(user), true).is_err());
        assert!(!connconf_source_accessible(Some(&base), Some(user), false).unwrap());
    }

    #[test]
    fn rdp_requires_password_unless_auth_is_disabled() {
        let credentials = object(json!({ "username": "operator@example.test" }));
        let options = Map::new();

        let error =
            ensure_required_proxy_credentials(&ConnectionProtocol::Rdp, &credentials, &options)
                .expect_err("RDP without password should be rejected");

        match error {
            AppError::Validation(message) => {
                assert!(
                    message.contains("credentials.password"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("unexpected error variant: {other:?}"),
        }

        let options = object(json!({ "disable_auth": true }));
        ensure_required_proxy_credentials(&ConnectionProtocol::Rdp, &credentials, &options)
            .expect("disable_auth RDP should not require password");
    }

    #[test]
    fn rdp_accepts_present_password_leaf() {
        let credentials = object(json!({
            "username": "operator@example.test",
            "password": "secret-ref"
        }));

        ensure_required_proxy_credentials(&ConnectionProtocol::Rdp, &credentials, &Map::new())
            .expect("an RDP payload with a password should pass");
    }

    #[test]
    fn normalize_rdp_credentials_map_canonicalizes_backslash_username() {
        let mut credentials = object(json!({
            "username": "GRAD\\operator",
            "password": "secret-ref"
        }));

        normalize_rdp_credentials_map(&mut credentials)
            .expect("domain-qualified username should normalize");

        assert_eq!(
            credentials.get("username").and_then(Value::as_str),
            Some("operator")
        );
        assert_eq!(
            credentials.get("domain").and_then(Value::as_str),
            Some("GRAD")
        );
    }

    fn ssh_payload(host: &str, port: u16, credentials: Value) -> Value {
        json!({ "host": host, "port": port, "credentials": credentials })
    }

    /// A Connect-only actor that can also move a target's address must not make
    /// the server export the password or key it stores for that target.
    #[test]
    fn stored_shared_credentials_require_secret_authority() {
        let key = Uuid::new_v4();
        let target = Uuid::new_v4();
        let user = Uuid::new_v4();
        let payload = ssh_payload(
            "198.51.100.7",
            2222,
            json!({ "username": "operator", "private_key": key.to_string() }),
        );
        let paths = stored_credential_paths(&payload, None, &HashSet::new());
        assert_eq!(paths, vec!["credentials.private_key".to_string()]);

        let error = ensure_stored_credentials_authorized(target, Some(user), &paths, None)
            .expect_err("stored key without a target-scoped proof must be denied");
        assert!(matches!(&error, AppError::Forbidden(_)), "{error:?}");
        let proof = StoredCredentialAuthority::test_only_proof(target, Some(user));
        ensure_stored_credentials_authorized(target, Some(user), &paths, Some(&proof))
            .expect("a proof minted for this target and actor permits stored credentials");
        ensure_stored_credentials_authorized(
            target,
            Some(user),
            &paths,
            Some(&StoredCredentialAuthority::test_only_proof(
                Uuid::new_v4(),
                Some(user),
            )),
        )
        .expect_err("a proof for another target must not transfer");
        ensure_stored_credentials_authorized(
            target,
            Some(user),
            &paths,
            Some(&StoredCredentialAuthority::test_only_proof(
                target,
                Some(Uuid::new_v4()),
            )),
        )
        .expect_err("a proof for another actor must not transfer");
    }

    /// A stored plaintext record password is stored material too: the gate runs
    /// before the empty-secret-id early return.
    #[test]
    fn stored_plaintext_credentials_require_secret_authority() {
        let payload = ssh_payload(
            "198.51.100.7",
            22,
            json!({ "username": "operator", "password": "shared-record-literal" }),
        );
        assert_eq!(
            stored_credential_paths(&payload, None, &HashSet::new()),
            vec!["credentials.password".to_string()]
        );
    }

    #[test]
    fn caller_literal_credentials_need_no_secret_authority() {
        let overrides = object(json!({
            "credentials": { "username": "operator", "password": "inline-session-literal" }
        }));
        let payload = ssh_payload(
            "198.51.100.7",
            22,
            json!({ "username": "operator", "password": "inline-session-literal" }),
        );
        assert!(
            stored_credential_paths(&payload, Some(&overrides), &HashSet::new()).is_empty(),
            "credentials supplied by this caller are not stored"
        );
    }

    /// A UUID-shaped credential echoed by the client can name a stored secret,
    /// so echoing it never grants authority.
    #[test]
    fn echoed_secret_reference_grants_no_authority() {
        let secret = Uuid::new_v4();
        let overrides = object(json!({ "credentials": { "password": secret.to_string() } }));
        let payload = ssh_payload(
            "198.51.100.7",
            22,
            json!({ "username": "operator", "password": secret.to_string() }),
        );
        assert_eq!(
            stored_credential_paths(&payload, Some(&overrides), &HashSet::new()),
            vec!["credentials.password".to_string()]
        );
    }

    /// The launching user's own credential set is the only owner-authorized
    /// source; another set's secret is still stored material for this launch.
    #[test]
    fn owner_credential_set_binding_is_the_only_owner_exemption() {
        let owned = Uuid::new_v4();
        let shared = Uuid::new_v4();
        let owned_ids: HashSet<Uuid> = [owned].into_iter().collect();
        let owned_payload = ssh_payload(
            "198.51.100.7",
            22,
            json!({ "username": "operator", "password": owned.to_string() }),
        );
        assert!(stored_credential_paths(&owned_payload, None, &owned_ids).is_empty());
        let shared_payload = ssh_payload(
            "198.51.100.7",
            22,
            json!({ "username": "operator", "password": shared.to_string() }),
        );
        assert_eq!(
            stored_credential_paths(&shared_payload, None, &owned_ids),
            vec!["credentials.password".to_string()]
        );
    }

    #[test]
    fn jump_hop_keys_are_always_stored_credentials() {
        let host_key = Uuid::new_v4();
        let hop_key = Uuid::new_v4();
        let payload = json!({
            "host": "198.51.100.7",
            "port": 2222,
            "credentials": { "username": "operator", "private_key": host_key.to_string() },
            "jump": [{
                "host": "198.51.100.8",
                "port": 2201,
                "credentials": { "username": "bastion", "private_key": hop_key.to_string() }
            }]
        });
        let paths = stored_credential_paths(&payload, None, &HashSet::new());
        assert!(paths.contains(&"credentials.private_key".to_string()));
        assert!(paths.contains(&"jump.0.credentials.private_key".to_string()));
    }

    /// Moving a target's address or picking a new port does not change the
    /// authority a launch needs for stored credentials.
    #[test]
    fn endpoint_relocation_does_not_relax_stored_credential_authority() {
        let key = Uuid::new_v4();
        let pinned = ssh_payload(
            "198.51.100.7",
            2222,
            json!({ "username": "operator", "private_key": key.to_string() }),
        );
        let relocated = ssh_payload(
            "203.0.113.99",
            65022,
            json!({ "username": "operator", "private_key": key.to_string() }),
        );
        assert_eq!(
            stored_credential_paths(&pinned, None, &HashSet::new()),
            stored_credential_paths(&relocated, None, &HashSet::new())
        );
        assert!(
            ensure_stored_credentials_authorized(
                Uuid::new_v4(),
                None,
                &["credentials.private_key".to_string()],
                None
            )
            .is_err()
        );
    }
}
