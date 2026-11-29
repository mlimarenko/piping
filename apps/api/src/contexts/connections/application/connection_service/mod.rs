//! Connection application service for sessions, proxy nodes and routing.
use piping_inventory_domain::config::constants::{
    PROXY_NODE_ID_ENV_KEY, PROXY_NODE_SECRET_ENV_KEY,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;

use chrono::Utc;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::routing_decision_service::{ConnectionRoutingDecision, RoutingDecisionService};
use crate::contexts::connection_config::{
    ConnConfAssignment, ConnConfAssignmentRepository, ConnConfRecord, ConnConfRecordRepository,
    ConnConfScope, LaunchAccount,
};
use crate::contexts::connections::domain::{
    ConnectionLaunchParams, ConnectionProtocol, ConnectionSession, ConnectionStatus,
    ConnectionTemplate, NewProxyNodeAssignment, ProxyNode, ProxyNodeAssignment,
    TargetProxyAssignment, UpdateProxyNodeAssignment, UserCredentialSet,
};
use crate::contexts::connections::infrastructure::persistence::ConnectionRepository;
use crate::contexts::connections::infrastructure::{
    ConnectionSessionFilter, ConnectionTemplateFilter, ProxyNodeAssignmentFilter, ProxyNodeFilter,
    UserCredentialSetFilter,
};
use crate::integrations::proxy::{ProxyClient, ProxyCredential, generate_proxy_secret_material};
use piping_inventory_domain::access_control::domain::{Action, PolicyDecision, ServicePrincipalId};
use piping_inventory_domain::audit::application::AuditRecorder;
use piping_inventory_domain::audit::domain::{
    AuditContext, AuditCorrelation, AuditEmitter, AuditEmitterKind, AuditEvent,
    AuditLifecycleState, AuditOutcome, AuditSessionState,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::application::TargetMaterializer;
use piping_inventory_domain::observability::{
    EventFields, LogLevel, instrument_span, log_connection_event, log_error_event, log_event,
    metrics, operation_span, proxy_call_span,
};
use piping_inventory_domain::secrets::application::{
    ApplySecretFieldIntentInput, PROXY_NODE_CREDENTIAL_CONSUMER_TYPE, SecretFieldIntent,
    SecretFieldIntentService, SecretStore, SecretVisibilityChecker,
};
use piping_inventory_domain::secrets::domain::user_connection_credentials::{
    USER_CONNECTION_CREDENTIAL_FIELD_KEY_RDP_PASSWORD,
    USER_CONNECTION_CREDENTIAL_FIELD_KEY_RDP_USERNAME,
    USER_CONNECTION_CREDENTIAL_FIELD_KEY_SSH_PASSWORD,
    USER_CONNECTION_CREDENTIAL_FIELD_KEY_SSH_PRIVATE_KEY,
    USER_CONNECTION_CREDENTIAL_FIELD_KEY_VNC_PASSWORD,
    USER_CONNECTION_CREDENTIAL_SET_CONSUMER_TYPE,
};
use piping_inventory_domain::secrets::infrastructure::persistence::SecretRepository;
use piping_inventory_domain::shared::request_context::RequestContext;

mod connconf_resolve;
mod entry_selector;
mod lifecycle;
mod logging;
mod proxy_payload;
mod routing;
mod session_credentials;
mod sessions;
mod validation;
pub use connconf_resolve::{
    LaunchRouteEvidence, SshRecordDelegationAuthorizer, SshRecordPurpose,
    ensure_ssh_launch_route_unchanged,
};
pub(crate) use proxy_payload::normalize_launch_params;

#[cfg(test)]
mod tests;

use entry_selector::{EntrySelectorKind, parse_connection_entry_selector};
use logging::summarize_payload_for_log;
use routing::{resolve_primary_endpoint, substitute_config_placeholders};
use validation::{
    ENDPOINT_REASON_NOT_BOUND_TO_TARGET, ENDPOINT_REASON_UNRESOLVED, endpoint_validation_error,
};

fn session_audit_context(
    session: &ConnectionSession,
    outcome: AuditOutcome,
    emitter: AuditEmitterKind,
    request_id: Option<&str>,
) -> AuditContext {
    let state = match session.status {
        ConnectionStatus::Pending => AuditSessionState::Pending,
        ConnectionStatus::Active => AuditSessionState::Active,
        ConnectionStatus::Disconnected => AuditSessionState::Disconnected,
        ConnectionStatus::Terminated => AuditSessionState::Terminated,
        ConnectionStatus::Failed => AuditSessionState::Failed,
    };
    AuditContext {
        outcome,
        state: Some(AuditLifecycleState::Session(state)),
        emitter: Some(AuditEmitter {
            kind: emitter,
            id: None,
        }),
        correlation: AuditCorrelation {
            request_id: request_id.and_then(|value| Uuid::parse_str(value).ok()),
            session_id: Some(session.id),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn bounded_audit_text(value: Option<&str>) -> Option<&str> {
    value.filter(|text| {
        !text.is_empty()
            && text.len()
                <= piping_inventory_domain::audit::domain::event_context::MAX_AUDIT_LABEL_BYTES
            && !text.chars().any(char::is_control)
    })
}

pub struct ConnectionService<R, P, A, M, SR, SS>
where
    R: ConnectionRepository,
    P: ProxyClient,
    A: AuditRecorder,
    M: TargetMaterializer,
    SR: SecretRepository,
    SS: SecretStore,
{
    repository: Arc<R>,
    proxy_client: Arc<P>,
    routing_decisions: Arc<RoutingDecisionService<R>>,
    audit_service: Arc<A>,
    materializer: Arc<M>,
    secret_repository: Arc<SR>,
    secret_store: Arc<SS>,
    session_credentials: session_credentials::SessionCredentials,
    /// Connection-config (`connconf_*`) repositories: the canonical source for
    /// connect-time effective config. The connect
    /// path resolves effective config from these and no longer reads the
    /// `piping.connections` config-context envelope.
    connconf_records: Arc<dyn ConnConfRecordRepository>,
    connconf_assignments: Arc<dyn ConnConfAssignmentRepository>,
}

/// Constructor dependencies for [`ConnectionService`], grouped so the
/// constructor stays within the argument-count bound. Field names mirror the
/// stored service fields.
pub struct ConnectionServiceDeps<R, P, A, M, SR, SS> {
    pub repository: Arc<R>,
    pub proxy_client: Arc<P>,
    pub audit_service: Arc<A>,
    pub materializer: Arc<M>,
    pub secret_repository: Arc<SR>,
    pub secret_store: Arc<SS>,
    pub auth_session_ttl_seconds: std::num::NonZeroU64,
    pub connconf_records: Arc<dyn ConnConfRecordRepository>,
    pub connconf_assignments: Arc<dyn ConnConfAssignmentRepository>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum UserCredentialSetMergePolicy {
    FillMissing,
    OverrideExisting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CredentialMergePreference {
    ContextFirst,
    PersonalFirst,
}

#[derive(Debug, Clone)]
pub struct CreateProxyNodeInput {
    pub name: String,
    pub slug: String,
    pub base_url: String,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct ProxyNodeBootstrap {
    pub node_id: String,
    pub node_slug: String,
    pub node_secret: String,
    pub env: BTreeMap<String, String>,
    pub docker_run_command: String,
}

#[derive(Debug, Clone)]
pub struct CreatedProxyNode {
    pub node: ProxyNode,
    pub bootstrap: ProxyNodeBootstrap,
}

#[derive(Debug, Clone)]
pub struct ConnectionProxyRoute {
    pub proxy_base_url: Option<String>,
    pub credential: Option<ProxyCredential>,
}

#[derive(Debug, Clone)]
pub struct UpdateProxyNodeInput {
    pub name: String,
    pub slug: String,
    pub base_url: String,
    pub enabled: bool,
}

fn overlay_endpoint_aliases_from_target_namespace(
    resolution_context: &mut Map<String, Value>,
    namespace: &Value,
) {
    let Value::Object(target) = namespace else {
        return;
    };

    for key in ["primary_ip4", "primary_ip6"] {
        let current_is_missing = resolution_context
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .is_none_or(str::is_empty);
        if !current_is_missing {
            continue;
        }

        let Some(value) = target
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };

        resolution_context.insert(key.to_string(), Value::String(value.to_string()));
    }
}

fn normalize_endpoint_host_value(host: &str) -> Option<String> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_brackets = trimmed
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(trimmed);
    let ip_part = without_brackets
        .split('/')
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    IpAddr::from_str(ip_part)
        .ok()
        .map(|value| value.to_string())
}

#[derive(Debug, Clone)]
pub struct CreateProxyNodeAssignmentInput {
    pub proxy_node_id: Uuid,
    pub scope_type: ConnConfScope,
    pub scope_id: Option<Uuid>,
    pub weight: Option<i32>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateProxyNodeAssignmentInput {
    pub proxy_node_id: Option<Uuid>,
    pub scope_type: Option<ConnConfScope>,
    pub scope_id: Option<Uuid>,
    pub weight: Option<i32>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct CreateSessionInput {
    pub target_id: Uuid,
    pub user_id: Uuid,
    pub protocol: ConnectionProtocol,
    pub client_ip: Option<String>,
    pub audit_auth_method: Option<String>,
    pub audit_api_token_id: Option<Uuid>,
    pub session_metadata: Option<Value>,
    pub template_id: Option<Uuid>,
    pub protocol_params: Option<ConnectionLaunchParams>,
    pub requested_proxy_node_id: Option<Uuid>,
    pub require_embedded_proxy: bool,
}

#[derive(Debug, Clone)]
pub struct ResolveSshExecutionLaunchInput {
    pub execution_id: Uuid,
    pub target_id: Uuid,
    /// Whose personal credential set may overlay the shared account, if any.
    pub credential_user_id: Option<Uuid>,
    /// The authenticated actor whose live authority on the concrete target gates
    /// stored-credential export. This is NOT the credential user: a
    /// device-management command uses the shared account
    /// (`credential_user_id: None`) on behalf of the requesting operator. `None`
    /// (no live actor) never exports stored credentials.
    pub authority_actor_id: Option<Uuid>,
    pub session_metadata: Option<Value>,
    pub protocol_params: Option<ConnectionLaunchParams>,
    pub requested_proxy_node_id: Option<Uuid>,
}

/// In-memory SSH launch material for non-interactive workers.
///
/// `proxy_payload` contains resolved credentials and must never be persisted or
/// returned by REST/MCP handlers. It exists so durable workers can reuse the
/// same connection-config, user credential set, secret fence, endpoint-bound,
/// and proxy-routing hardening as interactive SSH without creating a browser
/// connection session.
#[derive(Debug, Clone)]
pub struct ResolvedSshExecutionLaunch {
    pub target_id: Uuid,
    pub credential_user_id: Option<Uuid>,
    pub endpoint_host: String,
    pub routing_decision: ConnectionRoutingDecision,
    pub proxy_payload: Value,
}

/// The canonical stored-credential action set a non-session caller has proven
/// for ONE concrete connection target.
///
/// The connection service re-evaluates this set itself, with the target's
/// resolved inventory attributes, at the moment stored credentials would be
/// materialized. Callers name the kind; they never pass a decision or a boolean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredCredentialDelegation {
    /// Scheduled/worker automation: the existing live launch gate —
    /// `Connect` plus `DelegateCredentials` on the concrete target.
    AutomationLaunch,
    /// Device management running an SSH command on the actor's behalf.
    ///
    /// Requires the route's `DeviceUsers` grant on the concrete target **and**
    /// explicit credential authority — `Secret` or `DelegateCredentials` on the
    /// same target. `DeviceUsers` alone is an operation grant and never exports
    /// saved credentials.
    DeviceManagement,
}

impl StoredCredentialDelegation {
    /// The action the operation itself already requires at its route. This is
    /// NOT credential authority: on its own it never exports stored credentials.
    fn operation_actions(self) -> &'static [Action] {
        match self {
            Self::AutomationLaunch => &[Action::Connect],
            Self::DeviceManagement => &[Action::DeviceUsers],
        }
    }

    /// Explicit credential authority for the delegation. `AutomationLaunch`
    /// requires the existing live delegation grant; `DeviceManagement` accepts
    /// Secret OR DelegateCredentials on the concrete target. The internal mode
    /// name never confers authority by itself.
    fn credential_actions(self) -> &'static [Action] {
        match self {
            Self::AutomationLaunch => &[Action::DelegateCredentials],
            Self::DeviceManagement => &[Action::Secret, Action::DelegateCredentials],
        }
    }
}

/// Proof that ONE launch may materialize stored (server-held) credentials for
/// ONE concrete target on behalf of ONE actor.
///
/// The fields are private and there is no public constructor: a value exists
/// only as the return of [`ConnectionService::authorize_stored_credentials`] or
/// [`ConnectionService::authorize_delegated_stored_credentials`], both of which
/// evaluate the target's live policy first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredCredentialAuthority {
    target_id: Uuid,
    actor_id: Option<Uuid>,
}

impl StoredCredentialAuthority {
    #[must_use]
    pub fn target_id(self) -> Uuid {
        self.target_id
    }

    /// Whether this proof covers exactly this target and actor. A proof never
    /// transfers to another target, another actor, or an anonymous launch.
    #[must_use]
    pub fn covers(self, target_id: Uuid, actor_id: Option<Uuid>) -> bool {
        self.target_id == target_id && self.actor_id == actor_id
    }

    /// Unit-test constructor. Production code has no unchecked constructor: a
    /// proof exists only as the return of the authorizing service methods.
    #[cfg(test)]
    pub(super) fn test_only_proof(target_id: Uuid, actor_id: Option<Uuid>) -> Self {
        Self {
            target_id,
            actor_id,
        }
    }
}

/// One SSH credential leaf and its exact shared record binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributedSecretReference {
    pub secret_id: Uuid,
    pub payload_path: String,
    pub record_id: Uuid,
    pub field_key: String,
}

/// Read exactly the attributed credentials in one database snapshot. Check the
/// target, prepared route, every contributing record, live secret grants and
/// bindings before reading ciphertext. The caller has no other value source.
#[async_trait::async_trait]
pub trait ServicePrincipalSecretGate: Send + Sync {
    async fn read_secret_values(
        &self,
        principal: ServicePrincipalId,
        target_id: Uuid,
        protocol: &ConnectionProtocol,
        route: &LaunchRouteEvidence,
        references: &[AttributedSecretReference],
    ) -> Result<HashMap<Uuid, String>, AppError>;
}

/// A validated service principal's authority over one launch's credential
/// export.
///
/// `principal` is opaque and exists only as the return of the validated loader
/// (`load_service_principal`); the id alone grants nothing. The launch resolver
/// never infers a user from it, never applies a personal credential set, keeps
/// any actor identity out of the launch, and accepts no credential leaf that is
/// not an identified, gated secret reference.
#[derive(Clone, Copy)]
pub struct ServicePrincipalLaunchAuthority<'a> {
    pub principal: ServicePrincipalId,
    /// The gate that authorizes and reads this launch's secret set. Required:
    /// there is no gate-less construction and therefore no fallback to the
    /// generic store.
    pub secret_gate: &'a dyn ServicePrincipalSecretGate,
}

/// The one denial for stored-credential materialization. It carries no secret
/// value and no client-supplied wording.
fn stored_credential_forbidden() -> AppError {
    AppError::Forbidden(
        "Stored connection credentials require Secret permission on the connection target; provide credentials with the launch or request Secret access"
            .to_string(),
    )
}

/// Log and deny. The resolver calls this once, with the exact credential leaves
/// that would have been exported.
fn stored_credential_denied(
    target_id: Uuid,
    actor_id: Option<Uuid>,
    stored_paths: &[String],
) -> AppError {
    log_event(
        LogLevel::Warning,
        "connection.secrets.stored_credential.denied",
        EventFields::default()
            .with_operation("stored_credential_authority")
            .with_resource("target_id", target_id.to_string())
            .with_context(
                "user_id",
                actor_id.map_or_else(|| "none".to_string(), |id| id.to_string()),
            )
            .with_context("stored_credential_paths", stored_paths.join(",")),
    );
    stored_credential_forbidden()
}

/// Log and deny a service-principal credential export that has no attributable
/// reference for a credential leaf, or whose gate refused or returned a set that
/// is not exactly the requested one.
fn service_principal_secret_denied(
    target_id: Uuid,
    principal: ServicePrincipalId,
    reason: &str,
    details: &[String],
) -> AppError {
    log_event(
        LogLevel::Warning,
        "connection.secrets.service_principal.denied",
        EventFields::default()
            .with_operation("service_principal_secret_authority")
            .with_resource("target_id", target_id.to_string())
            .with_context("service_principal_id", principal.get().to_string())
            .with_context("reason", reason)
            .with_context("details", details.join(",")),
    );
    AppError::Forbidden(
        "Service principal credentials require a live credential grant on this connection target"
            .to_string(),
    )
}

/// A launch's transport inputs, independent of which principal exports the
/// credentials.
struct ExecutionLaunchRequest {
    execution_id: Uuid,
    target_id: Uuid,
    credential_user_id: Option<Uuid>,
    session_metadata: Option<Value>,
    protocol_params: Option<ConnectionLaunchParams>,
    requested_proxy_node_id: Option<Uuid>,
}

/// Who may export stored connection credentials for one launch.
enum SecretExportAuthority<'a> {
    /// The live request user: `Secret` on the target, or the named delegation.
    User {
        actor_id: Option<Uuid>,
        delegation: Option<StoredCredentialDelegation>,
    },
    /// A validated service principal whose gate authorizes and reads the launch's
    /// exact secret set.
    ServicePrincipal(ServicePrincipalLaunchAuthority<'a>),
}

struct ConnConfLaunchResolution {
    fields: ConnectionLaunchParams,
    secret_attributions: HashMap<Uuid, Vec<connconf_resolve::SecretLeafAttribution>>,
}

/// Resolved launch options for one device + protocol: the ordered shared
/// accounts (Option A, non-merging) plus the caller's personal credential sets
/// only when a connection-config record makes this protocol available for the
/// target.
///
/// Returned in-process to the REST handler, which redacts secret leaves down to
/// presence-only before serialization (secrets are NEVER returned over the
/// wire). The ordering of [`Self::shared_accounts`] is the entry_id index
/// contract: index `i` maps to `config:connconf:<proto>:<i>`.
pub struct ConnectionLaunchOptions {
    /// Ordered shared launch accounts from `resolve_launch_accounts`. The slice
    /// index is the `config:connconf:<proto>:<index>` entry index.
    pub shared_accounts: Vec<LaunchAccount>,
    /// The caller's personal credential sets for this protocol, in the order the
    /// repository returns them. This is empty when no shared connection-config
    /// account applies; personal sets are credential overlays, not a source of
    /// target/protocol availability. The slice index is the
    /// `user:connconf:<proto>:<index>:<uuid>` entry index.
    pub personal_credential_sets: Vec<UserCredentialSet>,
}

/// The protocol-INDEPENDENT DB inputs the shared launch-account resolver needs
/// for one target: its scope ancestry, the assignments matching those scopes,
/// and the connection-config records.
///
/// None of the three depends on the protocol, so a caller resolving several
/// protocols for the same target (the launch-options endpoint walks all five)
/// loads this ONCE via
/// [`ConnectionService::load_shared_launch_inputs`] and reuses it, instead of
/// repeating the three round-trips per protocol.
pub struct SharedLaunchInputs {
    device_scopes: Vec<(ConnConfScope, Option<Uuid>)>,
    assignments: Vec<ConnConfAssignment>,
    records: Vec<ConnConfRecord>,
}

#[derive(Debug, Clone)]
struct LaunchCredentialSelection {
    /// Entry index from any (`config:`/`user:`) selector matching the protocol.
    /// Kind-agnostic; gates entry-driven override validation only.
    selected_entry_index: Option<usize>,
    /// Shared-account index, set ONLY for a `config:` selector. This is the index
    /// into the ordered launch-account list (the entry_id ordering contract); a
    /// `user:` selector's index addresses a personal credential set, NOT a shared
    /// account, so it must not drive shared-account selection.
    selected_config_entry_index: Option<usize>,
    /// Legacy `user:config-context:*` selectors encoded the shared entry index
    /// plus a personal credential set id. If there are no shared entries at all,
    /// fall back to the personal set instead of treating index 0 as invalid.
    allow_missing_selected_config_entry: bool,
    selected_user_credential_set: Option<UserCredentialSet>,
    selected_user_credential_set_params: Option<ConnectionLaunchParams>,
    credential_set_merge_policy: UserCredentialSetMergePolicy,
}

/// Select ONE launch account from the ordered shared-account list, honoring the
/// entry_id ordering contract (index = position in the ordered `Vec`, see
/// `connection_config::resolve_launch_accounts`).
///
/// * `Some(i)`: the account at index `i`, or [`AppError::Validation`] when `i`
///   is out of range (never an out-of-bounds panic).
/// * `None` (default launch): the account at index 0 when accounts exist. With
///   no identity accounts the resolver returns exactly ONE fallback account
///   equal to the merged config, so default selection of index 0 reproduces the
///   single-config connect behavior with no regression.
///
/// Returns `Ok(None)` only when the account list is empty (no `connconf` config
/// applies). Personal credential sets are identity overlays, not protocol
/// availability; callers must not treat this as permission to launch a
/// personal-only session.
/// Pure: no I/O, so the selection logic is unit-testable without a database.
fn select_launch_account(
    accounts: &[LaunchAccount],
    selected_entry_index: Option<usize>,
) -> Result<Option<&LaunchAccount>, AppError> {
    match selected_entry_index {
        Some(index) => accounts.get(index).map(Some).ok_or_else(|| {
            AppError::Validation(format!(
                "Selected connection-config account index {index} is out of range (have {})",
                accounts.len()
            ))
        }),
        None => Ok(accounts.first()),
    }
}

pub(crate) fn user_credential_payload_fields(
    protocol: &ConnectionProtocol,
) -> &'static [(&'static str, &'static str, bool)] {
    match protocol {
        ConnectionProtocol::Ssh => &[
            (
                "password",
                USER_CONNECTION_CREDENTIAL_FIELD_KEY_SSH_PASSWORD,
                true,
            ),
            (
                "private_key",
                USER_CONNECTION_CREDENTIAL_FIELD_KEY_SSH_PRIVATE_KEY,
                true,
            ),
        ],
        ConnectionProtocol::Rdp => &[
            (
                "username",
                USER_CONNECTION_CREDENTIAL_FIELD_KEY_RDP_USERNAME,
                false,
            ),
            (
                "password",
                USER_CONNECTION_CREDENTIAL_FIELD_KEY_RDP_PASSWORD,
                true,
            ),
        ],
        ConnectionProtocol::Vnc => &[(
            "password",
            USER_CONNECTION_CREDENTIAL_FIELD_KEY_VNC_PASSWORD,
            true,
        )],
        ConnectionProtocol::App
        | ConnectionProtocol::Cctv
        | ConnectionProtocol::Winrm
        | ConnectionProtocol::Psrp => &[],
    }
}

pub(crate) fn merge_launch_params_map_values(
    base: &mut ConnectionLaunchParams,
    overlay: ConnectionLaunchParams,
    merge_policy: UserCredentialSetMergePolicy,
) {
    for (key, value) in overlay {
        if matches!(key.as_str(), "credentials" | "options") {
            match (base.get_mut(&key), value) {
                (Some(Value::Object(base_object)), Value::Object(overlay_object)) => {
                    for (child_key, child_value) in overlay_object {
                        if merge_policy == UserCredentialSetMergePolicy::OverrideExisting
                            || !base_object.contains_key(&child_key)
                        {
                            base_object.insert(child_key, child_value);
                        }
                    }
                    continue;
                }
                (_, replacement) => {
                    base.insert(key, replacement);
                    continue;
                }
            }
        }

        if merge_policy == UserCredentialSetMergePolicy::OverrideExisting
            || !base.contains_key(&key)
        {
            base.insert(key, value);
        }
    }
}

fn merge_required_connconf_params(
    protocol: &ConnectionProtocol,
    host_default_params: Option<ConnectionLaunchParams>,
    user_set_params: Option<ConnectionLaunchParams>,
    merge_policy: UserCredentialSetMergePolicy,
) -> Result<ConnectionLaunchParams, AppError> {
    match (host_default_params, user_set_params) {
        (Some(mut defaults), Some(user_set_params)) => {
            merge_launch_params_map_values(&mut defaults, user_set_params, merge_policy);
            Ok(defaults)
        }
        (Some(defaults), None) => Ok(defaults),
        (None, _) => Err(AppError::Validation(format!(
            "No default {} connection config found in host config",
            protocol.as_str()
        ))),
    }
}

fn filter_client_credentials(
    protocol: &ConnectionProtocol,
    mut credentials: Map<String, Value>,
) -> Map<String, Value> {
    // Minimize what leaves the server (constitution 1 + 3.3): only what the browser-side
    // client must know for protocol auth.
    let allowed: &[&str] = match protocol {
        ConnectionProtocol::Vnc => &["password"],
        ConnectionProtocol::Rdp | ConnectionProtocol::Winrm | ConnectionProtocol::Psrp => {
            &["username", "password", "domain"]
        }
        ConnectionProtocol::Ssh => &["username", "password", "private_key"],
        ConnectionProtocol::App | ConnectionProtocol::Cctv => &[],
    };

    credentials.retain(|key, _| allowed.contains(&key.as_str()));
    credentials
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
    pub fn new(deps: ConnectionServiceDeps<R, P, A, M, SR, SS>) -> Self {
        let ConnectionServiceDeps {
            repository,
            proxy_client,
            audit_service,
            materializer,
            secret_repository,
            secret_store,
            auth_session_ttl_seconds,
            connconf_records,
            connconf_assignments,
        } = deps;
        let routing_decisions = Arc::new(RoutingDecisionService::new(repository.clone()));
        Self {
            repository,
            proxy_client,
            routing_decisions,
            audit_service,
            materializer,
            secret_repository,
            secret_store,
            session_credentials: session_credentials::SessionCredentials::new(
                auth_session_ttl_seconds,
            ),
            connconf_records,
            connconf_assignments,
        }
    }

    async fn proxy_assignment_scopes(
        &self,
        target_id: Uuid,
    ) -> Result<Vec<(ConnConfScope, Option<Uuid>)>, AppError> {
        let Some(device_scope_ids) = self
            .connconf_assignments
            .get_device_scopes(target_id)
            .await?
        else {
            return Ok(vec![(ConnConfScope::Global, None)]);
        };
        Ok(connconf_resolve::build_device_scopes(&device_scope_ids))
    }

    /// Resolve the selected account using the same ordering as launch options.
    async fn resolve_connconf_launch_params(
        &self,
        target_id: Uuid,
        protocol: &ConnectionProtocol,
        selection: connconf_resolve::LaunchAccountSelection,
        evidence: Option<&mut LaunchRouteEvidence>,
    ) -> Result<Option<ConnConfLaunchResolution>, AppError> {
        let inputs = self.load_shared_launch_inputs(target_id).await?;
        let accounts = connconf_resolve::shared_launch_accounts(inputs.as_ref(), protocol)?;
        let Some(account) = connconf_resolve::select_connect_launch_account(&accounts, selection)?
        else {
            return Ok(None);
        };

        if let Some(evidence) = evidence {
            let inputs = inputs.as_ref().ok_or_else(|| {
                AppError::Internal("Selected account has no resolution inputs".into())
            })?;
            evidence.capture_account(account, &inputs.records)?;
        }
        let Some(mapped) =
            connconf_resolve::map_effective_params(&account.params, &account.attribution)
        else {
            return Ok(None);
        };
        Ok(Some(ConnConfLaunchResolution {
            fields: mapped.fields,
            secret_attributions: mapped.secret_attributions,
        }))
    }

    fn resolve_config_placeholders_in_launch_params(
        params: Option<ConnectionLaunchParams>,
        resolution_context: &Value,
    ) -> Result<Option<ConnectionLaunchParams>, AppError> {
        let Some(params) = params else {
            return Ok(None);
        };

        let mut value = Value::Object(params);
        substitute_config_placeholders(&mut value, resolution_context)?;
        let Value::Object(map) = value else {
            return Err(AppError::Internal(
                "Failed to normalize launch params after placeholder substitution".to_string(),
            ));
        };
        Ok(Some(map))
    }

    fn launch_params_have_endpoint_host(params: Option<&ConnectionLaunchParams>) -> bool {
        params
            .and_then(|params| params.get("host"))
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|host| !host.is_empty())
    }

    fn fill_host_from_primary_endpoint(
        template_defaults: Option<&ConnectionLaunchParams>,
        protocol_params: Option<ConnectionLaunchParams>,
        resolution_context: &Value,
    ) -> Option<ConnectionLaunchParams> {
        if Self::launch_params_have_endpoint_host(template_defaults)
            || Self::launch_params_have_endpoint_host(protocol_params.as_ref())
        {
            return protocol_params;
        }

        let Some(endpoint_host) = resolve_primary_endpoint(resolution_context) else {
            return protocol_params;
        };

        let mut params = protocol_params.unwrap_or_default();
        params.insert("host".to_string(), Value::String(endpoint_host));
        Some(params)
    }

    /// Builds the per-launch placeholder resolution context: a CLONE of the
    /// materialized `host_config` (which already carries the top-level
    /// `primary_ip4`/`primary_ip6`) with the reserved `target` key overlaid from
    /// the authoritative per-launch namespace. The overlay is never persisted and
    /// never merged into the cached config. When the target matches neither a
    /// device nor a VM, the `target` key is omitted and `host_config` is returned
    /// unchanged.
    async fn build_launch_resolution_context(
        &self,
        target_id: Uuid,
        host_config: &Value,
    ) -> Result<Value, AppError> {
        let mut resolution_context = host_config.clone();
        if let Some(namespace) = self
            .materializer
            .load_target_variable_namespace(target_id)
            .await?
            && let Value::Object(map) = &mut resolution_context
        {
            overlay_endpoint_aliases_from_target_namespace(map, &namespace);
            map.insert("target".to_string(), namespace);
        }
        Ok(resolution_context)
    }

    async fn ensure_endpoint_bound_to_target(
        &self,
        target_id: Uuid,
        protocol: &ConnectionProtocol,
        payload_host: Option<&str>,
    ) -> Result<String, AppError> {
        let Some(raw_host) = payload_host
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Err(endpoint_validation_error(
                ENDPOINT_REASON_UNRESOLVED,
                "Connection host is required after payload normalization",
            ));
        };

        let Some(endpoint_host) = normalize_endpoint_host_value(raw_host) else {
            return Err(endpoint_validation_error(
                ENDPOINT_REASON_UNRESOLVED,
                format!("Connection endpoint '{raw_host}' is not a valid IP address"),
            ));
        };

        let is_bound = self
            .repository
            .is_endpoint_bound_to_target(target_id, &endpoint_host)
            .await?;
        if is_bound {
            return Ok(endpoint_host);
        }

        log_event(
            LogLevel::Warning,
            "connection.endpoint.validation.failed",
            EventFields::default()
                .with_operation("create_session")
                .with_resource("target", target_id.to_string())
                .with_context("target_entity_type", "device_or_vm")
                .with_context("target_entity_id", target_id.to_string())
                .with_context("endpoint_field", "host")
                .with_context("endpoint_value", endpoint_host.clone())
                .with_context("protocol", protocol.as_str().to_string())
                .with_context("reason_code", ENDPOINT_REASON_NOT_BOUND_TO_TARGET),
        );

        Err(endpoint_validation_error(
            ENDPOINT_REASON_NOT_BOUND_TO_TARGET,
            format!(
                "Target address ({endpoint_host}) is not assigned to any of the target's inventory interfaces, so the connection is blocked. Assign the address to a device/VM interface and try again."
            ),
        ))
    }

    async fn resolve_user_credential_set_for_launch(
        &self,
        user_id: Uuid,
        protocol: &ConnectionProtocol,
        selected_credential_set_id: Uuid,
    ) -> Result<UserCredentialSet, AppError> {
        let set = self
            .repository
            .get_user_credential_set(selected_credential_set_id)
            .await?
            .ok_or_else(|| AppError::Validation("Selected credential set not found".to_string()))?;
        if set.user_id != user_id {
            return Err(AppError::Forbidden(
                "Selected credential set is owned by another user".to_string(),
            ));
        }
        if set.protocol != *protocol {
            return Err(AppError::Validation(format!(
                "Selected credential set protocol '{}' does not match launch protocol '{}'",
                set.protocol.as_str(),
                protocol.as_str()
            )));
        }
        Ok(set)
    }

    async fn resolve_default_user_credential_set_for_launch(
        &self,
        user_id: Uuid,
        protocol: &ConnectionProtocol,
    ) -> Result<Option<UserCredentialSet>, AppError> {
        // Unpaged: default resolution must see every set for the protocol.
        let (sets, _) = self
            .repository
            .list_user_credential_sets(
                UserCredentialSetFilter {
                    user_id: vec![user_id],
                    protocol: vec![protocol.clone()],
                    is_default: Vec::new(),
                    sort: None,
                },
                None,
                None,
            )
            .await?;
        let mut defaults = sets.into_iter().filter(|set| set.is_default);
        let Some(default_set) = defaults.next() else {
            return Ok(None);
        };
        if defaults.next().is_some() {
            return Err(AppError::Conflict(format!(
                "Multiple default credential sets found for protocol '{}'",
                protocol.as_str()
            )));
        }
        Ok(Some(default_set))
    }

    async fn resolve_launch_credential_selection(
        &self,
        user_id: Option<Uuid>,
        protocol: &ConnectionProtocol,
        session_metadata: Option<&Value>,
    ) -> Result<LaunchCredentialSelection, AppError> {
        let entry_selector = session_metadata
            .and_then(|value| value.get("entryId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let entry_selector = match entry_selector {
            Some(raw) => parse_connection_entry_selector(raw)?,
            None => None,
        };
        let selected_entry_index = entry_selector
            .as_ref()
            .filter(|sel| sel.protocol == protocol.as_str())
            .map(|sel| sel.index);
        // Only a `config:` selector's index addresses the ordered shared-account
        // list in the connconf contract. Legacy `user:config-context:*`
        // selectors used the index for the shared entry and appended a personal
        // credential set id; keep that compatibility without applying it to the
        // new `user:connconf:*` personal-set index.
        let selected_config_entry_index = entry_selector
            .as_ref()
            .filter(|sel| {
                sel.protocol == protocol.as_str()
                    && (sel.kind == EntrySelectorKind::Config
                        || (sel.kind == EntrySelectorKind::User
                            && sel.source_ref == "config-context"))
            })
            .map(|sel| sel.index);
        let allow_missing_selected_config_entry = entry_selector.as_ref().is_some_and(|sel| {
            sel.protocol == protocol.as_str()
                && sel.kind == EntrySelectorKind::User
                && sel.source_ref == "config-context"
        });
        let selected_user_credential_set_id = entry_selector
            .as_ref()
            .filter(|sel| sel.kind == EntrySelectorKind::User && sel.protocol == protocol.as_str())
            .and_then(|sel| sel.credential_set_id);
        let explicit_user_credential_set_selected = selected_user_credential_set_id.is_some();
        let selected_user_credential_set = match user_id {
            Some(user_id) => {
                if let Some(selected_user_credential_set_id) = selected_user_credential_set_id {
                    Some(
                        self.resolve_user_credential_set_for_launch(
                            user_id,
                            protocol,
                            selected_user_credential_set_id,
                        )
                        .await?,
                    )
                } else {
                    self.resolve_default_user_credential_set_for_launch(user_id, protocol)
                        .await?
                }
            }
            // No credential user means the shared connection-config account only:
            // no personal user-credential-set overlay.
            None => None,
        };
        let selected_user_credential_set_params = selected_user_credential_set
            .as_ref()
            .map(|set| {
                Self::value_to_launch_params_map(set.params.clone(), "user credential set params")
            })
            .transpose()?
            .filter(|map| !map.is_empty());
        let merge_preference = Self::session_credential_merge_preference(session_metadata);
        let credential_set_merge_policy = if selected_user_credential_set.is_some()
            && (merge_preference == CredentialMergePreference::PersonalFirst
                || explicit_user_credential_set_selected)
        {
            UserCredentialSetMergePolicy::OverrideExisting
        } else {
            UserCredentialSetMergePolicy::FillMissing
        };

        Ok(LaunchCredentialSelection {
            selected_entry_index,
            selected_config_entry_index,
            allow_missing_selected_config_entry,
            selected_user_credential_set,
            selected_user_credential_set_params,
            credential_set_merge_policy,
        })
    }

    async fn apply_user_credential_set_to_payload(
        &self,
        protocol: &ConnectionProtocol,
        selected_credential_set_id: Uuid,
        merge_policy: UserCredentialSetMergePolicy,
        payload: &mut Value,
    ) -> Result<(), AppError> {
        let mappings = user_credential_payload_fields(protocol);
        if mappings.is_empty() {
            return Ok(());
        }

        let Value::Object(map) = payload else {
            return Ok(());
        };
        let credentials_value = map
            .entry("credentials".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        let Value::Object(credentials) = credentials_value else {
            return Err(AppError::Validation(
                "Proxy payload credentials must be a JSON object".to_string(),
            ));
        };

        // Secret credential fields must not inherit host-level values when a personal set is
        // available. Non-secret fields (e.g. RDP username) remain unless explicitly overridden by
        // set binding.
        for &(payload_key, _, clear_existing) in mappings {
            if clear_existing && merge_policy == UserCredentialSetMergePolicy::OverrideExisting {
                credentials.remove(payload_key);
            }
        }

        for &(payload_key, field_key, _) in mappings {
            if merge_policy == UserCredentialSetMergePolicy::FillMissing
                && credentials.contains_key(payload_key)
            {
                continue;
            }

            let Some(binding) = self
                .secret_repository
                .get_usage_binding(
                    USER_CONNECTION_CREDENTIAL_SET_CONSUMER_TYPE,
                    selected_credential_set_id,
                    field_key,
                )
                .await?
            else {
                continue;
            };

            credentials.insert(
                payload_key.to_string(),
                Value::String(binding.secret_id.to_string()),
            );
        }

        Ok(())
    }

    async fn materialize_target_config_for_connection(
        &self,
        session_id: Uuid,
        target_id: Uuid,
        actor_id: Option<Uuid>,
        access_control: Option<&dyn SecretVisibilityChecker>,
        request_context: Option<&RequestContext>,
    ) -> Result<piping_inventory_domain::inventory::application::MaterializedTargetConfig, AppError>
    {
        let secret_scope = self
            .secret_repository
            .list_scope_secrets("connection_target", target_id)
            .await
            .inspect_err(|error| {
                log_error_event(
                    "connections.target_secret_scope.lookup.failed",
                    "target_secret_scope_error",
                    error.to_string(),
                    EventFields::default()
                        .with_operation("connections.materialize_target_config")
                        .with_resource("connection_session", session_id.to_string())
                        .with_context("target_id", target_id.to_string())
                        .with_message("Failed to load connection target secret scope"),
                );
            })?;

        self.materializer
            .materialize_target_config(
                piping_inventory_domain::inventory::application::materialization::MaterializeTargetConfigInput {
                    redis: None,
                    target_id,
                    local_context_data: None,
                    secret_variables: &secret_scope.variables,
                    secret_bindings: &secret_scope.bindings,
                    secret_store: Some(self.secret_store.as_ref()),
                    access_control,
                    request_context,
                    audit: Some(self.audit_service.as_ref()),
                    actor_id,
                },
            )
            .await
    }

    fn sanitize_session_metadata(mut metadata: Value) -> Value {
        let Value::Object(map) = &mut metadata else {
            return metadata;
        };

        // Defense-in-depth: never persist sensitive connection credentials in session_metadata.
        // The canonical place for ephemeral secrets is `params` -> proxy payload, not DB metadata.
        // Session metadata launch params are accepted only under the canonical `launchParams` key.
        let launch_params = map.get_mut("launchParams");
        let Some(launch_params) = launch_params else {
            return metadata;
        };
        let Value::Object(launch_map) = launch_params else {
            return metadata;
        };

        for key in ["password", "private_key"] {
            launch_map.remove(key);
        }
        if let Some(Value::Object(credentials)) = launch_map.get_mut("credentials") {
            for key in ["password", "private_key"] {
                credentials.remove(key);
            }
        }
        metadata
    }

    fn validate_session_metadata(metadata: &Value) -> Result<(), AppError> {
        let Value::Object(map) = metadata else {
            return Err(AppError::Validation(
                "session_metadata must be an object".to_string(),
            ));
        };

        let allowed_keys = ["entryId", "template_id", "credentialMergePolicy"];
        for key in map.keys() {
            if !allowed_keys.contains(&key.as_str())
                && key != "launch_params"
                && key != "launchParams"
            {
                return Err(AppError::Validation(format!(
                    "Unsupported session_metadata key '{}'",
                    key
                )));
            }
        }

        if map.contains_key("launch_params") {
            return Err(AppError::Validation(
                "session_metadata.launch_params is not supported; use launchParams".to_string(),
            ));
        }

        if map.contains_key("launchParams") {
            return Err(AppError::Validation(
                "session_metadata.launchParams is not supported".to_string(),
            ));
        }

        if let Some(value) = map.get("entryId")
            && !matches!(value, Value::String(raw) if !raw.trim().is_empty())
        {
            return Err(AppError::Validation(
                "session_metadata.entryId must be a non-empty string".to_string(),
            ));
        }

        if let Some(value) = map.get("template_id")
            && !matches!(value, Value::String(raw) if !raw.trim().is_empty())
        {
            return Err(AppError::Validation(
                "session_metadata.template_id must be a non-empty string".to_string(),
            ));
        }
        if let Some(value) = map.get("credentialMergePolicy") {
            let Value::String(raw) = value else {
                return Err(AppError::Validation(
                    "session_metadata.credentialMergePolicy must be a string".to_string(),
                ));
            };
            let normalized = raw.trim().to_ascii_lowercase();
            if normalized != "context_first" && normalized != "personal_first" {
                return Err(AppError::Validation(
                    "session_metadata.credentialMergePolicy must be one of: context_first, personal_first"
                        .to_string(),
                ));
            }
        }
        Ok(())
    }

    fn session_credential_merge_preference(metadata: Option<&Value>) -> CredentialMergePreference {
        let Some(Value::Object(map)) = metadata else {
            return CredentialMergePreference::ContextFirst;
        };
        let Some(Value::String(raw)) = map.get("credentialMergePolicy") else {
            return CredentialMergePreference::ContextFirst;
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "personal_first" => CredentialMergePreference::PersonalFirst,
            _ => CredentialMergePreference::ContextFirst,
        }
    }

    fn value_to_launch_params_map(
        value: Value,
        source: &str,
    ) -> Result<ConnectionLaunchParams, AppError> {
        match value {
            Value::Object(map) => Ok(map),
            Value::Null => Ok(ConnectionLaunchParams::new()),
            _ => Err(AppError::Validation(format!(
                "{} must be a JSON object",
                source
            ))),
        }
    }

    fn merge_launch_params_map(
        base: &mut ConnectionLaunchParams,
        overlay: ConnectionLaunchParams,
        merge_policy: UserCredentialSetMergePolicy,
    ) {
        merge_launch_params_map_values(base, overlay, merge_policy);
    }

    fn filter_client_credentials(
        protocol: &ConnectionProtocol,
        credentials: Map<String, Value>,
    ) -> Map<String, Value> {
        filter_client_credentials(protocol, credentials)
    }

    /// A worker launch requires exactly one assigned SSH, WinRM or PSRP transport.
    async fn resolve_launch_transport(
        &self,
        target_id: Uuid,
    ) -> Result<ConnectionProtocol, AppError> {
        let inputs = self.load_shared_launch_inputs(target_id).await?;
        let (protocol, _) = connconf_resolve::resolve_launch_transport(inputs.as_ref())?;
        Ok(protocol)
    }

    /// Merge connconf defaults, the selected user credential set and any
    /// entry-driven overrides into the effective launch params. The base is
    /// always present because [`merge_required_connconf_params`] errors on a
    /// missing connconf default, so the old `(None, _)` arms were unreachable.
    fn resolve_effective_launch_params(
        protocol: &ConnectionProtocol,
        host_default_params: Option<ConnectionLaunchParams>,
        user_set_params: Option<ConnectionLaunchParams>,
        merge_policy: UserCredentialSetMergePolicy,
        entry_overrides: Option<ConnectionLaunchParams>,
    ) -> Result<ConnectionLaunchParams, AppError> {
        let mut defaults = merge_required_connconf_params(
            protocol,
            host_default_params,
            user_set_params,
            merge_policy,
        )?;
        if let Some(overrides) = entry_overrides {
            Self::merge_launch_params_map(
                &mut defaults,
                overrides,
                UserCredentialSetMergePolicy::OverrideExisting,
            );
        }
        Ok(defaults)
    }

    /// Canonicalize the payload host against the target's endpoints and write it
    /// back into the payload. Falls back to the primary endpoint when the payload
    /// carries no host.
    async fn ensure_launch_payload_host(
        &self,
        payload: &mut Value,
        target_id: Uuid,
        protocol: &ConnectionProtocol,
        resolution_context: &Value,
    ) -> Result<String, AppError> {
        let payload_host = payload
            .as_object()
            .and_then(|map| map.get("host"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let fallback_host = if payload_host.is_none() {
            resolve_primary_endpoint(resolution_context)
        } else {
            None
        };
        let candidate_host = payload_host.or(fallback_host.as_deref());
        let endpoint_host = self
            .ensure_endpoint_bound_to_target(target_id, protocol, candidate_host)
            .await?;
        if let Value::Object(map) = payload {
            map.insert("host".to_string(), Value::String(endpoint_host.clone()));
        }
        Ok(endpoint_host)
    }

    /// Resolve the target's policy attributes for stored-credential export.
    ///
    /// Same inventory facets the connect route authorizes with
    /// (`role_id`/`site_id`/`region_id`/`tenant_id`/`platform_id`/`cluster_id`)
    /// plus the server-parsed protocol. They come from the connection-config
    /// scope ancestry, never from launch input. A target whose inventory row is
    /// missing contributes no facets, so a facet-constrained policy fails
    /// closed.
    async fn stored_credential_target_attributes(
        &self,
        target_id: Uuid,
        protocol: &ConnectionProtocol,
    ) -> Result<HashMap<String, Value>, AppError> {
        use piping_inventory_domain::access_control::domain::vocabulary::{
            ATTR_CLUSTER_ID, ATTR_PLATFORM_ID, ATTR_PROTOCOL, ATTR_REGION_ID, ATTR_ROLE_ID,
            ATTR_SITE_ID, ATTR_TENANT_ID,
        };
        let mut attributes = HashMap::new();
        if let Some(scopes) = self
            .connconf_assignments
            .get_device_scopes(target_id)
            .await?
        {
            for (key, value) in [
                (ATTR_ROLE_ID, scopes.role_id),
                (ATTR_SITE_ID, scopes.site_id),
                (ATTR_REGION_ID, scopes.region_id),
                (ATTR_TENANT_ID, scopes.tenant_id),
                (ATTR_PLATFORM_ID, scopes.platform_id),
                (ATTR_CLUSTER_ID, scopes.cluster_id),
            ] {
                if let Some(id) = value {
                    attributes.insert(key.to_string(), Value::String(id.to_string()));
                }
            }
        }
        attributes.insert(
            ATTR_PROTOCOL.to_string(),
            Value::String(protocol.as_str().to_string()),
        );
        Ok(attributes)
    }

    /// Mint direct-use authority for stored credentials: `Secret` on
    /// `connection_target:{target_id}` for this actor, evaluated with the
    /// target's resolved attributes.
    ///
    /// A missing checker or a missing request context is a denial, never a
    /// bypass: an internal caller that cannot present live request authority
    /// must use [`Self::authorize_delegated_stored_credentials`] with the
    /// canonical action set it actually proved.
    pub async fn authorize_stored_credentials(
        &self,
        target_id: Uuid,
        protocol: &ConnectionProtocol,
        actor_id: Uuid,
        access_control: Option<&dyn SecretVisibilityChecker>,
        request_context: Option<&RequestContext>,
    ) -> Result<StoredCredentialAuthority, AppError> {
        let (Some(access_control), Some(request_context)) = (access_control, request_context)
        else {
            return Err(stored_credential_forbidden());
        };
        let attributes = self
            .stored_credential_target_attributes(target_id, protocol)
            .await?;
        let decision = access_control
            .check_connection_target_actions(
                actor_id,
                Some(request_context),
                target_id,
                attributes,
                &[Action::Secret],
            )
            .await?;
        if decision != PolicyDecision::Allow {
            return Err(stored_credential_forbidden());
        }
        Ok(StoredCredentialAuthority {
            target_id,
            actor_id: Some(actor_id),
        })
    }

    /// Mint delegated authority for a non-session caller (scheduled automation
    /// or device management). The delegation names the canonical live action
    /// set; this method evaluates it on the concrete target before returning a
    /// proof. The caller never supplies the decision and the mode name alone
    /// never confers credential authority.
    pub async fn authorize_delegated_stored_credentials(
        &self,
        target_id: Uuid,
        protocol: &ConnectionProtocol,
        actor_id: Uuid,
        access_control: Option<&dyn SecretVisibilityChecker>,
        request_context: Option<&RequestContext>,
        delegation: StoredCredentialDelegation,
    ) -> Result<StoredCredentialAuthority, AppError> {
        let Some(access_control) = access_control else {
            return Err(stored_credential_forbidden());
        };
        let attributes = self
            .stored_credential_target_attributes(target_id, protocol)
            .await?;
        // (1) The operation itself must still be authorized at the route grain.
        let operation = access_control
            .check_connection_target_actions(
                actor_id,
                request_context,
                target_id,
                attributes.clone(),
                delegation.operation_actions(),
            )
            .await?;
        if operation != PolicyDecision::Allow {
            return Err(stored_credential_forbidden());
        }
        // (2) Explicit credential authority: every listed action for scheduled
        // automation, ANY of them for device management. DeviceUsers on its own
        // is an operation grant, not permission to export saved credentials.
        let mut credential_allowed = false;
        for action in delegation.credential_actions() {
            let decision = access_control
                .check_connection_target_actions(
                    actor_id,
                    request_context,
                    target_id,
                    attributes.clone(),
                    std::slice::from_ref(action),
                )
                .await?;
            if decision == PolicyDecision::Allow {
                credential_allowed = true;
                break;
            }
        }
        if !credential_allowed {
            return Err(stored_credential_forbidden());
        }
        Ok(StoredCredentialAuthority {
            target_id,
            actor_id: Some(actor_id),
        })
    }

    /// Resolve SSH launch material for a non-interactive caller.
    ///
    /// SECURITY: stored credentials materialize only through a proof minted by
    /// [`Self::authorize_stored_credentials`] (direct request) or
    /// [`Self::authorize_delegated_stored_credentials`] (the canonical action
    /// set named by `delegation`). `delegation` is `Some` for server-internal
    /// callers that hold the live target gate themselves; an interactive
    /// request passes `None` and needs `Secret` on the concrete target.
    pub async fn resolve_ssh_execution_launch(
        &self,
        input: ResolveSshExecutionLaunchInput,
        access_control: Option<&dyn SecretVisibilityChecker>,
        request_context: Option<&RequestContext>,
        delegation: Option<StoredCredentialDelegation>,
    ) -> Result<ResolvedSshExecutionLaunch, AppError> {
        let ResolveSshExecutionLaunchInput {
            execution_id,
            target_id,
            credential_user_id,
            authority_actor_id,
            session_metadata,
            protocol_params,
            requested_proxy_node_id,
        } = input;
        self.resolve_execution_launch(
            ExecutionLaunchRequest {
                execution_id,
                target_id,
                credential_user_id,
                session_metadata,
                protocol_params,
                requested_proxy_node_id,
            },
            SecretExportAuthority::User {
                actor_id: authority_actor_id,
                delegation,
            },
            access_control,
            request_context,
        )
        .await
    }

    /// Resolve the target's shared SSH defaults, without a user or overrides.
    pub(crate) async fn resolve_service_principal_ssh_execution_launch(
        &self,
        execution_id: Uuid,
        target_id: Uuid,
        authority: ServicePrincipalLaunchAuthority<'_>,
    ) -> Result<ResolvedSshExecutionLaunch, AppError> {
        self.resolve_execution_launch(
            ExecutionLaunchRequest {
                execution_id,
                target_id,
                credential_user_id: None,
                session_metadata: None,
                protocol_params: None,
                requested_proxy_node_id: None,
            },
            SecretExportAuthority::ServicePrincipal(authority),
            None,
            None,
        )
        .await
    }

    /// The one managed SSH launch resolver. The principal only selects the
    /// credential-export authority: a user mints a target-scoped proof here, a
    /// service principal supplies its gate's read. Target resolution, config
    /// hydration, jump expansion, secret fencing, endpoint binding, host-key
    /// pinning and routing are shared by every caller.
    async fn resolve_execution_launch(
        &self,
        request: ExecutionLaunchRequest,
        authority: SecretExportAuthority<'_>,
        access_control: Option<&dyn SecretVisibilityChecker>,
        request_context: Option<&RequestContext>,
    ) -> Result<ResolvedSshExecutionLaunch, AppError> {
        let ExecutionLaunchRequest {
            execution_id,
            target_id,
            credential_user_id,
            session_metadata,
            protocol_params,
            requested_proxy_node_id,
        } = request;
        // The caller's own overrides decide which credential leaves are
        // caller-supplied; every other credential leaf is stored server-side.
        let caller_overrides = protocol_params.clone();
        let protocol = self.resolve_launch_transport(target_id).await?;

        if let Some(metadata) = session_metadata.as_ref() {
            Self::validate_session_metadata(metadata)?;
        }
        let credential_selection = self
            .resolve_launch_credential_selection(
                credential_user_id,
                &protocol,
                session_metadata.as_ref(),
            )
            .await?;
        // Host-config hydration resolves secret values through the request's
        // visibility checker. A service principal lends no user identity to it:
        // visibility is denied so hydration performs no secret-store read before
        // the launch gate, and the non-secret `config` this launch consumes is
        // unchanged (visibility only selects `secret_values`).
        let (hydration_access_control, hydration_request_context) = match &authority {
            SecretExportAuthority::User { .. } => (access_control, request_context),
            SecretExportAuthority::ServicePrincipal(_) => (None, None),
        };
        let materialized = self
            .materialize_target_config_for_connection(
                execution_id,
                target_id,
                credential_user_id,
                hydration_access_control,
                hydration_request_context,
            )
            .await?;

        let entry_overrides = if credential_selection.selected_entry_index.is_some() {
            Self::validate_entry_driven_overrides(&protocol, protocol_params)?
        } else {
            protocol_params
        };

        let connconf_selection = connconf_resolve::LaunchAccountSelection {
            selected_entry_index: credential_selection.selected_config_entry_index,
            allow_missing_selected_entry: credential_selection.allow_missing_selected_config_entry,
        };
        let capture_route = matches!(&authority, SecretExportAuthority::ServicePrincipal(_));
        let mut launch_route = LaunchRouteEvidence {
            selection: connconf_selection,
            ..LaunchRouteEvidence::default()
        };
        let connconf_resolution = self
            .resolve_connconf_launch_params(
                target_id,
                &protocol,
                connconf_selection,
                capture_route.then_some(&mut launch_route),
            )
            .await?;
        let (host_default_params, mut connconf_secret_attributions) = match connconf_resolution {
            Some(resolution) => (Some(resolution.fields), resolution.secret_attributions),
            None => (None, HashMap::new()),
        };

        let effective_protocol_params = Some(Self::resolve_effective_launch_params(
            &protocol,
            host_default_params,
            credential_selection
                .selected_user_credential_set_params
                .clone(),
            credential_selection.credential_set_merge_policy,
            entry_overrides,
        )?);

        let resolution_context = self
            .build_launch_resolution_context(target_id, &materialized.config)
            .await?;
        let effective_protocol_params = Self::resolve_config_placeholders_in_launch_params(
            effective_protocol_params,
            &resolution_context,
        )?;
        let effective_protocol_params = Self::fill_host_from_primary_endpoint(
            None,
            effective_protocol_params,
            &resolution_context,
        );
        let mut payload =
            Self::build_proxy_payload(protocol.clone(), None, effective_protocol_params)?;

        if let Some(selected_user_credential_set_id) = credential_selection
            .selected_user_credential_set
            .as_ref()
            .map(|set| set.id)
        {
            self.apply_user_credential_set_to_payload(
                &protocol,
                selected_user_credential_set_id,
                credential_selection.credential_set_merge_policy,
                &mut payload,
            )
            .await?;
        }

        self.resolve_jump_references(
            &mut payload,
            credential_user_id,
            &mut connconf_secret_attributions,
            capture_route.then_some(&mut launch_route),
        )
        .await?;
        let connconf_secret_attributions_ref = if connconf_secret_attributions.is_empty() {
            None
        } else {
            Some(&connconf_secret_attributions)
        };
        let owner_credential_set_id = credential_selection
            .selected_user_credential_set
            .as_ref()
            .map(|set| set.id);
        // A service principal never carries a user, an actor identity or a
        // delegation: the launch has exactly one authority.
        let (authority_actor_id, delegation, service_principal) = match authority {
            SecretExportAuthority::User {
                actor_id,
                delegation,
            } => (actor_id, delegation, None),
            SecretExportAuthority::ServicePrincipal(service_principal) => {
                (None, None, Some(service_principal))
            }
        };
        let resolution = proxy_payload::ProxySecretResolution {
            target_id,
            user_id: credential_user_id,
            authority_actor_id,
            protocol: &protocol,
            host_config: Some(&materialized.config),
            connconf_secret_attributions: connconf_secret_attributions_ref,
            caller_overrides: caller_overrides.as_ref(),
            owner_credential_set_id,
            access_control,
            request_context,
            delegation,
        };
        payload = match service_principal {
            Some(service_principal) => {
                self.resolve_service_principal_proxy_payload_secrets(
                    payload,
                    resolution,
                    service_principal,
                    &launch_route,
                )
                .await?
            }
            None => {
                self.resolve_proxy_payload_secrets(payload, resolution)
                    .await?
            }
        };
        connconf_resolve::validate_resolved_jump_credentials(&payload)?;
        Self::ensure_required_proxy_payload_credentials(&protocol, &payload)?;

        let endpoint_host = self
            .ensure_launch_payload_host(&mut payload, target_id, &protocol, &resolution_context)
            .await?;

        // Pins for the endpoint and every jump hop, resolved after secrets so a
        // bastion key is seeded too and after the host is canonicalized.
        payload =
            proxy_payload::resolve_and_inject_host_key_pins(payload, self.repository.as_ref())
                .await?;

        let proxy_assignment_scopes = self.proxy_assignment_scopes(target_id).await?;
        let routing_decision = self
            .routing_decisions
            .resolve_for_session_create(
                requested_proxy_node_id,
                Some(endpoint_host.as_str()),
                &protocol,
                &proxy_assignment_scopes,
            )
            .await?;

        Ok(ResolvedSshExecutionLaunch {
            target_id,
            credential_user_id,
            endpoint_host,
            routing_decision,
            proxy_payload: payload,
        })
    }

    pub async fn resolve_session_client_credentials(
        &self,
        session_id: Uuid,
        actor_id: Uuid,
        access_control: Option<&dyn SecretVisibilityChecker>,
        request_context: Option<&RequestContext>,
    ) -> Result<Map<String, Value>, AppError> {
        let session = self.require_session(session_id).await?;
        if session.protocol != ConnectionProtocol::Vnc
            && session.protocol != ConnectionProtocol::Rdp
        {
            return Err(AppError::Validation(
                "Client credentials are only supported for VNC/RDP sessions".to_string(),
            ));
        }

        self.read_client_credentials(&session, actor_id, access_control, request_context)
            .await
    }

    pub async fn create_session(
        &self,
        input: CreateSessionInput,
        access_control: Option<&dyn SecretVisibilityChecker>,
        request_context: Option<&RequestContext>,
    ) -> Result<ConnectionSession, AppError> {
        let CreateSessionInput {
            target_id,
            user_id,
            protocol,
            client_ip,
            audit_auth_method,
            audit_api_token_id,
            mut session_metadata,
            template_id,
            protocol_params,
            requested_proxy_node_id,
            require_embedded_proxy,
        } = input;
        let span = operation_span(
            "create_session",
            &[
                ("target_id", target_id.to_string()),
                ("user_id", user_id.to_string()),
            ],
        );
        return instrument_span(span, async {
            if let Some(Value::Object(map)) = session_metadata.as_mut() {
                map.remove(crate::contexts::connections::domain::connection_session::RUNTIME_GENERATION_METADATA_KEY);
            }
            let proxy_span = proxy_call_span(
                "create_session",
                &[
                    ("target_id", target_id.to_string()),
                    ("user_id", user_id.to_string()),
                ],
            );
            let session_id = Uuid::now_v7();
            if let Some(metadata) = session_metadata.as_ref() {
                Self::validate_session_metadata(metadata)?;
            }
            let (mut payload, replay) = self.prepare_session_launch(
                session_credentials::LaunchSubject { session_id, target_id, user_id, protocol: &protocol },
                session_credentials::LaunchPreparation::Create {
                    metadata: session_metadata.as_ref(), template_id, overrides: protocol_params,
                }, access_control, request_context,
            ).await?;
            let endpoint_host = replay.endpoint_host.clone();
            let client_credentials = if matches!(protocol, ConnectionProtocol::Vnc | ConnectionProtocol::Rdp) {
                Some(self.session_credentials.prepare(&replay)?)
            } else { None };
            // SSH interactive sessions seed the pins the proxy must trust. The
            // payload is sent to the proxy unchanged, so its stored
            // `ProxyConnection` carries the same list.
            if protocol == ConnectionProtocol::Ssh {
                payload = proxy_payload::resolve_and_inject_host_key_pins(
                    payload,
                    self.repository.as_ref(),
                )
                .await?;
            }
            let proxy_assignment_scopes = self.proxy_assignment_scopes(target_id).await?;
            let routing_decision = self
                .routing_decisions
                .resolve_for_session_create(
                    requested_proxy_node_id,
                    Some(endpoint_host.as_str()),
                    &protocol,
                    &proxy_assignment_scopes,
                )
                .await?;
            if require_embedded_proxy && routing_decision.proxy_node_id.is_some() {
                return Err(AppError::Validation(
                    "Connection session requires embedded proxy routing".to_string(),
                ));
            }
            let proxy_route = self.proxy_route_for_decision(&routing_decision).await?;
            let payload_summary = summarize_payload_for_log(&payload);
            if let Value::Object(map) = &mut payload {
                map.insert(
                    "connection_id".to_string(),
                    Value::String(session_id.to_string()),
                );
            }
            tracing::debug!(
                operation = "connections.create_session.prepare_payload",
                session_id = %session_id,
                target_id = %target_id,
                user_id = %user_id,
                protocol = %protocol.as_str(),
                routing_source = %routing_decision.routing_source.as_str(),
                proxy_node_id = %routing_decision
                    .proxy_node_id
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "embedded".to_string()),
                payload_summary = %payload_summary,
                "Connection session payload prepared"
            );
            let proxy_session = instrument_span(
                proxy_span,
                self.proxy_client.create_connection(
                    payload,
                    proxy_route.proxy_base_url.as_deref(),
                    proxy_route.credential.as_ref(),
                ),
            )
            .await?;
            tracing::debug!(
                operation = "connections.create_session.proxy_allocated",
                session_id = %session_id,
                proxy_id = %proxy_session.id,
                routing_source = %routing_decision.routing_source.as_str(),
                proxy_node_slug = %routing_decision
                    .proxy_node_slug
                    .as_deref()
                    .unwrap_or("embedded"),
                "Proxy session allocated"
            );
            let now = Utc::now();
            let generation = proxy_session.generation.ok_or_else(|| AppError::External("Proxy did not return a runtime generation".to_string()))?;
            let mut metadata = Self::sanitize_session_metadata(session_metadata.unwrap_or_else(|| json!({})));
            crate::contexts::connections::domain::connection_session::pin_runtime_generation(&mut metadata, generation)?;
            let routing_source = routing_decision.routing_source.clone();
            let routing_proxy_node_id = routing_decision.proxy_node_id;
            let routing_proxy_node_name = routing_decision.proxy_node_name.as_deref().and_then(|value| bounded_audit_text(Some(value))).map(str::to_owned);
            let routing_proxy_node_slug = routing_decision.proxy_node_slug.as_deref().and_then(|value| bounded_audit_text(Some(value))).map(str::to_owned);
            let session = ConnectionSession {
                id: session_id,
                target_id,
                user_id,
                protocol,
                status: ConnectionStatus::Pending,
                proxy_id: Some(proxy_session.id),
                proxy_node_id: routing_proxy_node_id,
                routing_source,
                client_ip,
                last_activity: now,
                session_metadata: metadata,
                started_at: now,
                ended_at: None,
            };

            self.repository
                .create_session(&session)
                .await
                .inspect_err(|error| {
                log_error_event(
                    "connections.connection_session.persist.failed",
                    "connection_session_persistence_error",
                    error.to_string(),
                    EventFields::default()
                        .with_operation("connections.create_session.persist")
                        .with_resource("connection_session", session.id.to_string())
                        .with_context("target_id", target_id.to_string())
                        .with_message("Failed to persist connection session"),
                );
                })?;
            let event = AuditEvent {
                id: Uuid::now_v7(),
                event_type: "connection.session.created".to_string(),
                actor_id: Some(user_id),
            actor_kind: "user".to_string(),
                target_type: Some("connection_session".to_string()),
                target_id: Some(session.id),
                metadata: json!({
                    "target_id": target_id.to_string(),
                    "protocol": session.protocol.as_str(),
                    "proxy_id": session.proxy_id.map(|proxy_id| proxy_id.to_string()),
                    "proxy_node_id": session.proxy_node_id.map(|proxy_node_id| proxy_node_id.to_string()),
                    "proxy_node_name": routing_proxy_node_name,
                    "proxy_node_slug": routing_proxy_node_slug,
                    "routing_source": session.routing_source.as_str(),
                    "client_ip": session.client_ip.clone(),
                    "auth_method": audit_auth_method,
                    "api_token_id": audit_api_token_id.map(|value| value.to_string()),
                }),
                created_at: Utc::now(),
            }.with_context(session_audit_context(&session, AuditOutcome::Succeeded, AuditEmitterKind::Api, request_context.map(|context| context.correlation_id.as_str())))?;
            self.audit_service
                .record_event(event)
                .await
                .inspect_err(|error| {
                log_error_event(
                    "connections.connection_session.audit_record.failed",
                    "connection_session_audit_error",
                    error.to_string(),
                    EventFields::default()
                        .with_operation("connections.create_session.record_audit")
                        .with_resource("connection_session", session.id.to_string())
                        .with_context("target_id", target_id.to_string())
                        .with_message("Failed to record connection session audit"),
                );
                })?;
            log_connection_event(log_connection_event::Input {
                event: "connection.session.created",
                session_id: Some(session.id.to_string()),
                host_id: Some(session.target_id.to_string()),
                user_id: Some(session.user_id.to_string()),
                protocol: Some(format!("{:?}", session.protocol)),
                status: Some(format!("{:?}", session.status)),
                correlation_id: None,
            });
            log_event(
                LogLevel::Info,
                "connection.session.created",
                EventFields::default()
                    .with_operation("create_connection_session")
                    .with_resource("connection", session.id.to_string())
                    .with_status(format!("{:?}", session.status)),
            );
            metrics::record_connection_session_event(session.protocol.as_str(), "started");
            if let Some(snapshot) = client_credentials {
                self.session_credentials.publish(session.id, snapshot)?;
            }
            Ok(session)
        })
        .await;
    }

    pub async fn get_template(
        &self,
        template_id: Uuid,
    ) -> Result<Option<ConnectionTemplate>, AppError> {
        self.repository.get_template(template_id).await
    }

    pub async fn list_templates(
        &self,
        filter: ConnectionTemplateFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<ConnectionTemplate>, AppError> {
        self.repository.list_templates(filter, limit, offset).await
    }

    pub async fn count_templates(&self, filter: ConnectionTemplateFilter) -> Result<u64, AppError> {
        self.repository.count_templates(filter).await
    }

    /// Resolve the read-only launch options for a device + protocol: the ordered
    /// shared launch-accounts (Option A, non-merging — see
    /// `connection_config::resolve_launch_accounts`) plus the caller's personal
    /// credential sets for that protocol when connection-config makes the
    /// protocol available on this target.
    ///
    /// Performs the SAME DB round-trips as the connect-path
    /// [`Self::resolve_connconf_launch_params`] (device scope ancestry,
    /// scope-matched assignments, all records) but runs the NON-merging account
    /// resolver, so a host+protocol can surface several distinct launchable
    /// accounts. This is additive: it does NOT change the connect path.
    ///
    /// The returned [`ConnectionLaunchOptions::shared_accounts`] ordering is the
    /// `config:connconf:<proto>:<index>` entry-id contract; the personal sets are
    /// appended after, addressed by `user:connconf:<proto>:<index>:<uuid>`, only
    /// when at least one shared account/fallback exists.
    /// Secret leaves in the returned params are bare-UUID references — the caller
    /// MUST redact them to presence-only before returning over the wire.
    pub async fn resolve_launch_options(
        &self,
        target_id: Uuid,
        user_id: Uuid,
        protocol: &ConnectionProtocol,
    ) -> Result<ConnectionLaunchOptions, AppError> {
        let shared_accounts = self
            .resolve_shared_launch_accounts(target_id, protocol)
            .await?;
        self.launch_options_from_shared_accounts(shared_accounts, target_id, user_id, protocol)
            .await
    }

    /// [`Self::resolve_launch_options`] over preloaded, protocol-independent
    /// inputs (see [`Self::load_shared_launch_inputs`]). A caller resolving all
    /// launch protocols for one target uses this so the three connconf
    /// round-trips happen once per request instead of once per protocol.
    pub async fn resolve_launch_options_with_inputs(
        &self,
        inputs: Option<&SharedLaunchInputs>,
        target_id: Uuid,
        user_id: Uuid,
        protocol: &ConnectionProtocol,
    ) -> Result<ConnectionLaunchOptions, AppError> {
        let shared_accounts = connconf_resolve::shared_launch_accounts(inputs, protocol)?;
        self.launch_options_from_shared_accounts(shared_accounts, target_id, user_id, protocol)
            .await
    }

    /// Shared tail of the two `resolve_launch_options*` entry points: app-URI
    /// placeholder substitution plus the caller's personal credential sets.
    async fn launch_options_from_shared_accounts(
        &self,
        mut shared_accounts: Vec<LaunchAccount>,
        target_id: Uuid,
        user_id: Uuid,
        protocol: &ConnectionProtocol,
    ) -> Result<ConnectionLaunchOptions, AppError> {
        // For app protocol, substitute {{primary_ip4}}/{{primary_ip6}} placeholders
        // in params.url so the response carries a fully-resolved launch URI.
        if matches!(protocol, ConnectionProtocol::App) && !shared_accounts.is_empty() {
            let materialized = self
                .materializer
                .materialize_target_config(
                    piping_inventory_domain::inventory::application::materialization::MaterializeTargetConfigInput {
                        redis: None,
                        target_id,
                        local_context_data: None,
                        secret_variables: &[],
                        secret_bindings: &[],
                        secret_store: None,
                        access_control: None,
                        request_context: None,
                        audit: None,
                        actor_id: None,
                    },
                )
                .await?;
            let resolution_context = self
                .build_launch_resolution_context(target_id, &materialized.config)
                .await?;
            for account in &mut shared_accounts {
                substitute_config_placeholders(&mut account.params, &resolution_context)?;
            }
        }

        let personal_credential_sets = if shared_accounts.is_empty() {
            Vec::new()
        } else {
            // Unpaged: the launch picker must offer every personal set.
            self.repository
                .list_user_credential_sets(
                    UserCredentialSetFilter {
                        user_id: vec![user_id],
                        protocol: vec![protocol.clone()],
                        is_default: Vec::new(),
                        sort: None,
                    },
                    None,
                    None,
                )
                .await?
                .0
        };
        Ok(ConnectionLaunchOptions {
            shared_accounts,
            personal_credential_sets,
        })
    }

    /// Run the non-merging account resolver for a device + protocol, doing the
    /// DB round-trips the pure resolver needs. Returns an empty vec when no
    /// `connconf` config applies (no matching records), mirroring
    /// [`Self::resolve_connconf_launch_params`]'s `Ok(None)`.
    ///
    /// Delegates the ordering contract to
    /// [`Self::shared_launch_accounts_from_inputs`], which owns it.
    async fn resolve_shared_launch_accounts(
        &self,
        target_id: Uuid,
        protocol: &ConnectionProtocol,
    ) -> Result<Vec<LaunchAccount>, AppError> {
        let inputs = self.load_shared_launch_inputs(target_id).await?;
        connconf_resolve::shared_launch_accounts(inputs.as_ref(), protocol)
    }

    /// Load the three protocol-independent DB inputs the shared launch-account
    /// resolver needs for `target_id`. `Ok(None)` means the target has no scope
    /// ancestry, i.e. NO shared account for ANY protocol.
    ///
    /// A caller resolving several protocols for one target must call this once
    /// and pass the result to [`Self::resolve_launch_options_with_inputs`];
    /// the single-protocol paths go through the wrappers and keep their three
    /// round-trips.
    pub async fn load_shared_launch_inputs(
        &self,
        target_id: Uuid,
    ) -> Result<Option<SharedLaunchInputs>, AppError> {
        let Some(device_scope_ids) = self
            .connconf_assignments
            .get_device_scopes(target_id)
            .await?
        else {
            return Ok(None);
        };
        let device_scopes = connconf_resolve::build_device_scopes(&device_scope_ids);

        let assignments = self
            .connconf_assignments
            .list_for_scopes(&device_scopes)
            .await?;
        // Deliberately the FULL record set, not `list_by_protocol`: the resolver
        // follows each candidate's `base_record_id` template chain, and a base
        // record need not share the requested protocol.
        let records = self.connconf_records.list_all().await?;

        Ok(Some(SharedLaunchInputs {
            device_scopes,
            assignments,
            records,
        }))
    }

    pub async fn create_proxy_node(
        &self,
        input: CreateProxyNodeInput,
    ) -> Result<ProxyNode, AppError> {
        self.create_proxy_node_with_bootstrap(input)
            .await
            .map(|created| created.node)
    }

    pub async fn create_proxy_node_with_bootstrap(
        &self,
        input: CreateProxyNodeInput,
    ) -> Result<CreatedProxyNode, AppError> {
        let now = Utc::now();
        let mut proxy_node = ProxyNode {
            id: Uuid::now_v7(),
            name: input.name.trim().to_string(),
            slug: input.slug.trim().to_string(),
            base_url: input.base_url.trim().to_string(),
            enabled: input.enabled,
            secret_version: 0,
            secret_rotated_at: None,
            created_at: now,
            updated_at: now,
        };
        proxy_node
            .validate()
            .map_err(|error| AppError::Validation(error.to_string()))?;

        if self
            .repository
            .get_proxy_node_by_slug(&proxy_node.slug)
            .await?
            .is_some()
        {
            return Err(AppError::Conflict(format!(
                "Proxy node slug '{}' already exists",
                proxy_node.slug
            )));
        }

        self.repository.create_proxy_node(&proxy_node).await?;
        let bootstrap = self.issue_proxy_node_secret(&mut proxy_node).await?;
        Ok(CreatedProxyNode {
            node: proxy_node,
            bootstrap,
        })
    }

    pub async fn rotate_proxy_node_secret(
        &self,
        proxy_node_id: Uuid,
    ) -> Result<CreatedProxyNode, AppError> {
        let mut proxy_node = self
            .repository
            .get_proxy_node(proxy_node_id)
            .await?
            .ok_or_else(|| AppError::NotFound("Proxy node not found".to_string()))?;
        let bootstrap = self.issue_proxy_node_secret(&mut proxy_node).await?;
        Ok(CreatedProxyNode {
            node: proxy_node,
            bootstrap,
        })
    }

    pub async fn proxy_node_credential(
        &self,
        proxy_node_id: Uuid,
    ) -> Result<ProxyCredential, AppError> {
        let Some(binding) = self
            .secret_repository
            .get_usage_binding(
                PROXY_NODE_CREDENTIAL_CONSUMER_TYPE,
                proxy_node_id,
                PROXY_NODE_SECRET_FIELD_KEY,
            )
            .await?
        else {
            return Err(AppError::InvalidConfig(format!(
                "Proxy node {} has no issued secret",
                proxy_node_id
            )));
        };
        let secret = self.secret_store.get_secret(binding.secret_id).await?;
        ProxyCredential::new(proxy_node_id.to_string(), secret)
    }

    async fn issue_proxy_node_secret(
        &self,
        proxy_node: &mut ProxyNode,
    ) -> Result<ProxyNodeBootstrap, AppError> {
        let secret = generate_proxy_node_token(proxy_node.id)?;
        let existing = self
            .secret_repository
            .get_usage_binding(
                PROXY_NODE_CREDENTIAL_CONSUMER_TYPE,
                proxy_node.id,
                PROXY_NODE_SECRET_FIELD_KEY,
            )
            .await?;
        let intent = if existing.is_some() {
            SecretFieldIntent::Rotate
        } else {
            SecretFieldIntent::Set
        };
        let secret_fields = SecretFieldIntentService::new(self.secret_repository.clone());
        let _ = secret_fields
            .apply_intent(ApplySecretFieldIntentInput {
                consumer_type: PROXY_NODE_CREDENTIAL_CONSUMER_TYPE.to_string(),
                consumer_id: proxy_node.id,
                owner_scope_type: PROXY_NODE_SECRET_OWNER_SCOPE_TYPE.to_string(),
                owner_scope_id: proxy_node.id,
                field_key: PROXY_NODE_SECRET_FIELD_KEY.to_string(),
                intent,
                value: Some(secret.clone()),
                secret_id: None,
            })
            .await?;

        let rotated_at = Utc::now();
        self.repository
            .mark_proxy_node_secret_rotated(proxy_node.id, rotated_at)
            .await?;
        proxy_node.secret_version += 1;
        proxy_node.secret_rotated_at = Some(rotated_at);
        proxy_node.updated_at = rotated_at;
        Ok(build_proxy_node_bootstrap(proxy_node, secret))
    }
}

const PROXY_NODE_SECRET_FIELD_KEY: &str = "node_secret";
const PROXY_NODE_SECRET_OWNER_SCOPE_TYPE: &str = "proxy_node";
const DEFAULT_PROXY_NODE_IMAGE: &str = "mlimarenko/piping:backend-latest";

fn generate_proxy_node_token(proxy_node_id: Uuid) -> Result<String, AppError> {
    Ok(format!(
        "pn_{}.{}",
        proxy_node_id,
        generate_proxy_secret_material()?
    ))
}

fn build_proxy_node_bootstrap(proxy_node: &ProxyNode, secret: String) -> ProxyNodeBootstrap {
    let image = std::env::var("PIPING_PROXY_NODE_IMAGE")
        .unwrap_or_else(|_| DEFAULT_PROXY_NODE_IMAGE.into());
    let mut env = BTreeMap::new();
    env.insert("PIPING_RUN_MODE".to_string(), "proxy".to_string());
    env.insert(
        "PIPING_SERVER__BIND".to_string(),
        "0.0.0.0:8080".to_string(),
    );
    env.insert(PROXY_NODE_ID_ENV_KEY.to_string(), proxy_node.id.to_string());
    env.insert(PROXY_NODE_SECRET_ENV_KEY.to_string(), secret.clone());

    let docker_run_command = format!(
        "docker run -d --name {} \\\n  -e PIPING_RUN_MODE=proxy \\\n  -e PIPING_SERVER__BIND=0.0.0.0:8080 \\\n  -e {}={} \\\n  -e {}={} \\\n  -p 8080:8080 {}",
        shell_arg(&format!("piping-proxy-{}", proxy_node.slug)),
        PROXY_NODE_ID_ENV_KEY,
        shell_arg(&proxy_node.id.to_string()),
        PROXY_NODE_SECRET_ENV_KEY,
        shell_arg(&secret),
        shell_arg(&image),
    );

    ProxyNodeBootstrap {
        node_id: proxy_node.id.to_string(),
        node_slug: proxy_node.slug.clone(),
        node_secret: secret,
        env,
        docker_run_command,
    }
}

fn shell_arg(value: &str) -> String {
    if value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | ':'))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}
