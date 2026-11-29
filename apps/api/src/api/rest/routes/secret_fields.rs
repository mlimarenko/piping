use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::permission_helpers::{ensure_access_with_resource, secret_field_action_for_intent};
use crate::api::rest::envelope_extractors::{
    EnvelopeJson, Query, RequireAuthenticated, account_session_allowed,
};
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::validation::parse_uuid;
use crate::app::AppState;
use crate::contexts::sync::domain::SYNC_PROVIDER_CONSUMER_TYPE;
use piping_inventory_domain::access_control::domain::principal::ServicePrincipalRepository;
use piping_inventory_domain::access_control::domain::{
    Action, OIDC_CLIENT_SECRET_CONSUMER_TYPE, ResourceType,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::secrets::application::consumer_type::{
    ASSISTANT_INSTANCE_CONSUMER_TYPE, CONNECTION_CONFIG_RECORD_CONSUMER_TYPE,
    CONNECTION_TARGET_SECRET_CONSUMER_TYPE, INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE,
    INVENTORY_FHRP_GROUP_CONSUMER_TYPE, PROXY_NODE_CREDENTIAL_CONSUMER_TYPE,
    SERVICE_PRINCIPAL_CREDENTIAL_CONSUMER_TYPE, VALID_SECRET_FIELD_CONSUMER_TYPES,
};
use piping_inventory_domain::secrets::application::{
    ApplySecretFieldIntentInput, SecretFieldIntent,
    is_user_connection_credential_set_consumer_type, normalize_secret_field_consumer_type,
};
use piping_inventory_domain::secrets::domain::SECRET_KIND_FIELD;
use piping_inventory_domain::secrets::domain::user_connection_credentials::{
    USER_CONNECTION_CREDENTIAL_OWNER_SCOPE_TYPE, USER_CONNECTION_CREDENTIAL_SET_CONSUMER_TYPE,
};
use piping_inventory_domain::secrets::infrastructure::SecretRepository;
use piping_inventory_domain::shared::request_context::RequestContext;

/// Consumer type of an account password. The dedicated self-service and admin
/// password endpoints own it and write through the intent service directly;
/// this generic surface refuses it so a general secret scope can never touch
/// the credential-plane mirror.
const USER_AUTH_PASSWORD_CONSUMER_TYPE: &str = "user_auth_password";

/// Singleton resource id used by the instance-settings owner routes.
const SETTINGS_OWNER_RESOURCE_ID: &str = "settings";
/// Singleton resource id used by the assistant owner routes.
const ASSISTANT_OWNER_RESOURCE_ID: &str = "assistant";

/// Consumer types the MCP bridge refuses.
///
/// Account credentials have no MCP authority model, and the assistant instance
/// key needs two different owner resources (Settings and Assistant) that a
/// single token-scope pair cannot express. Refusing them keeps the bridge from
/// carrying the call on a broader scope than the REST owner enforces.
pub(crate) const MCP_DENIED_SECRET_FIELD_CONSUMER_TYPES: &[&str] = &[
    USER_CONNECTION_CREDENTIAL_SET_CONSUMER_TYPE,
    USER_AUTH_PASSWORD_CONSUMER_TYPE,
    ASSISTANT_INSTANCE_CONSUMER_TYPE,
];

/// Which generic secret-field surface is being authorized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SecretFieldCall {
    /// `GET /api/v1/secret-fields`
    ListStates,
    /// `PUT /api/v1/secret-fields`
    ApplyIntent,
}

/// Where one resolved policy requirement points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecretFieldResourceId {
    /// The resource type as a whole, with no object id.
    Collection,
    /// One singleton owner resource (`settings`, `assistant`).
    Fixed(&'static str),
    /// One inventory object addressed as `inventory:<consumer_id>`.
    InventoryObject,
    /// One connection target addressed as `connection_target:<consumer_id>`.
    ConnectionTargetObject,
}

impl SecretFieldResourceId {
    fn resolve(self, consumer_id: Uuid) -> Option<String> {
        match self {
            Self::Collection => None,
            Self::Fixed(value) => Some(value.to_string()),
            Self::InventoryObject => Some(format!("inventory:{consumer_id}")),
            Self::ConnectionTargetObject => Some(format!("connection_target:{consumer_id}")),
        }
    }

    /// How the catalog names this id: a literal or the prefix of a resolved one.
    fn catalog_descriptor(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Collection => None,
            Self::Fixed(value) => Some(("resource_id", value)),
            Self::InventoryObject => Some(("resource_id_prefix", "inventory:")),
            Self::ConnectionTargetObject => Some(("resource_id_prefix", "connection_target:")),
        }
    }
}

/// Object attributes a policy with constraints needs to evaluate correctly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SecretFieldAttributeSource {
    None,
    FhrpGroup,
    ConnectionTarget,
    PlaybookPrincipal,
}

/// One policy decision a secret-field call must satisfy.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SecretFieldRequirement {
    action: Action,
    resource_type: ResourceType,
    resource_id: SecretFieldResourceId,
    attributes: SecretFieldAttributeSource,
}

impl SecretFieldRequirement {
    fn collection(action: Action, resource_type: ResourceType) -> Self {
        Self {
            action,
            resource_type,
            resource_id: SecretFieldResourceId::Collection,
            attributes: SecretFieldAttributeSource::None,
        }
    }

    fn fixed(action: Action, resource_type: ResourceType, resource_id: &'static str) -> Self {
        Self {
            action,
            resource_type,
            resource_id: SecretFieldResourceId::Fixed(resource_id),
            attributes: SecretFieldAttributeSource::None,
        }
    }

    fn fhrp_group_object(action: Action) -> Self {
        Self {
            action,
            resource_type: ResourceType::Inventory,
            resource_id: SecretFieldResourceId::InventoryObject,
            attributes: SecretFieldAttributeSource::FhrpGroup,
        }
    }

    fn connection_target_object(action: Action) -> Self {
        Self {
            action,
            resource_type: ResourceType::ConnectionTarget,
            resource_id: SecretFieldResourceId::ConnectionTargetObject,
            attributes: SecretFieldAttributeSource::ConnectionTarget,
        }
    }
}

/// What one secret-field call is authorized against.
///
/// The requirements are the owning domain's own authority, never the generic
/// `secret_variable` collection: editing a domain-owned field with a standalone
/// secret-management grant is exactly the bypass this model removes. A call is
/// allowed only when every requirement passes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SecretFieldAuthority {
    requirements: Vec<SecretFieldRequirement>,
}

/// The token-scope pairs an MCP endpoint can check: one primary pair and an
/// optional second pair. Both pairs must share the same resource id, which is
/// why multi-owner authorities are refused by the MCP bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpSecretFieldProjection {
    pub(crate) primary: (&'static str, &'static str),
    pub(crate) additional: Option<(&'static str, &'static str)>,
}

impl SecretFieldAuthority {
    fn new(requirements: Vec<SecretFieldRequirement>) -> Self {
        Self { requirements }
    }

    fn single(requirement: SecretFieldRequirement) -> Self {
        Self::new(vec![requirement])
    }

    /// Canonical `(action, resource_type)` pair of the first requirement, when
    /// the authority requires a token scope at all. Owner-session authorities
    /// have no scope requirement and cannot be projected onto MCP.
    pub(crate) fn scope_pair(&self) -> Option<(&'static str, &'static str)> {
        let first = self.requirements.first()?;
        Some((first.action.as_str(), first.resource_type.as_str()))
    }

    /// Second pair when the authority has exactly two requirements.
    pub(crate) fn additional_scope(&self) -> Option<(&'static str, &'static str)> {
        let second = self.requirements.get(1)?;
        Some((second.action.as_str(), second.resource_type.as_str()))
    }

    /// Concrete object resource id of the first requirement.
    pub(crate) fn resource_id(&self, consumer_id: Uuid) -> Option<String> {
        self.requirements
            .first()
            .and_then(|requirement| requirement.resource_id.resolve(consumer_id))
    }

    /// Project the authority onto the MCP token-scope model.
    ///
    /// Fails when the authority names no scope, more than two scopes or
    /// different object ids per scope: the bridge would then check a broader or
    /// narrower grant than the REST owner enforces.
    pub(crate) fn mcp_projection(
        &self,
        consumer_id: Uuid,
    ) -> Result<McpSecretFieldProjection, SecretFieldAuthorityError> {
        let Some(primary) = self.scope_pair() else {
            return Err(SecretFieldAuthorityError::UnsupportedMcpAuthority);
        };
        if self.requirements.len() > 2 {
            return Err(SecretFieldAuthorityError::UnsupportedMcpAuthority);
        }
        let primary_resource_id = self.resource_id(consumer_id);
        if let Some(second) = self.requirements.get(1)
            && second.resource_id.resolve(consumer_id) != primary_resource_id
        {
            return Err(SecretFieldAuthorityError::UnsupportedMcpAuthority);
        }
        Ok(McpSecretFieldProjection {
            primary,
            additional: self.additional_scope(),
        })
    }

    fn requirements(&self) -> &[SecretFieldRequirement] {
        &self.requirements
    }
}

/// A secret-field call the resolver refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SecretFieldAuthorityError {
    UnsupportedIntent,
    /// The dedicated account-password endpoints own this consumer.
    RefusedConsumer,
    /// A consumer that normalization accepts but this surface does not map.
    UnsupportedConsumer,
    /// The resolved requirements cannot be expressed as MCP token scopes.
    UnsupportedMcpAuthority,
}

impl SecretFieldAuthorityError {
    /// Message of the accepted contract this endpoint reports.
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::UnsupportedIntent => "intent must be one of: set, rotate, clear",
            Self::RefusedConsumer => {
                "consumer_type 'user_auth_password' is not served by /api/v1/secret-fields; use /api/v1/user/settings/password or /api/v1/admin/access-control/users/{id}/password"
            }
            Self::UnsupportedConsumer => "consumer_type is not supported by /api/v1/secret-fields",
            Self::UnsupportedMcpAuthority => {
                "secret-field authority cannot be projected onto MCP token scopes"
            }
        }
    }

    pub(crate) fn into_app_error(self) -> AppError {
        AppError::Validation(self.message().to_string())
    }
}

/// Resolve what one secret-field call must be authorized against.
///
/// This is the single place the consumer/intent decision lives: the handlers
/// below enforce every requirement, and the MCP catalog projects the same
/// resolution instead of assuming one HTTP-method-wide action. Each consumer is
/// gated by the domain that owns the secret:
///
/// - FHRP groups and inventory custom fields by `inventory` on the object or
///   collection the owning route uses;
/// - connection targets by `connection_target` on the addressed target;
/// - connection-config records by `config_context`;
/// - sync providers by `inventory` (their CRUD authority), plus the secret
///   mutation itself so a caller cannot rewrite provider credentials without
///   the secret grant the update route also requires;
/// - proxy nodes by `proxy_node` plus the secret authority their administration
///   routes require; OIDC by `keycloak` on `settings`, playbook service principals
///   by `service_principal`;
/// - the assistant instance by both `settings` and `assistant`, because that is
///   where its key is administered, plus the secret mutation;
/// - personal credential sets by an exact owner and account-session check.
///
/// `user_auth_password` is refused outright: only the dedicated password
/// endpoints may write the account-credential mirror.
pub(crate) fn resolve_secret_field_authority(
    call: SecretFieldCall,
    consumer_type: &str,
    intent: Option<&str>,
) -> Result<SecretFieldAuthority, SecretFieldAuthorityError> {
    if matches!(call, SecretFieldCall::ApplyIntent)
        && SecretFieldIntent::parse(intent.unwrap_or_default()).is_err()
    {
        return Err(SecretFieldAuthorityError::UnsupportedIntent);
    }
    let owner_action = |read: Action, write: Action| match call {
        SecretFieldCall::ListStates => read,
        SecretFieldCall::ApplyIntent => write,
    };
    let secret_action = || {
        secret_field_action_for_intent(intent.unwrap_or_default())
            .ok_or(SecretFieldAuthorityError::UnsupportedIntent)
    };

    let authority = match consumer_type.trim() {
        USER_AUTH_PASSWORD_CONSUMER_TYPE => return Err(SecretFieldAuthorityError::RefusedConsumer),
        USER_CONNECTION_CREDENTIAL_SET_CONSUMER_TYPE => SecretFieldAuthority::new(Vec::new()),
        INVENTORY_FHRP_GROUP_CONSUMER_TYPE => SecretFieldAuthority::single(
            SecretFieldRequirement::fhrp_group_object(owner_action(Action::Read, Action::Update)),
        ),
        INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE => {
            SecretFieldAuthority::single(SecretFieldRequirement::collection(
                owner_action(Action::Read, Action::Update),
                ResourceType::Inventory,
            ))
        }
        CONNECTION_TARGET_SECRET_CONSUMER_TYPE => {
            SecretFieldAuthority::single(SecretFieldRequirement::connection_target_object(
                owner_action(Action::Read, Action::Update),
            ))
        }
        CONNECTION_CONFIG_RECORD_CONSUMER_TYPE => {
            SecretFieldAuthority::single(SecretFieldRequirement::collection(
                owner_action(Action::Read, Action::Update),
                ResourceType::ConfigContext,
            ))
        }
        SYNC_PROVIDER_CONSUMER_TYPE => {
            let owner = SecretFieldRequirement::collection(
                owner_action(Action::Read, Action::Update),
                ResourceType::Inventory,
            );
            match call {
                SecretFieldCall::ListStates => SecretFieldAuthority::single(owner),
                SecretFieldCall::ApplyIntent => SecretFieldAuthority::new(vec![
                    owner,
                    SecretFieldRequirement::collection(
                        secret_action()?,
                        ResourceType::SecretVariable,
                    ),
                ]),
            }
        }
        PROXY_NODE_CREDENTIAL_CONSUMER_TYPE => {
            let owner = SecretFieldRequirement::collection(
                owner_action(Action::Read, Action::Update),
                ResourceType::ProxyNode,
            );
            match call {
                SecretFieldCall::ListStates => SecretFieldAuthority::single(owner),
                SecretFieldCall::ApplyIntent => SecretFieldAuthority::new(vec![
                    owner,
                    SecretFieldRequirement::collection(
                        Action::Secret,
                        ResourceType::SecretVariable,
                    ),
                ]),
            }
        }
        OIDC_CLIENT_SECRET_CONSUMER_TYPE => {
            SecretFieldAuthority::single(SecretFieldRequirement::fixed(
                owner_action(Action::Read, Action::Update),
                ResourceType::Keycloak,
                SETTINGS_OWNER_RESOURCE_ID,
            ))
        }
        SERVICE_PRINCIPAL_CREDENTIAL_CONSUMER_TYPE => {
            let mut owner = SecretFieldRequirement::collection(
                owner_action(Action::Read, Action::Update),
                ResourceType::ServicePrincipal,
            );
            owner.attributes = SecretFieldAttributeSource::PlaybookPrincipal;
            SecretFieldAuthority::single(owner)
        }
        ASSISTANT_INSTANCE_CONSUMER_TYPE => match call {
            SecretFieldCall::ListStates => SecretFieldAuthority::new(vec![
                SecretFieldRequirement::fixed(
                    Action::Read,
                    ResourceType::Settings,
                    SETTINGS_OWNER_RESOURCE_ID,
                ),
                SecretFieldRequirement::fixed(
                    Action::Read,
                    ResourceType::Assistant,
                    ASSISTANT_OWNER_RESOURCE_ID,
                ),
            ]),
            SecretFieldCall::ApplyIntent => SecretFieldAuthority::new(vec![
                SecretFieldRequirement::fixed(
                    Action::Update,
                    ResourceType::Settings,
                    SETTINGS_OWNER_RESOURCE_ID,
                ),
                SecretFieldRequirement::fixed(
                    Action::Update,
                    ResourceType::Assistant,
                    ASSISTANT_OWNER_RESOURCE_ID,
                ),
                SecretFieldRequirement::collection(secret_action()?, ResourceType::SecretVariable),
            ]),
        },
        _ => return Err(SecretFieldAuthorityError::UnsupportedConsumer),
    };
    Ok(authority)
}

fn secret_field_call_intents(call: SecretFieldCall) -> Vec<Option<&'static str>> {
    match call {
        SecretFieldCall::ListStates => vec![None],
        SecretFieldCall::ApplyIntent => SecretFieldIntent::ALL
            .into_iter()
            .map(|intent| Some(intent.as_str()))
            .collect(),
    }
}

/// Every scope the named surface can require through the MCP bridge.
///
/// Listing happens before the arguments are known, so the catalog shows an
/// operation when the token holds any grant a bridged call can require and
/// re-checks the concrete requirements when a call arrives. Refused consumers
/// are excluded so their owner scopes never advertise the operation.
pub(crate) fn secret_field_surface_scopes(
    call: SecretFieldCall,
) -> Vec<(&'static str, &'static str)> {
    let intents = secret_field_call_intents(call);
    let mut scopes = Vec::new();
    for consumer_type in VALID_SECRET_FIELD_CONSUMER_TYPES {
        if is_mcp_denied_secret_field_consumer(consumer_type) {
            continue;
        }
        for intent in &intents {
            let Ok(authority) = resolve_secret_field_authority(call, consumer_type, *intent) else {
                continue;
            };
            for requirement in authority.requirements() {
                let pair = (
                    requirement.action.as_str(),
                    requirement.resource_type.as_str(),
                );
                if !scopes.contains(&pair) {
                    scopes.push(pair);
                }
            }
        }
    }
    scopes
}

/// Per-consumer requirements the MCP catalog advertises for one call surface.
///
/// Built from the same resolver the handlers enforce, so a consumer cannot be
/// listed with a scope the call gate would not actually accept.
pub(crate) fn secret_field_authority_catalog_json(call: SecretFieldCall) -> serde_json::Value {
    let intents = secret_field_call_intents(call);
    let mut rows = Vec::new();
    for consumer_type in VALID_SECRET_FIELD_CONSUMER_TYPES {
        if is_mcp_denied_secret_field_consumer(consumer_type) {
            continue;
        }
        for intent in &intents {
            let Ok(authority) = resolve_secret_field_authority(call, consumer_type, *intent) else {
                continue;
            };
            let mut row = serde_json::Map::new();
            row.insert(
                "consumer_type".to_string(),
                serde_json::Value::from(*consumer_type),
            );
            if let Some(intent) = intent {
                row.insert("intent".to_string(), serde_json::Value::from(*intent));
            }
            row.insert(
                "requirements".to_string(),
                serde_json::Value::Array(
                    authority
                        .requirements()
                        .iter()
                        .map(|requirement| {
                            let mut value = serde_json::json!({
                                "action": requirement.action.as_str(),
                                "resource_type": requirement.resource_type.as_str(),
                            });
                            if let Some((key, descriptor)) =
                                requirement.resource_id.catalog_descriptor()
                            {
                                value[key] = serde_json::Value::from(descriptor);
                            }
                            value
                        })
                        .collect(),
                ),
            );
            rows.push(serde_json::Value::Object(row));
        }
    }
    serde_json::Value::Array(rows)
}

/// Whether `consumer_type` names a consumer the MCP bridge refuses.
pub(crate) fn is_mcp_denied_secret_field_consumer(consumer_type: &str) -> bool {
    let consumer_type = consumer_type.trim();
    MCP_DENIED_SECRET_FIELD_CONSUMER_TYPES.contains(&consumer_type)
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct SecretFieldStatesQuery {
    pub consumer_type: String,
    pub consumer_id: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ApplySecretFieldIntentPayload {
    pub consumer_type: String,
    pub consumer_id: String,
    pub owner_scope_type: String,
    pub owner_scope_id: String,
    pub field_key: String,
    pub intent: String,
    pub value: Option<String>,
    pub secret_id: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SecretFieldStateResponse {
    pub consumer_type: String,
    pub consumer_id: String,
    pub owner_scope_type: String,
    pub owner_scope_id: String,
    pub field_key: String,
    pub enabled: bool,
    pub secret_id: Option<String>,
    pub has_value: bool,
}

/// List the state of secret fields for an entity.
#[utoipa::path(
    get,
    path = "/api/v1/secret-fields",
    tag = "secret-fields",
    params(
        ("consumer_type" = String, Query, description = "Secret field consumer type"),
        ("consumer_id" = String, Query, description = "Secret field consumer UUID"),
    ),
    responses(
        (status = 200, description = "Secret field states", body = [SecretFieldStateResponse]),
        (status = 400, description = "Invalid secret field query", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Secret field access denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_secret_field_states(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<SecretFieldStatesQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let consumer_type = match normalize_secret_field_consumer_type(&query.consumer_type) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let authority =
        match resolve_secret_field_authority(SecretFieldCall::ListStates, &consumer_type, None) {
            Ok(value) => value,
            Err(error) => return handle_app_error(error.into_app_error()),
        };
    let consumer_id = match parse_uuid(&query.consumer_id, "consumer_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) =
        ensure_secret_field_authority(&state, &request_context, consumer_id, &authority).await
    {
        return handle_app_error(error);
    }
    if let Err(error) =
        ensure_user_owned_secret_access(&state, &request_context, &consumer_type, consumer_id, None)
            .await
    {
        return handle_app_error(error);
    }

    match state
        .services
        .secret_field_states
        .list_for_consumer(&consumer_type, consumer_id)
        .await
    {
        Ok(states) => (
            StatusCode::OK,
            Json(
                states
                    .into_iter()
                    .map(map_state_response)
                    .collect::<Vec<_>>(),
            ),
        )
            .into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Apply set/clear/keep intents to secret fields.
#[utoipa::path(
    put,
    path = "/api/v1/secret-fields",
    tag = "secret-fields",
    request_body = ApplySecretFieldIntentPayload,
    responses(
        (status = 200, description = "Secret field state", body = SecretFieldStateResponse),
        (status = 400, description = "Invalid secret field intent", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Secret field access denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn apply_secret_field_intent(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ApplySecretFieldIntentPayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let consumer_type = match normalize_secret_field_consumer_type(&payload.consumer_type) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let authority = match resolve_secret_field_authority(
        SecretFieldCall::ApplyIntent,
        &consumer_type,
        Some(payload.intent.as_str()),
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error.into_app_error()),
    };
    let consumer_id = match parse_uuid(&payload.consumer_id, "consumer_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    // Every owning-domain requirement is enforced before the intent, the owner
    // scope or a secret id is parsed, so a forbidden call creates no state.
    if let Err(error) =
        ensure_secret_field_authority(&state, &request_context, consumer_id, &authority).await
    {
        return handle_app_error(error);
    }
    let intent = match SecretFieldIntent::parse(&payload.intent) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let owner_scope_id = match parse_uuid(&payload.owner_scope_id, "owner_scope_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = ensure_user_owned_secret_access(
        &state,
        &request_context,
        &consumer_type,
        consumer_id,
        Some(owner_scope_id),
    )
    .await
    {
        return handle_app_error(error);
    }
    let secret_id = match payload.secret_id.as_ref() {
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => match parse_uuid(raw, "secret_id") {
            Ok(value) => Some(value),
            Err(error) => return handle_app_error(error),
        },
        None => None,
    };
    // Binding an existing secret is a use of that secret. Domain consumers need
    // `Secret` on the concrete secret id; the personal credential plane instead
    // accepts only the exact field secret already bound to this owned set and
    // field, so a named/shared secret cannot borrow the owner exemption.
    if let Some(secret_id) = secret_id {
        let result = if is_user_connection_credential_set_consumer_type(&consumer_type) {
            ensure_personal_credential_secret_reference(
                &state,
                &request_context,
                &consumer_type,
                consumer_id,
                &payload.field_key,
                secret_id,
            )
            .await
        } else {
            ensure_named_secret_access(&state, &request_context, secret_id).await
        };
        if let Err(error) = result {
            return handle_app_error(error);
        }
    }

    let input = ApplySecretFieldIntentInput {
        consumer_type,
        consumer_id,
        owner_scope_type: payload.owner_scope_type,
        owner_scope_id,
        field_key: payload.field_key,
        intent,
        value: payload.value,
        secret_id,
    };

    match state
        .services
        .secret_field_intents
        .apply_intent(input)
        .await
    {
        Ok(state) => (StatusCode::OK, Json(map_state_response(state))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Require `Secret` on the concrete named secret a caller wants to bind.
///
/// The canonical prefixed resource id keeps per-secret allow/deny policies and
/// the PAT scope ceiling effective; a collection-wide consumer grant cannot
/// stand in for it.
async fn ensure_named_secret_access(
    state: &AppState,
    request_context: &RequestContext,
    secret_id: Uuid,
) -> Result<(), AppError> {
    let resource_id = format!("secret_variable:{secret_id}");
    ensure_access_with_resource(
        state,
        request_context,
        Action::Secret,
        ResourceType::SecretVariable,
        Some(resource_id.as_str()),
    )
    .await
}

async fn ensure_user_owned_secret_access(
    state: &AppState,
    request_context: &RequestContext,
    consumer_type: &str,
    consumer_id: Uuid,
    owner_scope_id: Option<Uuid>,
) -> Result<(), AppError> {
    let normalized = normalize_secret_field_consumer_type(consumer_type)?;
    if !is_user_connection_credential_set_consumer_type(&normalized) {
        return Ok(());
    }
    // The account plane is reachable only from an interactive browser session;
    // a personal API token or playbook job token must not edit the store it
    // could otherwise use to mint broader authority.
    if request_context.api_token_id.is_some()
        || !account_session_allowed(request_context.auth_method.as_str())
    {
        if request_context.user_id.is_some() || request_context.api_token_id.is_some() {
            return Err(AppError::Forbidden(
                "ACCOUNT_SESSION_REQUIRED: this endpoint accepts only an interactive account session"
                    .to_string(),
            ));
        }
        return Err(AppError::Forbidden(
            "User credentials require authentication".to_string(),
        ));
    }

    let actor_id = request_context.user_id.ok_or_else(|| {
        AppError::Forbidden("User credentials require authentication".to_string())
    })?;
    if owner_scope_id.is_some_and(|owner| owner != actor_id) {
        return Err(AppError::Forbidden(
            "Cannot modify credentials for another user".to_string(),
        ));
    }
    state
        .services
        .user_credential_sets
        .get_for_user(actor_id, consumer_id)
        .await
        .map_err(|error| match error {
            AppError::NotFound(_) | AppError::Forbidden(_) => {
                AppError::Forbidden("Credential set is not owned by current user".to_string())
            }
            other => other,
        })?;
    Ok(())
}

/// A personal credential-set field accepts inline values or the exact field
/// secret already bound to this owned set and field.
///
/// The account plane deliberately has no global secret scope. That makes the
/// binding metadata the authority: it must name this actor as the owner and this
/// consumer/field, and the referenced secret must be a field secret, not a named
/// or shared secret that could later follow its own rotation.
async fn ensure_personal_credential_secret_reference(
    state: &AppState,
    request_context: &RequestContext,
    consumer_type: &str,
    consumer_id: Uuid,
    field_key: &str,
    secret_id: Uuid,
) -> Result<(), AppError> {
    let actor_id = request_context.user_id.ok_or_else(|| {
        AppError::Forbidden("User credentials require authentication".to_string())
    })?;
    let invalid = || {
        AppError::Validation(
            "Personal credential fields accept inline values or the field's existing owned secret"
                .to_string(),
        )
    };
    let bindings = state
        .repositories
        .secrets
        .list_usage_bindings_for_consumer(consumer_type, consumer_id)
        .await?;
    let binding = bindings
        .iter()
        .find(|binding| binding.field_key == field_key)
        .ok_or_else(|| invalid())?;
    if binding.secret_id != secret_id
        || binding.owner_scope_type != USER_CONNECTION_CREDENTIAL_OWNER_SCOPE_TYPE
        || binding.owner_scope_id != actor_id
    {
        return Err(invalid());
    }
    let variable = state
        .repositories
        .secrets
        .get_variable_by_id(secret_id)
        .await?
        .ok_or_else(|| invalid())?;
    if variable.kind != SECRET_KIND_FIELD {
        return Err(invalid());
    }
    Ok(())
}

/// Enforce every owning-domain requirement of one resolved secret-field call.
async fn ensure_secret_field_authority(
    state: &AppState,
    request_context: &RequestContext,
    consumer_id: Uuid,
    authority: &SecretFieldAuthority,
) -> Result<(), AppError> {
    for requirement in authority.requirements() {
        ensure_secret_field_requirement(state, request_context, consumer_id, requirement).await?;
    }
    Ok(())
}

async fn ensure_secret_field_requirement(
    state: &AppState,
    request_context: &RequestContext,
    consumer_id: Uuid,
    requirement: &SecretFieldRequirement,
) -> Result<(), AppError> {
    let resource_id = requirement.resource_id.resolve(consumer_id);
    match requirement.attributes {
        SecretFieldAttributeSource::FhrpGroup => {
            super::inventory::ipam::fhrp_groups::load_authorized_fhrp_group(
                state,
                request_context,
                requirement.action.clone(),
                consumer_id,
            )
            .await
            .map(|_| ())
        }
        SecretFieldAttributeSource::ConnectionTarget => {
            // The dedicated target routes carry resolved facets so constrained
            // Allow and Deny policies evaluate instead of being dropped.
            let attributes =
                crate::api::connection_authz_attributes::connection_target_authz_attributes_for(
                    state,
                    consumer_id,
                    None,
                )
                .await?;
            state
                .services
                .policy_evaluation
                .ensure_access_with_attributes(
                    request_context,
                    requirement.action.clone(),
                    requirement.resource_type.clone(),
                    resource_id.as_deref(),
                    Some(attributes),
                )
                .await
        }
        SecretFieldAttributeSource::None | SecretFieldAttributeSource::PlaybookPrincipal => {
            ensure_access_with_resource(
                state,
                request_context,
                requirement.action.clone(),
                requirement.resource_type.clone(),
                resource_id.as_deref(),
            )
            .await?;
            // The renamed playbook grant must not cover source credentials.
            if requirement.attributes == SecretFieldAttributeSource::PlaybookPrincipal
                && !state
                    .repositories
                    .playbooks
                    .get_service_principal(consumer_id)
                    .await?
                    .is_some_and(|identity| identity.kind == "playbook")
            {
                return Err(AppError::NotFound(
                    "Playbook service principal not found".into(),
                ));
            }
            Ok(())
        }
    }
}

fn map_state_response(
    state: piping_inventory_domain::secrets::application::SecretFieldState,
) -> SecretFieldStateResponse {
    SecretFieldStateResponse {
        consumer_type: state.consumer_type,
        consumer_id: state.consumer_id.to_string(),
        owner_scope_type: state.owner_scope_type,
        owner_scope_id: state.owner_scope_id.to_string(),
        field_key: state.field_key,
        enabled: state.enabled,
        secret_id: state.secret_id.map(|value| value.to_string()),
        has_value: state.has_value,
    }
}

#[cfg(test)]
mod tests {
    use super::{SecretFieldAuthorityError, SecretFieldCall, resolve_secret_field_authority};
    use piping_inventory_domain::secrets::application::consumer_type::VALID_SECRET_FIELD_CONSUMER_TYPES;

    const USER_AUTH_PASSWORD: &str = "user_auth_password";

    #[test]
    fn every_accepted_consumer_has_a_domain_authority() {
        for consumer_type in VALID_SECRET_FIELD_CONSUMER_TYPES {
            if *consumer_type == USER_AUTH_PASSWORD {
                assert_eq!(
                    resolve_secret_field_authority(
                        SecretFieldCall::ApplyIntent,
                        consumer_type,
                        Some("set")
                    ),
                    Err(SecretFieldAuthorityError::RefusedConsumer),
                    "account passwords belong to the dedicated password endpoints"
                );
                continue;
            }
            assert!(
                resolve_secret_field_authority(SecretFieldCall::ListStates, consumer_type, None)
                    .is_ok(),
                "{consumer_type} has no state-list authority"
            );
            assert!(
                resolve_secret_field_authority(
                    SecretFieldCall::ApplyIntent,
                    consumer_type,
                    Some("set")
                )
                .is_ok(),
                "{consumer_type} has no write authority"
            );
        }
    }

    #[test]
    fn personal_credential_set_has_no_collection_secret_requirement() {
        use piping_inventory_domain::secrets::domain::user_connection_credentials::USER_CONNECTION_CREDENTIAL_SET_CONSUMER_TYPE;

        for call in [SecretFieldCall::ListStates, SecretFieldCall::ApplyIntent] {
            let authority = resolve_secret_field_authority(
                call,
                USER_CONNECTION_CREDENTIAL_SET_CONSUMER_TYPE,
                Some("set"),
            )
            .expect("personal credential authority");
            assert!(
                authority.requirements().is_empty(),
                "the account plane is owner-session gated, not secret-scope gated"
            );
            assert_eq!(authority.scope_pair(), None);
        }
    }

    #[test]
    fn assistant_authority_is_not_one_mcp_scope_pair() {
        let authority = resolve_secret_field_authority(
            SecretFieldCall::ApplyIntent,
            "assistant_instance",
            Some("set"),
        )
        .expect("assistant authority");
        assert_eq!(authority.requirements().len(), 3);
        assert_eq!(
            authority.mcp_projection(uuid::Uuid::nil()),
            Err(SecretFieldAuthorityError::UnsupportedMcpAuthority),
            "settings and assistant owner ids cannot share one MCP resource id"
        );
    }

    #[test]
    fn sync_provider_write_requires_owner_and_secret_mutation() {
        let authority = resolve_secret_field_authority(
            SecretFieldCall::ApplyIntent,
            "sync_provider",
            Some("set"),
        )
        .expect("sync-provider authority");
        assert_eq!(authority.scope_pair(), Some(("update", "inventory")));
        assert_eq!(
            authority.additional_scope(),
            Some(("update", "secret_variable"))
        );
        let projection = authority
            .mcp_projection(uuid::Uuid::nil())
            .expect("two collection scopes project onto MCP");
        assert_eq!(projection.primary, ("update", "inventory"));
        assert_eq!(projection.additional, Some(("update", "secret_variable")));

        let unsupported = resolve_secret_field_authority(
            SecretFieldCall::ApplyIntent,
            "sync_provider",
            Some("reveal"),
        );
        assert!(matches!(
            unsupported,
            Err(SecretFieldAuthorityError::UnsupportedIntent)
        ));
    }

    #[test]
    fn proxy_credential_mutation_requires_proxy_and_secret_authority() {
        for intent in ["set", "rotate", "clear"] {
            let authority = resolve_secret_field_authority(
                SecretFieldCall::ApplyIntent,
                "proxy_node:credential",
                Some(intent),
            )
            .expect("proxy authority");
            assert_eq!(authority.scope_pair(), Some(("update", "proxy_node")));
            assert_eq!(
                authority.additional_scope(),
                Some(("secret", "secret_variable"))
            );
        }
    }

    #[test]
    fn mutation_catalog_only_advertises_executable_intents() {
        let catalog = super::secret_field_authority_catalog_json(SecretFieldCall::ApplyIntent);
        let rows = catalog.as_array().expect("authority catalog");
        assert!(!rows.is_empty());
        for row in rows {
            let intent = row["intent"].as_str().expect("mutation intent");
            assert!(
                piping_inventory_domain::secrets::application::SecretFieldIntent::parse(intent)
                    .is_ok(),
                "catalog advertised an unsupported mutation"
            );
        }
    }
}
