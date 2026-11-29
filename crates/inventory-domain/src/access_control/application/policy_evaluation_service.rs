use crate::access_control::application::AccessControlService;
use crate::access_control::domain::{Action, Policy, PolicyDecision, Principal, ResourceType};
use crate::access_control::infrastructure::persistence::{
    PolicyRepository, RoleRepository, SqlxPolicyRepository, SqlxRoleRepository, SqlxUserRepository,
    UserRepository,
};
use crate::errors::AppError;
use crate::shared::request_context::RequestContext;
use std::collections::HashMap;

pub struct PolicyEvaluationService<U, R, P> {
    access_control: AccessControlService<U, R, P>,
}

impl<U, R, P> PolicyEvaluationService<U, R, P>
where
    U: UserRepository,
    R: RoleRepository,
    P: PolicyRepository,
{
    pub fn new(access_control: AccessControlService<U, R, P>) -> Self {
        Self { access_control }
    }

    pub async fn evaluate(
        &self,
        request_context: &RequestContext,
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
    ) -> Result<PolicyDecision, AppError> {
        self.access_control
            .check_access(request_context, action, resource_type, resource_id)
            .await
    }

    pub async fn ensure_access(
        &self,
        request_context: &RequestContext,
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
    ) -> Result<(), AppError> {
        self.ensure_access_with_attributes(
            request_context,
            action,
            resource_type,
            resource_id,
            None,
        )
        .await
    }

    /// For a principal resolved by a worker; HTTP user requests must keep the token scope gate.
    pub async fn ensure_access_for_principal(
        &self,
        principal: &Principal,
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, serde_json::Value>>,
    ) -> Result<(), AppError> {
        let result = self
            .access_control
            .check_access_for_principal(principal, action, resource_type, resource_id, attributes)
            .await?;
        if result.decision == PolicyDecision::Deny {
            return Err(AppError::Forbidden("Access denied".to_string()));
        }
        Ok(())
    }

    /// Inventory collections require a genuinely global user grant; object
    /// grants must not expose collection rows or counts. Inventory job tokens
    /// use the canonical scope decision instead of a user-policy identity.
    pub async fn ensure_inventory_collection_access(
        &self,
        request_context: &RequestContext,
        action: Action,
    ) -> Result<(), AppError> {
        if Self::scope_gate(
            request_context,
            &action,
            &ResourceType::Inventory,
            Some("inventory:*"),
        )? {
            return Ok(());
        }
        let policies = self
            .access_control
            .resolve_policies_for_request(request_context)
            .await?;
        self.ensure_inventory_collection_access_with_policies(request_context, action, &policies)
    }

    /// Answer the same collection guard with the caller's fresh policy snapshot.
    pub fn ensure_inventory_collection_access_with_policies(
        &self,
        request_context: &RequestContext,
        action: Action,
        policies: &[Policy],
    ) -> Result<(), AppError> {
        if Self::scope_gate(
            request_context,
            &action,
            &ResourceType::Inventory,
            Some("inventory:*"),
        )? {
            return Ok(());
        }
        self.ensure_access_with_policies(
            request_context,
            action.clone(),
            ResourceType::Inventory,
            Some("inventory:*"),
            None,
            policies,
        )?;
        let trace = AccessControlService::<U, R, P>::check_access_with_resolved_policies(
            policies,
            request_context,
            action,
            ResourceType::Inventory,
            None,
            None,
        )?;
        if trace.decision == PolicyDecision::Allow
            && policies.iter().any(|policy| {
                trace.matched_allow.contains(&policy.id)
                    && (policy.resources.is_empty()
                        || policy
                            .resources
                            .iter()
                            .any(|resource| resource == "*" || resource == "inventory:*"))
            })
        {
            Ok(())
        } else {
            Err(AppError::Forbidden(
                "Global inventory permission required".into(),
            ))
        }
    }

    /// Apply the usual resource and token gates to a resolved user-policy snapshot.
    pub fn ensure_access_with_policies(
        &self,
        request_context: &RequestContext,
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
        attributes: Option<&HashMap<String, serde_json::Value>>,
        policies: &[Policy],
    ) -> Result<(), AppError> {
        if Self::scope_gate(request_context, &action, &resource_type, resource_id)? {
            return Ok(());
        }
        let result = AccessControlService::<U, R, P>::check_access_with_resolved_policies(
            policies,
            request_context,
            action,
            resource_type,
            resource_id,
            attributes,
        )?;
        if result.decision == PolicyDecision::Deny {
            return Err(AppError::Forbidden("Access denied".into()));
        }
        Ok(())
    }

    /// Like [`ensure_access`], but carries the RESOLVED TARGET OBJECT's
    /// attributes (e.g. a device's `role_id`/`site_id`/`protocol`) into the
    /// policy-evaluation context so attribute-scoped constraints actually apply.
    ///
    /// `ensure_access` passes `None` — the behavior-preserving default for the
    /// ~600 enforcement sites that do not (yet) resolve object attributes. A site
    /// that CAN resolve the target uses this variant to enable ABAC scoping.
    /// The attributes MUST come from the resolved target object, not
    /// the caller — a caller-controlled attribute would be an authorization
    /// bypass.
    ///
    /// [`ensure_access`]: Self::ensure_access
    pub async fn ensure_access_with_attributes(
        &self,
        request_context: &RequestContext,
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, serde_json::Value>>,
    ) -> Result<(), AppError> {
        if Self::scope_gate(request_context, &action, &resource_type, resource_id)? {
            return Ok(());
        }
        // Object attributes must come from the resolved resource; callers cannot
        // supply their own policy context to widen authority.
        let decision = self
            .access_control
            .check_access_with_attributes(
                request_context,
                action,
                resource_type,
                resource_id,
                attributes,
            )
            .await?;
        Self::require_allow(decision)
    }

    /// Apply the same request guard to multiple persisted targets without
    /// resolving the subject again. `policies` must be the effective policies
    /// resolved for this request by `AccessControlService::resolve_policies_for_request`.
    pub fn ensure_access_with_resolved_policies(
        policies: &[Policy],
        request: &RequestContext,
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, serde_json::Value>>,
    ) -> Result<(), AppError> {
        if Self::scope_gate(request, &action, &resource_type, resource_id)? {
            return Ok(());
        }
        if request.user_id.is_none() {
            return Self::require_allow(PolicyDecision::Deny);
        }
        let decision = AccessControlService::<U, R, P>::evaluate_request_policies(
            policies,
            request,
            action,
            resource_type,
            resource_id,
            attributes,
        )?;
        Self::require_allow(decision)
    }

    fn require_allow(decision: PolicyDecision) -> Result<(), AppError> {
        if decision == PolicyDecision::Deny {
            return Err(AppError::Forbidden("Access denied".to_string()));
        }
        Ok(())
    }
    fn scope_gate(
        request_context: &RequestContext,
        action: &Action,
        resource_type: &ResourceType,
        resource_id: Option<&str>,
    ) -> Result<bool, AppError> {
        if let Some(reason) = AccessControlService::<U, R, P>::token_scope_denial_reason(
            request_context,
            action,
            resource_type,
            resource_id,
        ) {
            return Err(AppError::Forbidden(reason.to_string()));
        }
        Ok(request_context.auth_method == "playbook_job_token")
    }
}

impl PolicyEvaluationService<SqlxUserRepository, SqlxRoleRepository, SqlxPolicyRepository> {
    pub async fn ensure_access_with_attributes_on_connection(
        &self,
        connection: &mut sqlx::PgConnection,
        request_context: &RequestContext,
        action: Action,
        resource_type: ResourceType,
        resource_id: Option<&str>,
        attributes: Option<HashMap<String, serde_json::Value>>,
    ) -> Result<(), AppError> {
        if Self::scope_gate(request_context, &action, &resource_type, resource_id)? {
            return Ok(());
        }
        let decision = self
            .access_control
            .check_access_with_attributes_on_connection(
                connection,
                request_context,
                action,
                resource_type,
                resource_id,
                attributes,
            )
            .await?;
        if decision == PolicyDecision::Deny {
            return Err(AppError::Forbidden("Access denied".to_string()));
        }
        Ok(())
    }
}
