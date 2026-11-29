use std::collections::HashMap;
use std::time::Instant;

use chrono::{DateTime, Utc};
use redis::aio::ConnectionManager;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::policy_cache::{build_policy_cache_key, load_policy_cache_generations};
use crate::access_control::domain::{
    Action, Policy, PolicyDecision, PolicyDecisionMetadata, Principal, ResourceType,
    evaluate_policies_for_any_object, evaluate_policies_with_metadata,
};
use crate::access_control::infrastructure::persistence::{
    PolicyRepository, RoleRepository, SqlxPolicyRepository, SqlxRoleRepository, SqlxUserRepository,
    UserRepository,
};
use crate::cache::redis::cache;
use crate::config::constants::DEFAULT_CACHE_TTL_SECONDS;
use crate::errors::AppError;
use crate::observability::metrics;
use crate::shared::request_context::RequestContext;

pub struct AccessControlService<U, R, P> {
    user_repository: U,
    role_repository: R,
    policy_repository: P,
    policy_cache: Option<ConnectionManager>,
    policy_cache_ttl_seconds: u64,
}

const POLICY_CACHE_METRIC_NAME: &str = "access_control_policies";

/// A single allowed `(action, resource_type)` pair in a principal's effective
/// authorization. Type-level (resource-id-agnostic): a resource-scoped allow
/// policy still surfaces here, because UI gating keys off "can do X to some
/// resource of this type", while per-object authority stays an API-side check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capability {
    pub action: Action,
    pub resource_type: ResourceType,
}

/// A principal's effective authorization snapshot: the role names it resolves to
/// and the type-level capability grid the UI uses to gate navigation and controls.
#[derive(Debug, Clone, Default)]
pub struct EffectiveAuthorization {
    pub roles: Vec<String>,
    pub capabilities: Vec<Capability>,
}

/// One repeatable-read snapshot of a request's live authorization inputs.
///
/// The status view answers its template question and both target questions from
/// this single policy set. Two independent reads could otherwise answer
/// `connect` from one database state and `delegate_credentials` from the next,
/// so a swap that never held both grants at once would authorize a request.
pub struct OwnedStatusAuthority {
    policies: Vec<Policy>,
}

impl OwnedStatusAuthority {
    /// A snapshot that answers every policy question with Deny.
    ///
    /// An authorizer that decides entirely on its own — a test double, not the
    /// launch gate — carries this instead of a database snapshot; it can never
    /// grant anything.
    pub fn denied() -> Self {
        Self {
            policies: Vec::new(),
        }
    }

    #[cfg(test)]
    fn from_policies(policies: Vec<Policy>) -> Self {
        Self { policies }
    }
}

impl<U, R, P> AccessControlService<U, R, P>
where
    U: UserRepository,
    R: RoleRepository,
    P: PolicyRepository,
{
    pub fn new(user_repository: U, role_repository: R, policy_repository: P) -> Self {
        Self {
            user_repository,
            role_repository,
            policy_repository,
            policy_cache: None,
            policy_cache_ttl_seconds: DEFAULT_CACHE_TTL_SECONDS,
        }
    }

    pub fn new_with_cache(
        user_repository: U,
        role_repository: R,
        policy_repository: P,
        // A plain `ConnectionManager`, not `Arc<Mutex<_>>`. The manager is
        // already cheaply cloneable and internally multiplexed, so a mutex only
        // serializes concurrent authorization checks into a queue. Taking it
        // unwrapped here also removes the need to unlock it during construction,
        // so the constructor never has to panic on a lock.
        policy_cache: ConnectionManager,
    ) -> Self {
        Self {
            user_repository,
            role_repository,
            policy_repository,
            policy_cache: Some(policy_cache),
            policy_cache_ttl_seconds: DEFAULT_CACHE_TTL_SECONDS,
        }
    }

    /// Decide one request-scoped access question.
    ///
    /// Delegates to [`check_access_with_attributes`]: a request-derived decision
    /// must evaluate in the SAME context (`ip`/`timestamp`/subject/resource) as
    /// the attribute variant, or an `ip_range`/`time_window` constrained policy
    /// reads a null context and is silently dropped — a constrained DENY would
    /// never fire. The delegate is also the single owner of the token ceiling.
    ///
    /// [`check_access_with_attributes`]: Self::check_access_with_attributes
    pub async fn check_access(
        &self,
        request_context: &RequestContext,
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
    ) -> Result<PolicyDecision, AppError> {
        self.check_access_with_attributes(request_context, action, resource_type, resource_id, None)
            .await
    }

    pub fn api_token_scope_allows(
        request_context: &RequestContext,
        action: &Action,
        resource_type: &ResourceType,
        resource_id: Option<&str>,
    ) -> bool {
        if !matches!(
            request_context.auth_method.as_str(),
            "api_token" | "playbook_job_token"
        ) {
            return true;
        }
        request_context.allows_api_token_scope_for_resource(
            action_key(action),
            resource_type.as_str(),
            resource_id,
        )
    }

    /// The canonical token-scope ceiling for one request-scoped decision.
    ///
    /// A PAT or playbook job token may only narrow its owner's RBAC envelope,
    /// so this is the one place that decides whether a request is inside it.
    /// Every request-scoped `check_access*` entry point evaluates it before
    /// resolving policies, which keeps the ceiling on the decision owner
    /// instead of on each caller: a direct caller — secret reveal, MCP REST
    /// precheck, inventory collection access — cannot evaluate past a token's
    /// scopes. `TOKEN_SCOPE_DENIED` reasons are the same vocabulary
    /// `ensure_access` returns to HTTP callers.
    ///
    /// [`check_access_for_actor_in_request`] is deliberately not gated: it
    /// authorizes a playbook run's initiator for resources the issuing job
    /// token is intentionally scoped away from (for example `monitoring`),
    /// bounded instead by the run/target binding.
    ///
    /// [`check_access_for_actor_in_request`]: Self::check_access_for_actor_in_request
    pub(crate) fn token_scope_denial_reason(
        request_context: &RequestContext,
        action: &Action,
        resource_type: &ResourceType,
        resource_id: Option<&str>,
    ) -> Option<&'static str> {
        // The credential-type restriction is the narrower statement, so it is
        // reported first: a job token can never reach a non-inventory resource,
        // whatever scopes it happens to carry.
        if request_context.auth_method == "playbook_job_token"
            && *resource_type != ResourceType::Inventory
        {
            return Some("TOKEN_SCOPE_DENIED:playbook job token is limited to inventory");
        }
        if !Self::api_token_scope_allows(request_context, action, resource_type, resource_id) {
            return Some("TOKEN_SCOPE_DENIED:token scope does not permit this action");
        }
        None
    }

    pub async fn check_access_with_attributes(
        &self,
        request_context: &RequestContext,
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, Value>>,
    ) -> Result<PolicyDecision, AppError> {
        if Self::token_scope_denial_reason(request_context, &action, &resource_type, resource_id)
            .is_some()
        {
            return Ok(PolicyDecision::Deny);
        }
        let principal = match Self::user_principal(request_context)? {
            Some(principal) => principal,
            None => return Ok(PolicyDecision::Deny),
        };
        let policies = self.resolve_policies_for_principal(&principal).await?;
        Self::evaluate_request_policies(
            &policies,
            request_context,
            action,
            resource_type,
            resource_id,
            attributes,
        )
    }

    /// Restrict the dedicated playbook status view to representation-stable policies.
    ///
    /// The caller resolves the policies from live rows: a relevant conditional or
    /// regex policy refuses the view outright, and an allow must be
    /// representation-stable — a qualified `type:id` pattern is not a grant here,
    /// while its qualified deny keeps its veto.
    fn owned_playbook_status_decision(
        policies: &[Policy],
        request_context: &RequestContext,
        resource_id: &str,
    ) -> Result<PolicyDecision, AppError> {
        use crate::access_control::domain::PolicyEffect;

        let actions = [Action::Read, Action::Execute, Action::ExecuteNative];
        let resource_type = ResourceType::PlaybookJobTemplate;
        let mut eligible = Vec::new();
        for policy in policies {
            if !policy.enabled
                || !policy.resource_types.contains(&resource_type)
                || !policy.actions.iter().any(|action| actions.contains(action))
            {
                continue;
            }
            if policy.constraints.is_some() || policy.resources.iter().any(|p| p.starts_with("re:"))
            {
                return Ok(PolicyDecision::Deny);
            }
            let mut policy = policy.clone();
            if policy.effect == PolicyEffect::Allow && !policy.resources.is_empty() {
                policy.resources.retain(|pattern| !pattern.contains(':'));
                if policy.resources.is_empty() {
                    continue;
                }
            }
            eligible.push(policy);
        }
        for action in actions {
            if Self::token_scope_denial_reason(
                request_context,
                &action,
                &resource_type,
                Some(resource_id),
            )
            .is_some()
                || Self::evaluate_request_policies(
                    &eligible,
                    request_context,
                    action,
                    resource_type.clone(),
                    Some(resource_id),
                    None,
                )? != PolicyDecision::Allow
            {
                return Ok(PolicyDecision::Deny);
            }
        }
        Ok(PolicyDecision::Allow)
    }

    /// The status view's template question on one policy snapshot.
    pub fn decide_owned_status_template(
        &self,
        authority: &OwnedStatusAuthority,
        request_context: &RequestContext,
        resource_id: &str,
    ) -> Result<PolicyDecision, AppError> {
        Self::owned_playbook_status_decision(&authority.policies, request_context, resource_id)
    }

    /// One status-view resource question answered at a single instant.
    ///
    /// `time_window` conditions read the context's `timestamp`, so a set of
    /// actions that must hold together is evaluated against ONE context: two
    /// instants could each fall inside a different window and allow the set
    /// although no single instant allows every member. The PAT ceiling stays a
    /// separate per-action, request-derived decision of the caller.
    pub fn decide_owned_status_actions(
        &self,
        authority: &OwnedStatusAuthority,
        request_context: &RequestContext,
        actions: &[Action],
        resource_type: ResourceType,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, Value>>,
    ) -> Result<Vec<(Action, PolicyDecision)>, AppError> {
        let context = Self::build_policy_context(
            request_context,
            &resource_type,
            resource_id,
            attributes.as_ref(),
        )?;
        Ok(actions
            .iter()
            .map(|action| {
                let decision = Self::decide_in_context(
                    &authority.policies,
                    action.clone(),
                    resource_type.clone(),
                    resource_id,
                    &context,
                );
                (action.clone(), decision)
            })
            .collect())
    }

    /// The one decision core both request paths end in.
    fn decide_in_context(
        policies: &[Policy],
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
        context: &Value,
    ) -> PolicyDecision {
        evaluate_policies_with_metadata(policies, action, resource_type, resource_id, context)
            .decision
    }

    pub(super) fn evaluate_request_policies(
        policies: &[Policy],
        request_context: &RequestContext,
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, Value>>,
    ) -> Result<PolicyDecision, AppError> {
        let context = Self::build_policy_context(
            request_context,
            &resource_type,
            resource_id,
            attributes.as_ref(),
        )?;
        Ok(Self::decide_in_context(
            policies,
            action,
            resource_type,
            resource_id,
            &context,
        ))
    }

    pub async fn check_access_with_trace(
        &self,
        request_context: &RequestContext,
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, Value>>,
    ) -> Result<PolicyDecisionMetadata, AppError> {
        if let Some(reason) =
            Self::token_scope_denial_reason(request_context, &action, &resource_type, resource_id)
        {
            return Ok(PolicyDecisionMetadata {
                decision: PolicyDecision::Deny,
                matched_allow: Vec::new(),
                matched_deny: Vec::new(),
                reasons: vec![reason.to_string()],
            });
        }
        let principal = match Self::user_principal(request_context)? {
            Some(principal) => principal,
            None => {
                return Ok(PolicyDecisionMetadata {
                    decision: PolicyDecision::Deny,
                    matched_allow: Vec::new(),
                    matched_deny: Vec::new(),
                    reasons: vec!["missing user context; default deny".to_string()],
                });
            }
        };
        let policies = self.resolve_policies_for_principal(&principal).await?;
        Self::check_access_with_resolved_policies(
            &policies,
            request_context,
            action,
            resource_type,
            resource_id,
            attributes.as_ref(),
        )
    }

    /// Evaluate a resource in an already resolved user-policy snapshot.
    pub fn check_access_with_resolved_policies(
        policies: &[Policy],
        request_context: &RequestContext,
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
        attributes: Option<&HashMap<String, Value>>,
    ) -> Result<PolicyDecisionMetadata, AppError> {
        if let Some(reason) =
            Self::token_scope_denial_reason(request_context, &action, &resource_type, resource_id)
        {
            return Ok(PolicyDecisionMetadata {
                decision: PolicyDecision::Deny,
                matched_allow: Vec::new(),
                matched_deny: Vec::new(),
                reasons: vec![reason.to_string()],
            });
        }
        let context =
            Self::build_policy_context(request_context, &resource_type, resource_id, attributes)?;
        let mut metadata =
            evaluate_policies_with_metadata(policies, action, resource_type, resource_id, &context);
        if metadata.reasons.is_empty() && metadata.decision == PolicyDecision::Deny {
            metadata
                .reasons
                .push("no matching policy; default deny".to_string());
        }
        Ok(metadata)
    }

    /// Principal-aware evaluation core.
    ///
    /// This is the single entry both the user-facing `check_access*` methods and
    /// the playbook service-principal authorizer delegate to. It resolves the
    /// principal's canonical subjects, lists the matching policies, builds the
    /// constraint context, and evaluates with trace metadata.
    ///
    /// Caching is intentionally principal-aware (codex HIGH #6): only
    /// `Principal::User` policy resolution is cached; `Principal::ServicePrincipal`
    /// resolution is always uncached because the SP revoke path lives in the
    /// playbooks context with no access-control cache-invalidation hook.
    pub async fn check_access_for_principal(
        &self,
        principal: &Principal,
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, Value>>,
    ) -> Result<PolicyDecisionMetadata, AppError> {
        let policies = self.resolve_policies_for_principal(principal).await?;
        let context =
            Self::build_principal_context(principal, &resource_type, resource_id, attributes)?;
        let mut metadata = evaluate_policies_with_metadata(
            &policies,
            action,
            resource_type,
            resource_id,
            &context,
        );
        if metadata.reasons.is_empty() && metadata.decision == PolicyDecision::Deny {
            metadata
                .reasons
                .push("no matching policy; default deny".to_string());
        }
        Ok(metadata)
    }

    /// Evaluate a policy decision for an already-resolved actor inside the
    /// CURRENT request's condition scope.
    ///
    /// [`check_access_for_principal`] carries no request IP, so an `ip_range`
    /// condition never matches for a principal resolved outside a user request
    /// (e.g. a playbook job's persisted initiator). This variant keeps that
    /// identity — `principal` is the only subject, never request input — and adds
    /// the request-scoped condition input an interactive request by the same
    /// actor would have: the resolved client IP. Both paths evaluate
    /// `time_window` against the current instant (`Utc::now`).
    ///
    /// [`check_access_for_principal`]: Self::check_access_for_principal
    pub async fn check_access_for_actor_in_request(
        &self,
        principal: &Principal,
        request_context: &RequestContext,
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, Value>>,
    ) -> Result<PolicyDecisionMetadata, AppError> {
        let policies = self.resolve_policies_for_principal(principal).await?;
        let context = Self::build_actor_request_context(
            principal,
            request_context,
            &resource_type,
            resource_id,
            attributes,
        )?;
        let mut metadata = evaluate_policies_with_metadata(
            &policies,
            action,
            resource_type,
            resource_id,
            &context,
        );
        if metadata.reasons.is_empty() && metadata.decision == PolicyDecision::Deny {
            metadata
                .reasons
                .push("no matching policy; default deny".to_string());
        }
        Ok(metadata)
    }

    pub async fn check_secret_visibility(
        &self,
        request_context: &RequestContext,
    ) -> Result<PolicyDecision, AppError> {
        self.check_access(
            request_context,
            Action::Secret,
            ResourceType::SecretVariable,
            None,
        )
        .await
    }

    /// Resolve a principal's effective authorization: the role names it holds
    /// and the type-level capability grid — every `(action, resource_type)` the
    /// principal may perform on at least one object.
    ///
    /// This is the single source the `/auth/me` contract uses to let the SPA gate
    /// navigation and controls by capability instead of rendering everything and
    /// relying on a 403 on fetch. Policies are resolved once (cached for users),
    /// then the `Action::ALL` x `ResourceType::ALL` grid is evaluated in-memory.
    ///
    /// The grid is an any-object capability question, so it uses the domain's
    /// explicit [`evaluate_policies_for_any_object`]: an object-scoped grant is a
    /// capability the UI may enable. It never authorizes a request — request
    /// paths go through [`evaluate_policies_with_metadata`], where an object grain
    /// cannot satisfy a collection check and a scoped DENY keeps its veto.
    pub async fn effective_authorization(
        &self,
        principal: &Principal,
    ) -> Result<EffectiveAuthorization, AppError> {
        let policies = self.resolve_policies_for_principal(principal).await?;

        let roles = match principal {
            Principal::User { id } => self
                .role_repository
                .list_roles_for_user(*id)
                .await?
                .into_iter()
                .map(|role| role.name)
                .collect(),
            Principal::ServicePrincipal(_) => Vec::new(),
        };

        let mut capabilities = Vec::new();
        for action in Action::ALL {
            for resource_type in ResourceType::ALL {
                // An invalid pair is refused by the domain evaluator itself.
                let decision = evaluate_policies_for_any_object(
                    &policies,
                    action.clone(),
                    resource_type.clone(),
                    &Value::Null,
                )
                .decision;
                if decision == PolicyDecision::Allow {
                    capabilities.push(Capability {
                        action: action.clone(),
                        resource_type,
                    });
                }
            }
        }

        Ok(EffectiveAuthorization {
            roles,
            capabilities,
        })
    }

    /// Emit the canonical `kind:uuid` subject grammar for a principal.
    ///
    /// User closure:
    /// 1. `user:{uuid}`.
    /// 2. Direct + persisted group role assignments → `role:{uuid}`. Personal
    ///    API tokens and browser sessions therefore resolve the same user RBAC
    ///    envelope; token scopes can only narrow it.
    /// 3. Persisted group memberships → `group:{group_uuid}`.
    ///
    /// Service-principal closure: exactly `service_principal:{uuid}` — no bare
    /// `"service_principal"` catch-all and no slug form (codex CRIT #1).
    pub async fn resolve_subjects(&self, principal: &Principal) -> Result<Vec<String>, AppError> {
        match principal {
            Principal::User { id } => {
                let roles = self.role_repository.list_roles_for_user(*id).await?;
                let groups = self.user_repository.list_groups_for_user(*id).await?;
                Ok(Self::subject_closure(principal, roles, groups))
            }
            Principal::ServicePrincipal(_) => {
                Ok(Self::subject_closure(principal, Vec::new(), Vec::new()))
            }
        }
    }

    fn subject_closure(
        principal: &Principal,
        roles: Vec<crate::access_control::domain::Role>,
        groups: Vec<crate::access_control::domain::Group>,
    ) -> Vec<String> {
        let mut subjects = match principal {
            Principal::User { id } => vec![format!("user:{id}")],
            Principal::ServicePrincipal(id) => vec![format!("service_principal:{}", id.get())],
        };
        subjects.extend(roles.into_iter().map(|role| format!("role:{}", role.id)));
        subjects.extend(
            groups
                .into_iter()
                .map(|group| format!("group:{}", group.id)),
        );
        subjects.sort();
        subjects.dedup();
        subjects
    }

    /// Resolve the policies that apply to a principal.
    ///
    /// `Principal::User` is cached (namespace `v2`); `Principal::ServicePrincipal`
    /// is always uncached (codex HIGH #6).
    pub async fn resolve_policies_for_principal(
        &self,
        principal: &Principal,
    ) -> Result<Vec<Policy>, AppError> {
        let subjects = self.resolve_subjects(principal).await?;

        let Principal::User { id, .. } = principal else {
            // Service principals: never cached.
            return self.policy_repository.list_for_subjects(&subjects).await;
        };
        let user_id = *id;

        let (generation, user_generation) = self.load_cache_generations(user_id).await?;
        let cache_key = build_policy_cache_key(user_id, &subjects, generation, user_generation);

        if let Some(cache_policies) = self.get_cached_policies(&cache_key).await? {
            return Ok(cache_policies);
        }

        let policies = self.policy_repository.list_for_subjects(&subjects).await?;
        let _ = self.set_cached_policies(&cache_key, &policies).await;
        Ok(policies)
    }

    /// Resolve the effective policy set for the request's user principal, or an
    /// empty set when there is no user id (callers MUST treat empty as default
    /// deny). Exposed so composite gates — e.g. the playbook C3 secret-use gate —
    /// can resolve policies ONCE and drive a pure per-resource decision core off
    /// them, instead of issuing one `check_access*` round-trip per candidate.
    pub async fn resolve_policies_for_request(
        &self,
        request_context: &RequestContext,
    ) -> Result<Vec<Policy>, AppError> {
        match Self::user_principal(request_context)? {
            Some(principal) => self.resolve_policies_for_principal(&principal).await,
            None => Ok(Vec::new()),
        }
    }

    /// Build the constraint-evaluation context for a request, so pure decision
    /// cores evaluate policy constraints with the SAME `ip`/`timestamp`/subject
    /// context the internal `check_access*` methods use.
    pub fn constraint_context_for_request(
        &self,
        request_context: &RequestContext,
        resource_type: ResourceType,
        resource_id: Option<&str>,
    ) -> Result<Value, AppError> {
        Self::build_policy_context(request_context, &resource_type, resource_id, None)
    }

    /// Build the constraint-evaluation context for a principal, so pure decision
    /// cores evaluate policy constraints with the SAME context the internal
    /// `check_access_for_principal` uses.
    ///
    /// Mirrors `check_access_for_principal`: the service-principal path has no
    /// `ip`/correlation/OIDC context, so an IP- or request-scoped constraint
    /// never matches for an SP — fail-closed for an Allow.
    pub fn constraint_context_for_principal(
        &self,
        principal: &Principal,
        resource_type: ResourceType,
        resource_id: Option<&str>,
    ) -> Result<Value, AppError> {
        self.constraint_context_for_principal_with_attributes(
            principal,
            resource_type,
            resource_id,
            None,
        )
    }

    pub fn constraint_context_for_principal_with_attributes(
        &self,
        principal: &Principal,
        resource_type: ResourceType,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, Value>>,
    ) -> Result<Value, AppError> {
        Self::build_principal_context(principal, &resource_type, resource_id, attributes)
    }

    /// Use one authorization instant after the caller has acquired its locks.
    pub fn constraint_context_for_principal_at(
        &self,
        principal: &Principal,
        resource_type: ResourceType,
        resource_id: Option<&str>,
        at: DateTime<Utc>,
    ) -> Result<Value, AppError> {
        Self::build_principal_context_at(principal, &resource_type, resource_id, None, at)
    }

    /// Build the constraint-evaluation context for an already-resolved actor
    /// with the CURRENT request's condition inputs.
    ///
    /// Companion to [`check_access_for_actor_in_request`]: pure decision cores
    /// (e.g. the connection-target visibility compiler) evaluate the same
    /// `ip`/`timestamp` conditions the request-scoped `check_access*` path does,
    /// while the subject remains the resolved actor rather than a possibly
    /// absent request user.
    ///
    /// [`check_access_for_actor_in_request`]: Self::check_access_for_actor_in_request
    pub fn constraint_context_for_actor_in_request(
        &self,
        principal: &Principal,
        request_context: &RequestContext,
        resource_type: ResourceType,
        resource_id: Option<&str>,
    ) -> Result<Value, AppError> {
        Self::build_actor_request_context(
            principal,
            request_context,
            &resource_type,
            resource_id,
            None,
        )
    }

    fn parse_user_id(request_context: &RequestContext) -> Result<Option<Uuid>, AppError> {
        Ok(request_context.user_id)
    }

    /// Build a `Principal::User` from the request context, or `None` when there
    /// is no user id (which the callers map to a default deny).
    fn user_principal(request_context: &RequestContext) -> Result<Option<Principal>, AppError> {
        Ok(Self::parse_user_id(request_context)?.map(Principal::user))
    }

    /// Build the constraint-evaluation context for a principal.
    ///
    /// Constraints only read `ip`, `timestamp`, and `attributes`
    /// (see `domain/conditions.rs`); `subject`/`auth_method`/`resource` blocks are
    /// trace metadata. The SP path has no IP/correlation/OIDC context, so only the
    /// keys that change a decision are populated identically for both principals.
    fn build_principal_context(
        principal: &Principal,
        resource_type: &ResourceType,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, Value>>,
    ) -> Result<Value, AppError> {
        Self::build_principal_context_at(
            principal,
            resource_type,
            resource_id,
            attributes,
            Utc::now(),
        )
    }

    fn build_principal_context_at(
        principal: &Principal,
        resource_type: &ResourceType,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, Value>>,
        at: DateTime<Utc>,
    ) -> Result<Value, AppError> {
        let mut context = Map::new();
        let mut subject = Map::new();
        let mut resource = Map::new();
        let mut merged_attributes = Map::new();

        let auth_method = match principal {
            Principal::User { id } => {
                let user_id = id.to_string();
                subject.insert("kind".to_string(), Value::String("user".to_string()));
                subject.insert("id".to_string(), Value::String(user_id.clone()));
                merged_attributes
                    .entry("subject_id".to_string())
                    .or_insert(Value::String(user_id));
                "user"
            }
            Principal::ServicePrincipal(sp_id) => {
                subject.insert(
                    "kind".to_string(),
                    Value::String("service_principal".to_string()),
                );
                subject.insert("id".to_string(), Value::String(sp_id.get().to_string()));
                merged_attributes
                    .entry("subject_id".to_string())
                    .or_insert(Value::String(sp_id.get().to_string()));
                "service_principal"
            }
        };

        context.insert(
            "auth_method".to_string(),
            Value::String(auth_method.to_string()),
        );
        context.insert("timestamp".to_string(), Value::String(at.to_rfc3339()));

        resource.insert(
            "type".to_string(),
            Value::String(resource_type.as_str().to_string()),
        );
        merged_attributes
            .entry("resource_type".to_string())
            .or_insert(Value::String(resource_type.as_str().to_string()));

        if let Some(resource_id) = resource_id {
            resource.insert("id".to_string(), Value::String(resource_id.to_string()));
            merged_attributes
                .entry("resource_id".to_string())
                .or_insert(Value::String(resource_id.to_string()));
        }

        if let Some(attributes) = attributes {
            let mut resource_attributes = Map::new();
            for (key, value) in attributes {
                resource_attributes.insert(key.clone(), value.clone());
                merged_attributes.entry(key).or_insert(value);
            }
            resource.insert("attributes".to_string(), Value::Object(resource_attributes));
        }

        context.insert("subject".to_string(), Value::Object(subject));
        context.insert("resource".to_string(), Value::Object(resource));
        if !merged_attributes.is_empty() {
            context.insert("attributes".to_string(), Value::Object(merged_attributes));
        }

        Ok(Value::Object(context))
    }

    fn build_policy_context(
        request_context: &RequestContext,
        resource_type: &ResourceType,
        resource_id: Option<&str>,
        attributes: Option<&HashMap<String, Value>>,
    ) -> Result<Value, AppError> {
        let mut context = Map::new();
        let mut subject = Map::new();
        let mut resource = Map::new();
        let mut merged_attributes = Map::new();

        if let Some(ip) = &request_context.request_ip {
            context.insert("ip".to_string(), Value::String(ip.clone()));
        }

        if let Some(user_id) = &request_context.user_id {
            let user_id = user_id.to_string();
            context.insert("user_id".to_string(), Value::String(user_id.clone()));
            subject.insert("id".to_string(), Value::String(user_id.clone()));
            merged_attributes
                .entry("subject_id".to_string())
                .or_insert(Value::String(user_id));
        }

        context.insert(
            "auth_method".to_string(),
            Value::String(request_context.auth_method.clone()),
        );
        context.insert(
            "correlation_id".to_string(),
            Value::String(request_context.correlation_id.clone()),
        );

        context.insert(
            "timestamp".to_string(),
            Value::String(Utc::now().to_rfc3339()),
        );

        resource.insert(
            "type".to_string(),
            Value::String(resource_type.as_str().to_string()),
        );
        merged_attributes
            .entry("resource_type".to_string())
            .or_insert(Value::String(resource_type.as_str().to_string()));

        if let Some(resource_id) = resource_id {
            resource.insert("id".to_string(), Value::String(resource_id.to_string()));
            merged_attributes
                .entry("resource_id".to_string())
                .or_insert(Value::String(resource_id.to_string()));
        }

        if let Some(attributes) = attributes {
            let mut resource_attributes = Map::new();
            for (key, value) in attributes {
                resource_attributes.insert(key.clone(), value.clone());
                merged_attributes
                    .entry(key.clone())
                    .or_insert(value.clone());
            }
            resource.insert("attributes".to_string(), Value::Object(resource_attributes));
        }

        if !subject.is_empty() {
            context.insert("subject".to_string(), Value::Object(subject));
        }

        if !resource.is_empty() {
            context.insert("resource".to_string(), Value::Object(resource));
        }

        if !merged_attributes.is_empty() {
            context.insert("attributes".to_string(), Value::Object(merged_attributes));
        }

        Ok(Value::Object(context))
    }

    /// The condition context for an actor evaluated inside a request: the
    /// principal context supplies the actor subject, evaluation timestamp,
    /// resource and attributes, while the request projection contributes the one
    /// request-scoped condition input — the resolved client IP.
    ///
    /// Built from the two canonical projections (`build_principal_context` /
    /// `build_policy_context`) rather than hand-assembled, so a job token's
    /// persisted actor gets exactly the conditions its own interactive request
    /// would. A missing request IP stays missing, matching that interactive
    /// request; callers must propagate a build error as a denial instead of
    /// compiling with an empty context, which would silently drop a conditional
    /// DENY.
    fn build_actor_request_context(
        principal: &Principal,
        request_context: &RequestContext,
        resource_type: &ResourceType,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, Value>>,
    ) -> Result<Value, AppError> {
        let Value::Object(mut context) =
            Self::build_principal_context(principal, resource_type, resource_id, attributes)?
        else {
            return Err(AppError::Internal(
                "actor policy context is not an object".to_string(),
            ));
        };
        let request_projection =
            Self::build_policy_context(request_context, resource_type, resource_id, None)?;
        if let Some(ip) = request_projection.get("ip") {
            context.insert("ip".to_string(), ip.clone());
        }
        Ok(Value::Object(context))
    }

    async fn get_cached_policies(&self, cache_key: &str) -> Result<Option<Vec<Policy>>, AppError> {
        let Some(cache) = &self.policy_cache else {
            return Ok(None);
        };
        let started_at = Instant::now();
        let cached = {
            let mut conn = cache.clone();
            cache::get(&mut conn, cache_key).await?
        };
        match cached {
            Some(raw) => match serde_json::from_str(&raw) {
                Ok(policies) => {
                    metrics::record_cache_operation(
                        POLICY_CACHE_METRIC_NAME,
                        "get",
                        "hit",
                        started_at.elapsed().as_secs_f64(),
                    );
                    Ok(Some(policies))
                }
                Err(_) => {
                    let mut conn = cache.clone();
                    let _ = cache::delete(&mut conn, cache_key).await;
                    metrics::record_cache_operation(
                        POLICY_CACHE_METRIC_NAME,
                        "get",
                        "error",
                        started_at.elapsed().as_secs_f64(),
                    );
                    Ok(None)
                }
            },
            None => {
                metrics::record_cache_operation(
                    POLICY_CACHE_METRIC_NAME,
                    "get",
                    "miss",
                    started_at.elapsed().as_secs_f64(),
                );
                Ok(None)
            }
        }
    }

    async fn set_cached_policies(
        &self,
        cache_key: &str,
        policies: &[Policy],
    ) -> Result<(), AppError> {
        let Some(cache) = &self.policy_cache else {
            return Ok(());
        };
        let started_at = Instant::now();
        let raw = serde_json::to_string(policies)
            .map_err(|e| AppError::Validation(format!("Invalid cache payload: {}", e)))?;
        let result = {
            let mut conn = cache.clone();
            cache::set(
                &mut conn,
                cache_key,
                &raw,
                Some(self.policy_cache_ttl_seconds),
            )
            .await
        };
        metrics::record_cache_operation(
            POLICY_CACHE_METRIC_NAME,
            "set",
            if result.is_ok() { "ok" } else { "error" },
            started_at.elapsed().as_secs_f64(),
        );
        result
    }

    async fn load_cache_generations(&self, user_id: Uuid) -> Result<(u64, u64), AppError> {
        let Some(cache) = &self.policy_cache else {
            return Ok((0, 0));
        };
        let mut conn = cache.clone();
        load_policy_cache_generations(&mut conn, user_id).await
    }
}

fn action_key(action: &Action) -> &'static str {
    action.as_str()
}

/// Freeze the effective policy set until the caller's write transaction ends.
/// Row locks alone would not exclude a newly inserted deny or role assignment.
pub async fn lock_policy_inputs_on_connection(
    connection: &mut sqlx::PgConnection,
) -> Result<(), AppError> {
    sqlx::query(
        "LOCK TABLE identity_group, identity_group_membership, rbac_role, \
         rbac_role_assignment, rbac_policy IN SHARE MODE NOWAIT",
    )
    .execute(connection)
    .await
    .map_err(crate::errors::classify_sqlx_nowait_error)?;
    Ok(())
}

impl AccessControlService<SqlxUserRepository, SqlxRoleRepository, SqlxPolicyRepository> {
    /// Read policies without a cache; the caller must validate principal liveness.
    pub async fn resolve_policies_for_principal_on_connection(
        &self,
        connection: &mut sqlx::PgConnection,
        principal: &Principal,
    ) -> Result<Vec<Policy>, AppError> {
        let (roles, groups) = match principal {
            Principal::User { id } => (
                SqlxRoleRepository::list_roles_for_user_on_executor(&mut *connection, *id).await?,
                SqlxUserRepository::list_groups_for_user_on_executor(&mut *connection, *id).await?,
            ),
            Principal::ServicePrincipal(_) => (Vec::new(), Vec::new()),
        };
        let subjects = Self::subject_closure(principal, roles, groups);
        SqlxPolicyRepository::list_for_subjects_on_executor(&mut *connection, &subjects).await
    }

    /// Re-resolve subjects and policies on the caller's locked transaction.
    /// Cached policies cannot establish authority after waiting for its lock.
    pub async fn check_access_with_attributes_on_connection(
        &self,
        connection: &mut sqlx::PgConnection,
        request_context: &RequestContext,
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, Value>>,
    ) -> Result<PolicyDecision, AppError> {
        if Self::token_scope_denial_reason(request_context, &action, &resource_type, resource_id)
            .is_some()
        {
            return Ok(PolicyDecision::Deny);
        }
        let Some(policies) = self
            .load_current_request_policies(connection, request_context)
            .await?
        else {
            return Ok(PolicyDecision::Deny);
        };
        Self::evaluate_request_policies(
            &policies,
            request_context,
            action,
            resource_type,
            resource_id,
            attributes,
        )
    }

    /// Read the status view's live authority into one snapshot.
    ///
    /// The caller opens the repeatable-read read-only transaction, so the user's
    /// liveness, subject closure and policies all come from one database state:
    /// a cached allow must not answer a status read, and a policy written between
    /// two reads must not be mixed into one decision. A request without a user
    /// principal yields no snapshot, which every question then denies.
    pub async fn load_owned_status_authority(
        &self,
        connection: &mut sqlx::PgConnection,
        request_context: &RequestContext,
    ) -> Result<Option<OwnedStatusAuthority>, AppError> {
        Ok(self
            .load_current_request_policies(connection, request_context)
            .await?
            .map(|policies| OwnedStatusAuthority { policies }))
    }

    /// Re-read the user, subject closure and policies without Redis in the
    /// caller's transaction. The caller owns session/PAT validity checks.
    pub async fn load_current_request_policies(
        &self,
        connection: &mut sqlx::PgConnection,
        request_context: &RequestContext,
    ) -> Result<Option<Vec<Policy>>, AppError> {
        let Some(principal) = Self::user_principal(request_context)? else {
            return Ok(None);
        };
        let Principal::User { id } = &principal else {
            return Ok(None);
        };
        // Request authentication preceded this read. Account activity must still
        // hold for every user principal, including session and OIDC.
        let user = SqlxUserRepository::get_by_id_on_executor(&mut *connection, *id).await?;
        if !user.is_some_and(|user| user.is_active()) {
            return Err(AppError::Auth(
                if request_context.auth_method == "api_token" {
                    "TOKEN_INVALID"
                } else {
                    "Authentication required"
                }
                .to_string(),
            ));
        }
        let policies = self
            .resolve_policies_for_principal_on_connection(connection, &principal)
            .await?;
        Ok(Some(policies))
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use uuid::Uuid;

    use super::*;
    use crate::access_control::domain::{Group, PolicyEffect, Role, User};
    use crate::access_control::infrastructure::persistence::{
        NamedListFilter, PolicyFilter, PolicyRepository, RoleRepository, UserListFilter,
        UserRepository,
    };
    use crate::shared::pagination::PageResult;
    use crate::shared::request_context::{ApiTokenScopeContext, RequestAuth};

    /// Returns a typed error for a stub method these tests never exercise.
    ///
    /// Returning an explicit error (rather than an `unimplemented` macro call)
    /// keeps an accidental call a visible test failure without a panic, and
    /// keeps the stubs free of the matching lint suppression.
    fn stub_unimplemented<T>(stub: &'static str, method: &'static str) -> Result<T, AppError> {
        Err(AppError::Internal(format!(
            "{stub}::{method} is not implemented in this test stub; a call is a test bug"
        )))
    }

    #[test]
    fn stub_unimplemented_returns_typed_error_naming_the_stub_and_method() {
        let error = stub_unimplemented::<()>("StubX", "method_y")
            .expect_err("a stub method must return an error");
        match error {
            AppError::Internal(message) => {
                assert!(message.contains("StubX"), "stub name missing: {message}");
                assert!(
                    message.contains("method_y"),
                    "method name missing: {message}"
                );
            }
            other => panic!("expected AppError::Internal, got {other:?}"),
        }
    }

    // --- Filtering stub repositories ---
    //
    // The DB does the subject/claim filtering in production (`subjects ?|` for
    // policies, `external_id = ANY($1)` for groups, the claim self-join for
    // roles). `evaluate_policies_with_metadata` does NOT filter by subject, so
    // these stubs MUST filter on their argument or the security tests below
    // (`sp_isolation`, `oidc_normalization_parity`) become vacuous.

    struct StubUserRepo {
        /// All `identity_group` rows the repo knows about for OIDC claim mapping.
        groups: Vec<Group>,
        /// Durable user memberships returned for every test user.
        persisted_groups: Vec<Group>,
    }

    impl StubUserRepo {
        fn new() -> Self {
            Self {
                groups: Vec::new(),
                persisted_groups: Vec::new(),
            }
        }

        fn with_groups(mut self, groups: Vec<Group>) -> Self {
            self.groups = groups;
            self
        }

        fn with_persisted_groups(mut self, groups: Vec<Group>) -> Self {
            self.persisted_groups = groups;
            self
        }
    }

    #[async_trait]
    impl UserRepository for StubUserRepo {
        async fn get_by_id(&self, _user_id: Uuid) -> Result<Option<User>, AppError> {
            Ok(None)
        }

        async fn get_by_username_or_email(
            &self,
            _identifier: &str,
        ) -> Result<Option<User>, AppError> {
            stub_unimplemented("StubUserRepo", "get_by_username_or_email")
        }

        async fn get_by_external_id(&self, _external_id: &str) -> Result<Option<User>, AppError> {
            stub_unimplemented("StubUserRepo", "get_by_external_id")
        }

        async fn list_users(&self) -> Result<Vec<User>, AppError> {
            stub_unimplemented("StubUserRepo", "list_users")
        }

        async fn list_users_page(
            &self,
            _filter: UserListFilter,
            _limit: u32,
            _offset: u32,
        ) -> Result<PageResult<User>, AppError> {
            stub_unimplemented("StubUserRepo", "list_users_page")
        }

        async fn create_user(&self, _user: User) -> Result<User, AppError> {
            stub_unimplemented("StubUserRepo", "create_user")
        }

        async fn update_user(&self, _user: User) -> Result<User, AppError> {
            stub_unimplemented("StubUserRepo", "update_user")
        }

        async fn delete_user(&self, _user_id: Uuid) -> Result<bool, AppError> {
            stub_unimplemented("StubUserRepo", "delete_user")
        }

        async fn list_groups_by_external_ids(
            &self,
            external_ids: &[String],
        ) -> Result<Vec<Group>, AppError> {
            Ok(self
                .groups
                .iter()
                .filter(|group| {
                    group
                        .external_id
                        .as_deref()
                        .is_some_and(|external_id| external_ids.iter().any(|id| id == external_id))
                })
                .cloned()
                .collect())
        }

        async fn list_groups_for_user(&self, _user_id: Uuid) -> Result<Vec<Group>, AppError> {
            Ok(self.persisted_groups.clone())
        }

        async fn sync_oidc_group_memberships(
            &self,
            _user_id: Uuid,
            _oidc_group_ids: &[String],
        ) -> Result<(), AppError> {
            Ok(())
        }
    }

    /// Returns the effective role set for a user: direct roles plus roles from
    /// persisted group memberships. Current OIDC claims do not grant roles.
    struct StubRoleRepo {
        effective_roles: Vec<Role>,
    }

    impl StubRoleRepo {
        fn new() -> Self {
            Self {
                effective_roles: Vec::new(),
            }
        }

        fn with_direct_roles(mut self, roles: Vec<Role>) -> Self {
            self.effective_roles = roles;
            self
        }
    }

    #[async_trait]
    impl RoleRepository for StubRoleRepo {
        async fn list_roles_for_user(&self, _user_id: Uuid) -> Result<Vec<Role>, AppError> {
            let mut roles = self.effective_roles.clone();
            roles.sort_by_key(|left| left.id);
            roles.dedup_by_key(|role| role.id);
            Ok(roles)
        }

        async fn get_by_id(&self, _role_id: Uuid) -> Result<Option<Role>, AppError> {
            stub_unimplemented("StubRoleRepo", "get_by_id")
        }

        async fn list_roles(&self) -> Result<Vec<Role>, AppError> {
            stub_unimplemented("StubRoleRepo", "list_roles")
        }

        async fn list_roles_page(
            &self,
            _filter: NamedListFilter,
            _limit: u32,
            _offset: u32,
        ) -> Result<PageResult<Role>, AppError> {
            stub_unimplemented("StubRoleRepo", "list_roles_page")
        }

        async fn create_role(&self, _role: Role) -> Result<Role, AppError> {
            stub_unimplemented("StubRoleRepo", "create_role")
        }

        async fn update_role(&self, _role: Role) -> Result<Role, AppError> {
            stub_unimplemented("StubRoleRepo", "update_role")
        }

        async fn delete_role(&self, _role_id: Uuid) -> Result<bool, AppError> {
            stub_unimplemented("StubRoleRepo", "delete_role")
        }
    }

    /// Returns the configured policies whose `subjects` intersect the resolved
    /// subject set — mirrors the `subjects ?| $1` GIN match. This is what makes
    /// `sp_isolation` real: SP B's subjects never intersect SP A's policy.
    struct StubPolicyRepo {
        policies: Vec<Policy>,
    }

    impl StubPolicyRepo {
        fn new() -> Self {
            Self {
                policies: Vec::new(),
            }
        }

        fn with_policies(policies: Vec<Policy>) -> Self {
            Self { policies }
        }
    }

    #[async_trait]
    impl PolicyRepository for StubPolicyRepo {
        async fn list_policies(&self, _filter: PolicyFilter) -> Result<Vec<Policy>, AppError> {
            stub_unimplemented("StubPolicyRepo", "list_policies")
        }

        async fn list_policies_page(
            &self,
            _filter: PolicyFilter,
            _limit: u32,
            _offset: u32,
        ) -> Result<PageResult<Policy>, AppError> {
            stub_unimplemented("StubPolicyRepo", "list_policies_page")
        }

        async fn get_policy(&self, _policy_id: Uuid) -> Result<Option<Policy>, AppError> {
            stub_unimplemented("StubPolicyRepo", "get_policy")
        }

        async fn create_policy(&self, _policy: Policy) -> Result<Policy, AppError> {
            stub_unimplemented("StubPolicyRepo", "create_policy")
        }

        async fn update_policy(&self, _policy: Policy) -> Result<Policy, AppError> {
            stub_unimplemented("StubPolicyRepo", "update_policy")
        }

        async fn delete_policy(&self, _policy_id: Uuid) -> Result<(), AppError> {
            stub_unimplemented("StubPolicyRepo", "delete_policy")
        }

        async fn set_policy_enabled(
            &self,
            _policy_id: Uuid,
            _enabled: bool,
        ) -> Result<Policy, AppError> {
            stub_unimplemented("StubPolicyRepo", "set_policy_enabled")
        }

        async fn list_for_subjects(&self, subjects: &[String]) -> Result<Vec<Policy>, AppError> {
            Ok(self
                .policies
                .iter()
                .filter(|policy| {
                    policy
                        .subjects
                        .iter()
                        .any(|subject| subjects.iter().any(|requested| requested == subject))
                })
                .cloned()
                .collect())
        }
    }

    fn make_group(name: &str, external_id: Option<&str>) -> Group {
        Group {
            id: Uuid::now_v7(),
            name: name.to_string(),
            external_id: external_id.map(str::to_string),
        }
    }

    fn make_role(name: &str) -> Role {
        Role {
            id: Uuid::now_v7(),
            name: name.to_string(),
            description: None,
        }
    }

    /// A policy that matches `Read` on `ConnectionTarget` for the given subjects.
    fn policy_for(effect: PolicyEffect, subjects: Vec<String>) -> Policy {
        Policy {
            id: Uuid::now_v7(),
            name: "test-policy".to_string(),
            description: None,
            effect,
            actions: vec![Action::Read],
            resource_types: vec![ResourceType::ConnectionTarget],
            constraints: None,
            subjects,
            resources: Vec::new(),
            enabled: true,
        }
    }

    fn service(
        user_repo: StubUserRepo,
        role_repo: StubRoleRepo,
        policy_repo: StubPolicyRepo,
    ) -> AccessControlService<StubUserRepo, StubRoleRepo, StubPolicyRepo> {
        AccessControlService::new(user_repo, role_repo, policy_repo)
    }

    /// A policy granting `action × resource_type` to the given subjects.
    fn policy_granting(
        action: Action,
        resource_type: ResourceType,
        subjects: Vec<String>,
    ) -> Policy {
        Policy {
            id: Uuid::now_v7(),
            name: "test-grant".to_string(),
            description: None,
            effect: PolicyEffect::Allow,
            actions: vec![action],
            resource_types: vec![resource_type],
            constraints: None,
            subjects,
            resources: Vec::new(),
            enabled: true,
        }
    }

    fn session_context(user_id: Uuid) -> RequestContext {
        RequestContext::new(
            Some(user_id),
            "session".to_string(),
            None,
            Uuid::now_v7().to_string(),
            RequestAuth::default(),
        )
    }

    /// A PAT request context carrying exactly the given
    /// `(action, resource_type, resource_pattern)` scopes.
    fn api_token_context(user_id: Uuid, scopes: &[(&str, &str, &str)]) -> RequestContext {
        RequestContext::new(
            Some(user_id),
            "api_token".to_string(),
            None,
            Uuid::now_v7().to_string(),
            RequestAuth {
                api_token_scopes: scopes
                    .iter()
                    .map(
                        |(action, resource_type, resource_pattern)| ApiTokenScopeContext {
                            action: (*action).to_string(),
                            resource_type: (*resource_type).to_string(),
                            resource_pattern: (*resource_pattern).to_string(),
                        },
                    )
                    .collect(),
                ..RequestAuth::default()
            },
        )
    }

    #[test]
    fn owned_status_answers_both_target_actions_from_one_snapshot() {
        let user_id = Uuid::new_v4();
        let target_id = Uuid::new_v4();
        let resource = format!("connection_target:{target_id}");
        let subject = vec![format!("user:{user_id}")];
        let service = service(
            StubUserRepo::new(),
            StubRoleRepo::new(),
            StubPolicyRepo::new(),
        );
        let context = api_token_context(
            user_id,
            &[
                ("connect", "connection_target", &resource),
                ("delegate_credentials", "connection_target", &resource),
            ],
        );
        let decide = |authority: &OwnedStatusAuthority| {
            service
                .decide_owned_status_actions(
                    authority,
                    &context,
                    &[Action::Connect, Action::DelegateCredentials],
                    ResourceType::ConnectionTarget,
                    Some(&resource),
                    None,
                )
                .unwrap()
        };
        // A snapshot holding only `connect` can never answer the pair: the two
        // actions are read from one policy set, not from two database states.
        let mut connect_only = policy_granting(
            Action::Connect,
            ResourceType::ConnectionTarget,
            subject.clone(),
        );
        connect_only.resources = vec![resource.clone()];
        let half = decide(&OwnedStatusAuthority::from_policies(vec![connect_only]));
        assert_eq!(half.len(), 2);
        assert_eq!(half[0].1, PolicyDecision::Allow);
        assert_eq!(half[1].1, PolicyDecision::Deny);
        // Only a snapshot that holds both grants allows both actions.
        let mut both = policy_granting(Action::Connect, ResourceType::ConnectionTarget, subject);
        both.actions = vec![Action::Connect, Action::DelegateCredentials];
        both.resources = vec![resource.clone()];
        let full = decide(&OwnedStatusAuthority::from_policies(vec![both]));
        assert_eq!(full[0].1, PolicyDecision::Allow);
        assert_eq!(full[1].1, PolicyDecision::Allow);
    }

    #[tokio::test]
    async fn prefixed_template_pat_and_explicit_deny_use_real_access_control() {
        let user_id = Uuid::new_v4();
        let id = Uuid::new_v4();
        let resource = format!("playbook_job_template:{id}");
        let subject = vec![format!("user:{user_id}")];
        let mut allow = policy_granting(
            Action::Read,
            ResourceType::PlaybookJobTemplate,
            subject.clone(),
        );
        allow.actions = vec![Action::Read, Action::Execute, Action::ExecuteNative];
        allow.resources = vec![id.to_string()];
        let pat = api_token_context(
            user_id,
            &[
                ("read", "playbook_job_template", &resource),
                ("execute", "playbook_job_template", &resource),
                ("execute_native", "playbook_job_template", &resource),
            ],
        );
        let allowed = service(
            StubUserRepo::new(),
            StubRoleRepo::new(),
            StubPolicyRepo::with_policies(vec![allow.clone()]),
        );
        for action in [Action::Read, Action::Execute, Action::ExecuteNative] {
            assert_eq!(
                allowed
                    .check_access(
                        &pat,
                        action,
                        ResourceType::PlaybookJobTemplate,
                        Some(&resource)
                    )
                    .await
                    .unwrap(),
                PolicyDecision::Allow
            );
        }
        let mut deny = policy_granting(
            Action::ExecuteNative,
            ResourceType::PlaybookJobTemplate,
            subject,
        );
        deny.effect = PolicyEffect::Deny;
        deny.resources = vec![resource.clone()];
        let revoked = service(
            StubUserRepo::new(),
            StubRoleRepo::new(),
            StubPolicyRepo::with_policies(vec![allow, deny]),
        );
        assert_eq!(
            revoked
                .check_access(
                    &pat,
                    Action::ExecuteNative,
                    ResourceType::PlaybookJobTemplate,
                    Some(&resource)
                )
                .await
                .unwrap(),
            PolicyDecision::Deny
        );
        assert_eq!(
            revoked
                .check_access(
                    &pat,
                    Action::Read,
                    ResourceType::PlaybookJobTemplate,
                    Some(&resource)
                )
                .await
                .unwrap(),
            PolicyDecision::Allow
        );
    }

    // --- resolve_subjects: canonical `kind:uuid` grammar ---

    #[tokio::test]
    async fn resolve_subjects_user() {
        let user_id = Uuid::now_v7();
        let role = make_role("admin");
        let role_id = role.id;

        let svc = service(
            StubUserRepo::new(),
            StubRoleRepo::new().with_direct_roles(vec![role]),
            StubPolicyRepo::new(),
        );

        let subjects = svc
            .resolve_subjects(&Principal::user(user_id))
            .await
            .expect("resolve_subjects should succeed");

        assert!(
            subjects.contains(&format!("user:{user_id}")),
            "must emit canonical user subject; got {subjects:?}"
        );
        assert!(
            subjects.contains(&format!("role:{role_id}")),
            "must emit role:{{uuid}} for a direct assignment; got {subjects:?}"
        );
        // No bare names leak into the canonical grammar.
        assert!(
            !subjects.iter().any(|subject| subject == "admin"),
            "must not emit bare role name; got {subjects:?}"
        );
    }

    #[tokio::test]
    async fn resolve_subjects_persisted_group_membership() {
        // A persisted membership resolves to group:{uuid}; role resolution is
        // likewise based on the repository's effective user roles, not on the
        // request's transient OIDC claims.
        let user_id = Uuid::now_v7();
        let group = make_group("admins", Some("/piping-admin"));
        let group_id = group.id;
        let role = make_role("admin");
        let role_id = role.id;

        let svc = service(
            StubUserRepo::new()
                .with_groups(vec![group.clone()])
                .with_persisted_groups(vec![group]),
            StubRoleRepo::new().with_direct_roles(vec![role]),
            StubPolicyRepo::new(),
        );

        let subjects = svc
            .resolve_subjects(&Principal::user(user_id))
            .await
            .expect("resolve_subjects should succeed");

        assert!(
            subjects.contains(&format!("group:{group_id}")),
            "persisted membership must emit group:{{uuid}}; got {subjects:?}"
        );
        assert!(
            subjects.contains(&format!("role:{role_id}")),
            "effective group role must emit role:{{uuid}}; got {subjects:?}"
        );
    }

    #[tokio::test]
    async fn resolve_subjects_service_principal() {
        // Exactly `service_principal:{uuid}` — no bare catch-all, no slug.
        let sp_id = Uuid::now_v7();

        let svc = service(
            StubUserRepo::new(),
            StubRoleRepo::new(),
            StubPolicyRepo::new(),
        );

        let subjects = svc
            .resolve_subjects(&Principal::service_principal(sp_id))
            .await
            .expect("resolve_subjects should succeed");

        assert_eq!(
            subjects,
            vec![format!("service_principal:{sp_id}")],
            "SP must resolve to exactly its uuid subject; got {subjects:?}"
        );
        assert!(
            !subjects
                .iter()
                .any(|subject| subject == "service_principal"),
            "the bare catch-all subject must never be emitted; got {subjects:?}"
        );
        // No slug form: the only subject is the uuid one asserted above.
        assert!(
            subjects
                .iter()
                .all(|subject| subject == &format!("service_principal:{sp_id}")),
            "no slug-form service principal subject may be emitted; got {subjects:?}"
        );
    }

    #[tokio::test]
    async fn session_and_api_token_share_persisted_group_subject_policy() {
        let user_id = Uuid::now_v7();
        let group = make_group("admins", Some("/piping-admin"));
        let group_id = group.id;
        let policy = policy_for(PolicyEffect::Allow, vec![format!("group:{group_id}")]);

        let svc = service(
            StubUserRepo::new().with_persisted_groups(vec![group]),
            StubRoleRepo::new(),
            StubPolicyRepo::with_policies(vec![policy]),
        );

        let session_ctx = RequestContext::new(
            Some(user_id),
            "oidc".to_string(),
            None,
            Uuid::now_v7().to_string(),
            crate::shared::request_context::RequestAuth {
                oidc_groups: vec!["/claim-no-longer-authorizes".to_string()],
                ..crate::shared::request_context::RequestAuth::default()
            },
        );
        let api_token_ctx = RequestContext::new(
            Some(user_id),
            "api_token".to_string(),
            None,
            Uuid::now_v7().to_string(),
            crate::shared::request_context::RequestAuth {
                api_token_scopes: vec![crate::shared::request_context::ApiTokenScopeContext {
                    action: "read".to_string(),
                    resource_type: "connection_target".to_string(),
                    resource_pattern: "*".to_string(),
                }],
                ..crate::shared::request_context::RequestAuth::default()
            },
        );

        assert_eq!(
            svc.check_access(
                &session_ctx,
                Action::Read,
                ResourceType::ConnectionTarget,
                None
            )
            .await
            .expect("session check_access should succeed"),
            PolicyDecision::Allow
        );
        assert_eq!(
            svc.check_access(
                &api_token_ctx,
                Action::Read,
                ResourceType::ConnectionTarget,
                None
            )
            .await
            .expect("api token check_access should succeed"),
            PolicyDecision::Allow
        );
        assert!(
            AccessControlService::<StubUserRepo, StubRoleRepo, StubPolicyRepo>::api_token_scope_allows(
                &api_token_ctx,
                &Action::Read,
                &ResourceType::ConnectionTarget,
                None,
            ),
            "PAT scope must permit the RBAC-allowed action"
        );
    }

    // --- token-scope ceiling: every request-scoped decision entry ---

    /// A PAT scoped to inventory cannot read connection targets even when the
    /// owner's policy grants it: the ceiling belongs to the decision owner, so
    /// it holds for `check_access`, the attribute variant and the trace
    /// variant alike.
    #[tokio::test]
    async fn api_token_ceiling_denies_read_outside_scope_in_every_request_entry() {
        let user_id = Uuid::now_v7();
        let role = make_role("admin");
        let role_id = role.id;
        let svc = service(
            StubUserRepo::new(),
            StubRoleRepo::new().with_direct_roles(vec![role]),
            StubPolicyRepo::with_policies(vec![policy_for(
                PolicyEffect::Allow,
                vec![format!("role:{role_id}")],
            )]),
        );
        let pat = api_token_context(user_id, &[("read", "inventory", "*")]);

        // Control: the same owner with a session request is allowed, so the
        // denials below come from the token ceiling and not from the policies.
        assert_eq!(
            svc.check_access(
                &session_context(user_id),
                Action::Read,
                ResourceType::ConnectionTarget,
                None
            )
            .await
            .expect("session check_access should succeed"),
            PolicyDecision::Allow
        );
        assert_eq!(
            svc.check_access(&pat, Action::Read, ResourceType::ConnectionTarget, None)
                .await
                .expect("api token check_access should succeed"),
            PolicyDecision::Deny,
            "a read:inventory token must not read connection targets"
        );
        assert_eq!(
            svc.check_access_with_attributes(
                &pat,
                Action::Read,
                ResourceType::ConnectionTarget,
                None,
                None,
            )
            .await
            .expect("api token attribute check should succeed"),
            PolicyDecision::Deny
        );
        let trace = svc
            .check_access_with_trace(
                &pat,
                Action::Read,
                ResourceType::ConnectionTarget,
                None,
                None,
            )
            .await
            .expect("api token trace check should succeed");
        assert_eq!(trace.decision, PolicyDecision::Deny);
        assert!(
            trace.matched_allow.is_empty(),
            "the allow policy must not be evaluated past the token ceiling; got {trace:?}"
        );
        assert!(
            trace
                .reasons
                .iter()
                .any(|reason| reason.starts_with("TOKEN_SCOPE_DENIED:")),
            "the trace must name the token-scope ceiling; got {trace:?}"
        );
    }

    /// The reveal path: `check_secret_visibility` reaches `check_access`
    /// directly, so without the ceiling a token scoped to inventory could
    /// resolve secret values whenever the owner's policy allows it.
    #[tokio::test]
    async fn api_token_ceiling_denies_secret_reveal_outside_scope() {
        let user_id = Uuid::now_v7();
        let role = make_role("admin");
        let role_id = role.id;
        let svc = service(
            StubUserRepo::new(),
            StubRoleRepo::new().with_direct_roles(vec![role]),
            StubPolicyRepo::with_policies(vec![policy_granting(
                Action::Secret,
                ResourceType::SecretVariable,
                vec![format!("role:{role_id}")],
            )]),
        );

        assert_eq!(
            svc.check_secret_visibility(&session_context(user_id))
                .await
                .expect("session secret visibility should succeed"),
            PolicyDecision::Allow
        );
        assert_eq!(
            svc.check_secret_visibility(&api_token_context(user_id, &[("read", "inventory", "*")]))
                .await
                .expect("api token secret visibility should succeed"),
            PolicyDecision::Deny,
            "a read:inventory token must not reveal secrets"
        );
        assert_eq!(
            svc.check_secret_visibility(&api_token_context(
                user_id,
                &[("secret", "secret_variable", "*")]
            ))
            .await
            .expect("in-scope api token secret visibility should succeed"),
            PolicyDecision::Allow,
            "a token granted secret:secret_variable keeps the owner's reveal grant"
        );
    }

    /// A resource-pinned token scope bounds the resource id: the granted
    /// target is allowed, another target and a broad (id-less) check are not.
    #[tokio::test]
    async fn api_token_ceiling_binds_resource_ids() {
        let user_id = Uuid::now_v7();
        let role = make_role("admin");
        let role_id = role.id;
        let svc = service(
            StubUserRepo::new(),
            StubRoleRepo::new().with_direct_roles(vec![role]),
            StubPolicyRepo::with_policies(vec![policy_for(
                PolicyEffect::Allow,
                vec![format!("role:{role_id}")],
            )]),
        );
        let pat = api_token_context(
            user_id,
            &[("read", "connection_target", "connection_target:target-42")],
        );

        assert_eq!(
            svc.check_access(
                &pat,
                Action::Read,
                ResourceType::ConnectionTarget,
                Some("connection_target:target-42"),
            )
            .await
            .expect("in-scope target check should succeed"),
            PolicyDecision::Allow,
            "the granted target stays reachable"
        );
        assert_eq!(
            svc.check_access(
                &pat,
                Action::Read,
                ResourceType::ConnectionTarget,
                Some("connection_target:target-43"),
            )
            .await
            .expect("out-of-scope target check should succeed"),
            PolicyDecision::Deny,
            "another target is outside the pinned scope"
        );
        assert_eq!(
            svc.check_access(&pat, Action::Read, ResourceType::ConnectionTarget, None)
                .await
                .expect("broad target check should succeed"),
            PolicyDecision::Deny,
            "a pinned scope cannot satisfy an id-less check"
        );
    }

    /// The deliberate playbook-job-token authority is inventory-only and is
    /// still a ceiling: inventory is left to the canonical decision, every
    /// other resource type is refused before policy evaluation.
    #[tokio::test]
    async fn playbook_job_token_ceiling_is_limited_to_inventory() {
        let svc = service(
            StubUserRepo::new(),
            StubRoleRepo::new(),
            StubPolicyRepo::new(),
        );
        let job = RequestContext::new(
            None,
            "playbook_job_token".to_string(),
            None,
            Uuid::now_v7().to_string(),
            RequestAuth {
                api_token_scopes: vec![ApiTokenScopeContext {
                    action: "read".to_string(),
                    resource_type: "inventory".to_string(),
                    resource_pattern: "*".to_string(),
                }],
                ..RequestAuth::default()
            },
        );

        let inventory = svc
            .check_access_with_trace(&job, Action::Read, ResourceType::Inventory, None, None)
            .await
            .expect("job token inventory check should succeed");
        assert_eq!(inventory.decision, PolicyDecision::Deny);
        assert!(
            inventory
                .reasons
                .iter()
                .all(|reason| !reason.starts_with("TOKEN_SCOPE_DENIED:")),
            "inventory is inside the job-token ceiling and must reach the canonical decision; got {inventory:?}"
        );

        let monitoring = svc
            .check_access_with_trace(&job, Action::Read, ResourceType::Monitoring, None, None)
            .await
            .expect("job token monitoring check should succeed");
        assert_eq!(monitoring.decision, PolicyDecision::Deny);
        assert!(
            monitoring
                .reasons
                .iter()
                .any(|reason| reason.contains("limited to inventory")),
            "a job token must be refused outside inventory; got {monitoring:?}"
        );

        let update_only = RequestContext::new(
            None,
            "playbook_job_token".to_string(),
            None,
            Uuid::now_v7().to_string(),
            RequestAuth {
                api_token_scopes: vec![ApiTokenScopeContext {
                    action: "update".to_string(),
                    resource_type: "inventory".to_string(),
                    resource_pattern: "*".to_string(),
                }],
                ..RequestAuth::default()
            },
        );
        let read_without_read_scope = svc
            .check_access_with_trace(
                &update_only,
                Action::Read,
                ResourceType::Inventory,
                None,
                None,
            )
            .await
            .expect("job token read check should succeed");
        assert_eq!(read_without_read_scope.decision, PolicyDecision::Deny);
        assert!(
            read_without_read_scope
                .reasons
                .iter()
                .any(|reason| reason.starts_with("TOKEN_SCOPE_DENIED:token scope")),
            "the token's own action scopes still bound inventory; got {read_without_read_scope:?}"
        );
    }

    // --- request-derived evaluation and capability introspection ---

    /// A direct `check_access` must evaluate in the request's condition context,
    /// exactly like the attribute variant. A constrained DENY whose `ip_range`
    /// covers the caller has to fire; outside that range the same DENY does not
    /// match and the unconstrained Allow stands.
    #[tokio::test]
    async fn direct_check_access_applies_request_derived_constrained_deny() {
        let user_id = Uuid::now_v7();
        let role = make_role("admin");
        let role_id = role.id;
        let allow = policy_for(PolicyEffect::Allow, vec![format!("role:{role_id}")]);
        let deny = Policy {
            id: Uuid::now_v7(),
            name: "deny-office-range".to_string(),
            description: None,
            effect: PolicyEffect::Deny,
            actions: vec![Action::Read],
            resource_types: vec![ResourceType::ConnectionTarget],
            constraints: Some(serde_json::json!({"ip_range": "10.0.0.0/8"})),
            subjects: vec![format!("user:{user_id}")],
            resources: Vec::new(),
            enabled: true,
        };
        let svc = service(
            StubUserRepo::new(),
            StubRoleRepo::new().with_direct_roles(vec![role]),
            StubPolicyRepo::with_policies(vec![allow, deny]),
        );

        let in_range = RequestContext::new(
            Some(user_id),
            "session".to_string(),
            Some("10.20.30.40".to_string()),
            Uuid::now_v7().to_string(),
            RequestAuth::default(),
        );
        assert_eq!(
            svc.check_access(
                &in_range,
                Action::Read,
                ResourceType::ConnectionTarget,
                None
            )
            .await
            .expect("in-range direct check should succeed"),
            PolicyDecision::Deny,
            "the caller's request ip is inside the constrained deny"
        );

        let outside_range = RequestContext::new(
            Some(user_id),
            "session".to_string(),
            Some("192.0.2.10".to_string()),
            Uuid::now_v7().to_string(),
            RequestAuth::default(),
        );
        assert_eq!(
            svc.check_access(
                &outside_range,
                Action::Read,
                ResourceType::ConnectionTarget,
                None
            )
            .await
            .expect("out-of-range direct check should succeed"),
            PolicyDecision::Allow,
            "outside the denied range the constrained deny does not match"
        );
    }

    /// `/auth/me` capabilities are any-object introspection: an object-scoped
    /// grant enables the control even though it never authorizes the collection.
    #[tokio::test]
    async fn effective_authorization_reports_object_scoped_grant_as_capability() {
        let user_id = Uuid::now_v7();
        let mut policy = policy_granting(
            Action::Read,
            ResourceType::ConnectionTarget,
            vec![format!("user:{user_id}")],
        );
        policy.resources = vec!["connection_target:target-42".to_string()];
        let svc = service(
            StubUserRepo::new(),
            StubRoleRepo::new(),
            StubPolicyRepo::with_policies(vec![policy]),
        );

        let effective = svc
            .effective_authorization(&Principal::user(user_id))
            .await
            .expect("effective_authorization should succeed");
        assert!(
            effective.capabilities.iter().any(|capability| {
                capability.action == Action::Read
                    && capability.resource_type == ResourceType::ConnectionTarget
            }),
            "an object-scoped grant must surface as a capability; got {:?}",
            effective.capabilities
        );
        assert!(
            !effective
                .capabilities
                .iter()
                .any(|capability| capability.action == Action::Read
                    && capability.resource_type == ResourceType::Inventory),
            "an unrelated resource type must stay ungranted; got {:?}",
            effective.capabilities
        );
    }

    // --- check_access_for_principal: evaluation semantics ---

    #[tokio::test]
    async fn deny_precedence() {
        // A role:{uuid} allow plus a user:{uuid} deny on the same
        // action/resource resolves to Deny (deny-override preserved).
        let user_id = Uuid::now_v7();
        let role = make_role("admin");
        let role_id = role.id;

        let allow = policy_for(PolicyEffect::Allow, vec![format!("role:{role_id}")]);
        let deny = policy_for(PolicyEffect::Deny, vec![format!("user:{user_id}")]);

        let svc = service(
            StubUserRepo::new(),
            StubRoleRepo::new().with_direct_roles(vec![role]),
            StubPolicyRepo::with_policies(vec![allow, deny]),
        );

        let decision = svc
            .check_access_for_principal(
                &Principal::user(user_id),
                Action::Read,
                ResourceType::ConnectionTarget,
                None,
                None,
            )
            .await
            .expect("check_access_for_principal should succeed");

        assert_eq!(
            decision.decision,
            PolicyDecision::Deny,
            "a user:{{uuid}} deny must override a role:{{uuid}} allow"
        );
    }

    /// A persisted actor keeps its identity while the CURRENT request's IP
    /// decides an `ip_range` constraint; the request's own user id never becomes
    /// the subject.
    #[tokio::test]
    async fn actor_in_request_uses_actor_subject_and_request_ip() {
        let actor_id = Uuid::now_v7();
        let mut allow = policy_for(PolicyEffect::Allow, vec![format!("user:{actor_id}")]);
        allow.constraints = Some(serde_json::json!({"ip_range": "198.51.100.0/24"}));

        let svc = service(
            StubUserRepo::new(),
            StubRoleRepo::new(),
            StubPolicyRepo::with_policies(vec![allow]),
        );
        let request = |ip: Option<&str>| {
            RequestContext::new(
                Some(Uuid::now_v7()),
                "playbook_job_token".to_string(),
                ip.map(str::to_string),
                Uuid::now_v7().to_string(),
                crate::shared::request_context::RequestAuth::default(),
            )
        };

        let inside = request(Some("198.51.100.25"));
        let decision = svc
            .check_access_for_actor_in_request(
                &Principal::user(actor_id),
                &inside,
                Action::Read,
                ResourceType::ConnectionTarget,
                None,
                None,
            )
            .await
            .expect("actor-in-request evaluation should succeed");
        assert_eq!(
            decision.decision,
            PolicyDecision::Allow,
            "an in-range IP grant applies to the actor's request"
        );

        let context = svc
            .constraint_context_for_actor_in_request(
                &Principal::user(actor_id),
                &inside,
                ResourceType::ConnectionTarget,
                None,
            )
            .expect("constraint context should build");
        assert_eq!(
            context["subject"]["id"],
            Value::String(actor_id.to_string()),
            "the subject must come from the actor, not the request user"
        );
        assert_eq!(
            context["ip"],
            Value::String("198.51.100.25".to_string()),
            "the request IP must reach the constraint context"
        );

        let outside = request(Some("203.0.113.8"));
        let decision = svc
            .check_access_for_actor_in_request(
                &Principal::user(actor_id),
                &outside,
                Action::Read,
                ResourceType::ConnectionTarget,
                None,
                None,
            )
            .await
            .expect("actor-in-request evaluation should succeed");
        assert_eq!(
            decision.decision,
            PolicyDecision::Deny,
            "an out-of-range IP grant must not match"
        );

        let no_ip = request(None);
        let context = svc
            .constraint_context_for_actor_in_request(
                &Principal::user(actor_id),
                &no_ip,
                ResourceType::ConnectionTarget,
                None,
            )
            .expect("constraint context should build");
        assert!(
            context.get("ip").is_none(),
            "an unresolvable request IP stays absent, never invented"
        );
    }

    #[tokio::test]
    async fn sp_isolation() {
        // SP A's policy (`service_principal:{A}`) must NOT match SP B.
        let sp_a = Uuid::now_v7();
        let sp_b = Uuid::now_v7();

        let allow_for_a = policy_for(
            PolicyEffect::Allow,
            vec![format!("service_principal:{sp_a}")],
        );

        let svc = service(
            StubUserRepo::new(),
            StubRoleRepo::new(),
            StubPolicyRepo::with_policies(vec![allow_for_a]),
        );

        let decision_a = svc
            .check_access_for_principal(
                &Principal::service_principal(sp_a),
                Action::Read,
                ResourceType::ConnectionTarget,
                None,
                None,
            )
            .await
            .expect("check_access_for_principal should succeed");
        let decision_b = svc
            .check_access_for_principal(
                &Principal::service_principal(sp_b),
                Action::Read,
                ResourceType::ConnectionTarget,
                None,
                None,
            )
            .await
            .expect("check_access_for_principal should succeed");

        assert_eq!(
            decision_a.decision,
            PolicyDecision::Allow,
            "SP A must be allowed by its own policy"
        );
        assert_eq!(
            decision_b.decision,
            PolicyDecision::Deny,
            "SP B must not inherit SP A's policy (default deny)"
        );
    }
}
