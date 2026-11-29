//! Live authority for deferred inventory work. A fence never decides permissions.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use futures_util::future::BoxFuture;
use serde_json::Value;
use uuid::Uuid;

use super::lock::LivenessFence;
use crate::contexts::sync::domain::inventory_sync::InventoryCommitOperation;
use crate::contexts::sync::domain::{InventoryCommitAuthorisation, TransferScope};
use piping_inventory_domain::access_control::application::{
    AccessControlService, PolicyEvaluationService, UserApiTokenService,
};
use piping_inventory_domain::access_control::domain::principal::{
    ServicePrincipalRepository, ServicePrincipalScope, load_service_principal,
};
use piping_inventory_domain::access_control::domain::{
    Action, ResourceType, SYNC_DOMAIN_CONDITION_KEY,
};
use piping_inventory_domain::access_control::infrastructure::persistence::{
    PolicyRepository, RoleRepository, UserRepository,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::shared::request_context::{ApiTokenScopeContext, RequestContext};

/// The identity to resolve for a deferred decision, not a cached policy result.
pub enum CommitPrincipal {
    User(Box<RequestContext>),
    InventorySource {
        service_principal_id: Uuid,
        domain_id: Uuid,
    },
}

impl From<RequestContext> for CommitPrincipal {
    fn from(mut request: RequestContext) -> Self {
        request.api_token_scopes.clear();
        request.api_token_scope_resource_override = None;
        Self::User(Box::new(request))
    }
}

impl CommitPrincipal {
    pub(super) async fn lock_for_commit(
        &self,
        connection: &mut sqlx::PgConnection,
    ) -> Result<(), AppError> {
        use piping_inventory_domain::errors::classify_sqlx_nowait_error;

        let (query, id) = match self {
            Self::InventorySource {
                service_principal_id,
                ..
            } => (
                "SELECT id FROM service_principal WHERE id = $1 FOR SHARE NOWAIT",
                *service_principal_id,
            ),
            Self::User(request) => {
                let id = request
                    .user_id
                    .ok_or_else(|| unrepresentable("no_principal"))?;
                match request.auth_method.as_str() {
                    "session" | "oidc" => {}
                    "api_token" => {
                        let token_id = request_token_id(request)?;
                        // The scope FK needs a key-share lock on the parent to add a scope.
                        // Lock only this token and its existing scope rows, not other users' tokens.
                        sqlx::query_scalar::<_, Uuid>(
                            "SELECT id FROM auth_user_api_token WHERE id = $1 AND user_id = $2 FOR UPDATE NOWAIT",
                        )
                        .bind(token_id)
                        .bind(id)
                        .fetch_optional(&mut *connection)
                        .await
                        .map_err(classify_sqlx_nowait_error)?
                        .ok_or_else(|| unrepresentable("token_unrepresentable"))?;
                        sqlx::query("SELECT token_id FROM auth_user_api_token_scope WHERE token_id=$1 FOR SHARE NOWAIT")
                            .bind(token_id)
                            .execute(&mut *connection)
                            .await
                            .map_err(classify_sqlx_nowait_error)?;
                    }
                    _ => return Err(unrepresentable("principal_unrepresentable")),
                }
                (
                    "SELECT id FROM identity_user WHERE id = $1 FOR SHARE NOWAIT",
                    id,
                )
            }
        };
        sqlx::query_scalar::<_, Uuid>(query)
            .bind(id)
            .fetch_optional(&mut *connection)
            .await
            .map_err(classify_sqlx_nowait_error)?
            .ok_or_else(|| unrepresentable("principal_inactive"))?;
        piping_inventory_domain::access_control::application::lock_policy_inputs_on_connection(
            connection,
        )
        .await
    }
}

fn request_token_id(request: &RequestContext) -> Result<Uuid, AppError> {
    request
        .api_token_id
        .as_deref()
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or_else(|| unrepresentable("token_unrepresentable"))
}

pub trait PrincipalAuthority: Send + Sync {
    /// Re-check that the principal may still execute inventory work.
    fn ensure_commit_allowed<'a>(
        &'a self,
        principal: &'a CommitPrincipal,
    ) -> BoxFuture<'a, Result<(), AppError>>;

    /// Re-check a destructive inventory operation against current authority.
    fn ensure_operation_allowed<'a>(
        &'a self,
        _principal: &'a CommitPrincipal,
        _operation: InventoryCommitOperation,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async { Err(unrepresentable("unsupported_operation")) })
    }

    /// Re-check the operation-level collection grants an inventory scope
    /// requires.
    ///
    /// Deferred inventory work derives the requirement from the operation its
    /// dispatcher admitted; an offline transfer derives it from the scope its
    /// pinned descriptor declares. Both are evaluated here, from current
    /// durable authority, so neither path owns a second evaluator.
    fn ensure_scope_allowed<'a>(
        &'a self,
        _principal: &'a CommitPrincipal,
        _scope: &'a TransferScope,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async { Err(unrepresentable("unsupported_scope")) })
    }

    /// Check READ on the persisted inventory object `target`, evaluated with the
    /// attributes read from that row.
    fn ensure_reference_read<'a>(
        &'a self,
        principal: &'a CommitPrincipal,
        target: Uuid,
        attributes: &'a Value,
    ) -> BoxFuture<'a, Result<(), AppError>>;

    /// Check CREATE, UPDATE or DELETE on the inventory object `target`, evaluated with the
    /// attributes the writer owns for that decision.
    fn ensure_mutation_allowed<'a>(
        &'a self,
        principal: &'a CommitPrincipal,
        action: Action,
        target: Uuid,
        attributes: &'a Value,
    ) -> BoxFuture<'a, Result<(), AppError>>;
}

/// The operation whose current policy must be checked at commit.
#[derive(Clone, Copy)]
enum CommitRequirement {
    /// The dispatching job was admitted to execute inventory work.
    ExecuteInventory,
    /// A run admitted for this exact inventory scope.
    TransferScope(TransferScope),
}

impl CommitRequirement {
    /// Whether the writer port may decide this action under this requirement.
    ///
    /// A retained-absence transfer writes rows and never removes one, so it
    /// authorises no DELETE even where a grant would.
    fn permits(&self, action: &Action) -> bool {
        match self {
            Self::ExecuteInventory => {
                matches!(action, Action::Create | Action::Update | Action::Delete)
            }
            Self::TransferScope(_) => matches!(action, Action::Create | Action::Update),
        }
    }
}

pub struct PrincipalCommitAuthorisation {
    fence: Arc<dyn LivenessFence>,
    authority: Arc<dyn PrincipalAuthority>,
    principal: CommitPrincipal,
    requirement: CommitRequirement,
}

impl PrincipalCommitAuthorisation {
    pub fn new(
        fence: Arc<dyn LivenessFence>,
        authority: Arc<dyn PrincipalAuthority>,
        principal: CommitPrincipal,
    ) -> Self {
        Self {
            fence,
            authority,
            principal,
            requirement: CommitRequirement::ExecuteInventory,
        }
    }

    pub(super) async fn ensure_fence_live(&self) -> Result<(), AppError> {
        self.fence.ensure_live().await
    }

    /// A boundary admitted for the inventory scope a pinned run declares.
    pub fn for_scope(
        fence: Arc<dyn LivenessFence>,
        authority: Arc<dyn PrincipalAuthority>,
        principal: CommitPrincipal,
        scope: TransferScope,
    ) -> Self {
        Self {
            fence,
            authority,
            principal,
            requirement: CommitRequirement::TransferScope(scope),
        }
    }
}

impl InventoryCommitAuthorisation for PrincipalCommitAuthorisation {
    fn lock_commit_inputs<'a>(
        &'a self,
        connection: &'a mut sqlx::PgConnection,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(self.principal.lock_for_commit(connection))
    }

    fn ensure_owned(&self) -> BoxFuture<'_, Result<(), AppError>> {
        Box::pin(async move {
            self.fence.ensure_live().await?;
            match &self.requirement {
                CommitRequirement::ExecuteInventory => {
                    self.authority.ensure_commit_allowed(&self.principal).await
                }
                CommitRequirement::TransferScope(scope) => {
                    self.authority
                        .ensure_scope_allowed(&self.principal, scope)
                        .await
                }
            }
        })
    }

    fn ensure_operation_access(
        &self,
        operation: InventoryCommitOperation,
    ) -> BoxFuture<'_, Result<(), AppError>> {
        Box::pin(async move {
            if matches!(self.requirement, CommitRequirement::TransferScope(_)) {
                return Err(unrepresentable("unsupported_transfer_operation"));
            }
            self.ensure_owned().await?;
            self.authority
                .ensure_operation_allowed(&self.principal, operation)
                .await
        })
    }

    fn ensure_reference_access(
        &self,
        id: Uuid,
        attributes: Value,
    ) -> BoxFuture<'_, Result<(), AppError>> {
        Box::pin(async move {
            if matches!(self.requirement, CommitRequirement::TransferScope(_)) {
                self.ensure_owned().await?;
            }
            self.authority
                .ensure_reference_read(&self.principal, id, &attributes)
                .await
        })
    }

    fn ensure_mutation_access(
        &self,
        action: Action,
        id: Uuid,
        attributes: Value,
    ) -> BoxFuture<'_, Result<(), AppError>> {
        Box::pin(async move {
            // The port represents object-level inventory writes only. Anything
            // else is a refusal, never a downgrade to a READ or to the
            // operation-level grant that dispatched the job.
            if !self.requirement.permits(&action) {
                return Err(unrepresentable("unsupported_mutation_action"));
            }
            if matches!(self.requirement, CommitRequirement::TransferScope(_)) {
                self.ensure_owned().await?;
            } else {
                self.fence.ensure_live().await?;
            }
            self.authority
                .ensure_mutation_allowed(&self.principal, action, id, &attributes)
                .await
        })
    }
}

/// Commit-time authority assembled from durable sources of truth.
///
/// The evaluator is built here, from the repositories this type owns, so the
/// deferred path cannot be handed a cached one: `AccessControlService::new`
/// has no cache and exposes no way to attach one afterwards.
pub struct PolicyPrincipalAuthority<U, R, P> {
    policy: PolicyEvaluationService<U, R, P>,
    tokens: Arc<UserApiTokenService>,
    /// The single user repository owner: the policy resolver reads a clone of
    /// it and a deferred request re-reads the same owner.
    users: Arc<U>,
    service_principals: Arc<dyn ServicePrincipalRepository>,
}

impl<U, R, P> PolicyPrincipalAuthority<U, R, P>
where
    U: UserRepository,
    R: RoleRepository,
    P: PolicyRepository,
{
    pub fn new(
        users: Arc<U>,
        roles: R,
        policies: P,
        tokens: Arc<UserApiTokenService>,
        service_principals: Arc<dyn ServicePrincipalRepository>,
    ) -> Self
    where
        U: Clone,
    {
        Self {
            policy: PolicyEvaluationService::new(AccessControlService::new(
                (*users).clone(),
                roles,
                policies,
            )),
            tokens,
            users,
            service_principals,
        }
    }

    /// Rebuild the request context from current durable state.
    ///
    /// Re-read account and PAT state. A request has no durable session ID here.
    async fn current_request(&self, request: &RequestContext) -> Result<RequestContext, AppError> {
        let user_id = request
            .user_id
            .ok_or_else(|| unrepresentable("no_principal"))?;
        let mut current = request.clone();
        match request.auth_method.as_str() {
            "api_token" => {
                let token_id = request_token_id(request)?;
                // The token service re-checks status, expiry, the owning user
                // and the current scopes. Anything it refuses stays refused.
                let token = self
                    .tokens
                    .ensure_current_by_id(token_id, user_id, Utc::now())
                    .await?;
                current.api_token_scopes = token
                    .scopes
                    .iter()
                    .map(ApiTokenScopeContext::from)
                    .collect();
                // A one-request resource override belongs to the handler that
                // produced it. A deferred boundary derives its ceiling from the
                // token's current scopes alone.
                current.api_token_scope_resource_override = None;
            }
            "session" | "oidc" => {
                let user = self
                    .users
                    .get_by_id(user_id)
                    .await?
                    .ok_or_else(|| unrepresentable("principal_inactive"))?;
                if !user.is_active() {
                    return Err(unrepresentable("principal_inactive"));
                }
            }
            // Job tokens, anonymous requests and any future method have no
            // representable request principal for a deferred inventory write.
            _ => return Err(unrepresentable("principal_unrepresentable")),
        }
        Ok(current)
    }

    async fn ensure_inventory_access(
        &self,
        principal: &CommitPrincipal,
        action: Action,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, Value>>,
    ) -> Result<(), AppError> {
        match principal {
            CommitPrincipal::User(request) => {
                let current = self.current_request(request).await?;
                self.policy
                    .ensure_access_with_attributes(
                        &current,
                        action,
                        ResourceType::Inventory,
                        resource_id,
                        attributes,
                    )
                    .await
            }
            CommitPrincipal::InventorySource {
                service_principal_id,
                domain_id,
            } => {
                let actor = load_service_principal(
                    self.service_principals.as_ref(),
                    *service_principal_id,
                    ServicePrincipalScope::InventorySource {
                        domain_id: *domain_id,
                    },
                )
                .await?;
                // Only operation-level checks use the validated operation domain.
                // Object checks must get their domain from the target binding.
                let attributes = if resource_id.is_none() {
                    Some(HashMap::from([(
                        SYNC_DOMAIN_CONDITION_KEY.to_owned(),
                        Value::String(domain_id.to_string()),
                    )]))
                } else {
                    attributes
                };
                self.policy
                    .ensure_access_for_principal(
                        &actor,
                        action,
                        ResourceType::Inventory,
                        resource_id,
                        attributes,
                    )
                    .await
            }
        }
    }

    async fn ensure_object_access(
        &self,
        principal: &CommitPrincipal,
        action: Action,
        target: Uuid,
        attributes: &Value,
    ) -> Result<(), AppError> {
        let attributes = serde_json::from_value(attributes.clone())?;
        self.ensure_inventory_access(
            principal,
            action,
            Some(&format!("inventory:{target}")),
            Some(attributes),
        )
        .await
    }

    /// Re-check a whole-collection inventory grant from current durable state.
    ///
    /// A user's collection grant is a genuinely global one: an object-level
    /// grant must not stand in for it. A service principal's preset carries its
    /// own domain condition, so it is evaluated as the operation-level grant.
    async fn ensure_collection_grant(
        &self,
        principal: &CommitPrincipal,
        action: Action,
    ) -> Result<(), AppError> {
        match principal {
            CommitPrincipal::User(request) => {
                let current = self.current_request(request).await?;
                self.policy
                    .ensure_inventory_collection_access(&current, action)
                    .await
            }
            CommitPrincipal::InventorySource { .. } => {
                self.ensure_inventory_access(principal, action, None, None)
                    .await
            }
        }
    }

    /// Re-check `action` on the whole `resource_type` collection.
    async fn ensure_resource_grant(
        &self,
        principal: &CommitPrincipal,
        action: Action,
        resource_type: ResourceType,
    ) -> Result<(), AppError> {
        match principal {
            CommitPrincipal::User(request) => {
                let current = self.current_request(request).await?;
                self.policy
                    .ensure_access(&current, action, resource_type, None)
                    .await
            }
            CommitPrincipal::InventorySource {
                service_principal_id,
                domain_id,
            } => {
                let actor = load_service_principal(
                    self.service_principals.as_ref(),
                    *service_principal_id,
                    ServicePrincipalScope::InventorySource {
                        domain_id: *domain_id,
                    },
                )
                .await?;
                self.policy
                    .ensure_access_for_principal(&actor, action, resource_type, None, None)
                    .await
            }
        }
    }
}

impl<U, R, P> PrincipalAuthority for PolicyPrincipalAuthority<U, R, P>
where
    U: UserRepository,
    R: RoleRepository,
    P: PolicyRepository,
{
    fn ensure_commit_allowed<'a>(
        &'a self,
        principal: &'a CommitPrincipal,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            self.ensure_inventory_access(principal, Action::Execute, None, None)
                .await
        })
    }

    fn ensure_operation_allowed<'a>(
        &'a self,
        principal: &'a CommitPrincipal,
        operation: InventoryCommitOperation,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            let action = match operation {
                InventoryCommitOperation::Update => Action::Update,
                InventoryCommitOperation::Delete => Action::Delete,
            };
            self.ensure_inventory_access(principal, action, None, None)
                .await
        })
    }

    fn ensure_reference_read<'a>(
        &'a self,
        principal: &'a CommitPrincipal,
        target: Uuid,
        attributes: &'a Value,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            self.ensure_object_access(principal, Action::Read, target, attributes)
                .await
        })
    }

    fn ensure_scope_allowed<'a>(
        &'a self,
        principal: &'a CommitPrincipal,
        scope: &'a TransferScope,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            // A prepared row may be inserted or updated, and a business owner or
            // owner group is an inventory row created under the same collection
            // grant as any other row; neither is an access-control user.
            if scope.creates || scope.owner_assignments {
                self.ensure_collection_grant(principal, Action::Create)
                    .await?;
            }
            // Reference resolution needs the collection grant here and the
            // persisted target's own per-object access at the writer boundary.
            if scope_requires_inventory_read(scope) {
                self.ensure_collection_grant(principal, Action::Read)
                    .await?;
            }
            self.ensure_collection_grant(principal, Action::Update)
                .await?;
            if scope.secret_intents {
                self.ensure_resource_grant(principal, Action::Secret, ResourceType::SecretVariable)
                    .await?;
            }
            Ok(())
        })
    }

    fn ensure_mutation_allowed<'a>(
        &'a self,
        principal: &'a CommitPrincipal,
        action: Action,
        target: Uuid,
        attributes: &'a Value,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            // The port represents object-level inventory writes only. Anything
            // else is a refusal, never a downgrade to a READ or to the
            // operation-level grant that dispatched the job.
            if !matches!(action, Action::Create | Action::Update | Action::Delete) {
                return Err(unrepresentable("unsupported_mutation_action"));
            }
            self.ensure_object_access(principal, action, target, attributes)
                .await
        })
    }
}

/// A boundary state this owner cannot represent is a refusal, never a fallback
/// to the decision the earlier request made.
fn unrepresentable(reason: &str) -> AppError {
    AppError::Forbidden(format!("deferred_authorisation:{reason}"))
}

/// Whether a scope needs an inventory READ for the rows it resolves.
///
/// The effective scope marks `object_references` for every reference-shaped
/// effect, including custom-field JSON intent, so this single predicate gates
/// the collection READ grant.
fn scope_requires_inventory_read(scope: &TransferScope) -> bool {
    scope.object_references || scope.owner_assignments
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;
    use piping_inventory_domain::shared::request_context::RequestAuth;

    /// A lease that either holds or reports the canonical lost-ownership error.
    struct FakeLease {
        owned: bool,
        renewals: AtomicUsize,
    }

    impl LivenessFence for FakeLease {
        fn ensure_live(&self) -> BoxFuture<'_, Result<(), AppError>> {
            self.renewals.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if self.owned {
                    Ok(())
                } else {
                    Err(AppError::Conflict("Sync lease ownership was lost".into()))
                }
            })
        }
    }

    /// A request authority whose ceilings are switched independently.
    struct FakeAuthority {
        commit_allowed: bool,
        reference_denied_id: Option<Uuid>,
        mutation_denied_id: Option<Uuid>,
        reference_calls: AtomicUsize,
        mutation_calls: AtomicUsize,
    }

    impl PrincipalAuthority for FakeAuthority {
        fn ensure_operation_allowed<'a>(
            &'a self,
            _principal: &'a CommitPrincipal,
            _operation: InventoryCommitOperation,
        ) -> BoxFuture<'a, Result<(), AppError>> {
            Box::pin(async { Ok(()) })
        }

        fn ensure_commit_allowed<'a>(
            &'a self,
            _principal: &'a CommitPrincipal,
        ) -> BoxFuture<'a, Result<(), AppError>> {
            Box::pin(async move {
                if self.commit_allowed {
                    Ok(())
                } else {
                    Err(AppError::Forbidden("Access denied".into()))
                }
            })
        }

        fn ensure_reference_read<'a>(
            &'a self,
            _principal: &'a CommitPrincipal,
            target: Uuid,
            _attributes: &'a Value,
        ) -> BoxFuture<'a, Result<(), AppError>> {
            self.reference_calls.fetch_add(1, Ordering::SeqCst);
            let denied = self.reference_denied_id == Some(target);
            Box::pin(async move {
                if denied {
                    Err(AppError::Forbidden("Access denied".into()))
                } else {
                    Ok(())
                }
            })
        }

        fn ensure_mutation_allowed<'a>(
            &'a self,
            _principal: &'a CommitPrincipal,
            _action: Action,
            target: Uuid,
            _attributes: &'a Value,
        ) -> BoxFuture<'a, Result<(), AppError>> {
            self.mutation_calls.fetch_add(1, Ordering::SeqCst);
            let denied = self.mutation_denied_id == Some(target);
            Box::pin(async move {
                if denied {
                    Err(AppError::Forbidden("Access denied".into()))
                } else {
                    Ok(())
                }
            })
        }
    }

    fn request() -> RequestContext {
        RequestContext::new(
            Some(Uuid::now_v7()),
            "session".to_string(),
            None,
            Uuid::now_v7().to_string(),
            RequestAuth::default(),
        )
    }

    fn authorisation(
        lease_owned: bool,
        commit_allowed: bool,
        reference_denied_id: Option<Uuid>,
        mutation_denied_id: Option<Uuid>,
    ) -> (
        Arc<FakeLease>,
        Arc<FakeAuthority>,
        PrincipalCommitAuthorisation,
    ) {
        let lease = Arc::new(FakeLease {
            owned: lease_owned,
            renewals: AtomicUsize::new(0),
        });
        let authority = Arc::new(FakeAuthority {
            commit_allowed,
            reference_denied_id,
            mutation_denied_id,
            reference_calls: AtomicUsize::new(0),
            mutation_calls: AtomicUsize::new(0),
        });
        let composed =
            PrincipalCommitAuthorisation::new(lease.clone(), authority.clone(), request().into());
        (lease, authority, composed)
    }

    #[tokio::test]
    async fn commit_boundary_requires_both_the_lease_and_the_request_authority() {
        let (_, _, held) = authorisation(true, true, None, None);
        held.ensure_owned().await.expect("both ceilings hold");

        let (_, _, lost_grant) = authorisation(true, false, None, None);
        lost_grant
            .ensure_owned()
            .await
            .expect_err("a request whose execute grant was lost must not commit");

        let (lease, authority, lost_lease) = authorisation(false, true, None, None);
        lost_lease
            .ensure_owned()
            .await
            .expect_err("a lost provider lease must not commit");
        assert_eq!(lease.renewals.load(Ordering::SeqCst), 1);
        assert_eq!(
            authority.reference_calls.load(Ordering::SeqCst),
            0,
            "a lost lease must not reach the request authority"
        );
    }

    #[tokio::test]
    async fn destructive_decisions_require_composed_ownership() {
        let (_, _, lost) = authorisation(false, true, None, None);
        lost.ensure_operation_access(InventoryCommitOperation::Delete)
            .await
            .expect_err("operation must not bypass lost provider or occurrence ownership");
        for action in [Action::Delete, Action::Update] {
            lost.ensure_mutation_access(action, Uuid::now_v7(), json!({}))
                .await
                .expect_err("object decisions must not bypass ownership");
        }
    }

    #[tokio::test]
    async fn reference_access_is_a_request_read_not_a_lease_grant() {
        let target = Uuid::now_v7();
        let (lease, authority, allowed) = authorisation(true, true, None, None);
        allowed
            .ensure_reference_access(target, json!({"site_id": "site-a"}))
            .await
            .expect("a request with inventory read may reference the object");
        assert_eq!(authority.reference_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            lease.renewals.load(Ordering::SeqCst),
            0,
            "a reference check does not renew the lease"
        );

        let (_, _, denied) = authorisation(true, true, Some(target), None);
        denied
            .ensure_reference_access(target, json!({"site_id": "site-a"}))
            .await
            .expect_err("the object's own READ denial must refuse the reference");
    }

    #[tokio::test]
    async fn mutation_access_is_a_request_ceiling_not_a_lease_grant() {
        let target = Uuid::now_v7();
        let attributes = json!({
            "object_type": "dcim.consoleporttemplate",
            "device_type_id": "device-type-d",
        });

        let (_, authority, allowed) = authorisation(true, true, None, None);
        allowed
            .ensure_mutation_access(Action::Update, target, attributes.clone())
            .await
            .expect("a request with the object-level grant may write");
        assert_eq!(authority.mutation_calls.load(Ordering::SeqCst), 1);

        let (lease, _, denied) = authorisation(true, true, None, Some(target));
        denied
            .ensure_mutation_access(Action::Create, target, attributes.clone())
            .await
            .expect_err("a conditional object deny must refuse the write");
        assert_eq!(
            lease.renewals.load(Ordering::SeqCst),
            1,
            "a mutation check must retain lease ownership"
        );
    }
}
