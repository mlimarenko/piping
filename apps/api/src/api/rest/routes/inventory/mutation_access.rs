//! Request adapter for [`InventoryMutationAuthorizer`].
//!
//! This is the one place a public Inventory writer turns a request context into
//! object-level policy decisions. It resolves the caller's policies, roles,
//! groups and account state through the connection that already holds the
//! writer's graph/row locks, so authority committed while the writer waited is
//! observed before any domain write. A personal API token is re-read and its
//! current scopes replace the request snapshot before a second evaluation, so a
//! revoked or narrowed token cannot keep an old capability through a lock wait.
//! A playbook job token is revalidated by the playbooks owner on the same locked
//! connection (token lifecycle, live run/group, active sandbox owner, current
//! scopes) and stays scope-only: no user identity or Inventory policy leg is
//! synthesized for it.

use std::collections::{BTreeSet, HashMap};

use futures_util::future::BoxFuture;
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::api::connection_authz_attributes::connection_target_authz_attributes;
use crate::api::middleware::auth::inventory_job_token_scope_contexts;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::application::InventoryMutationAuthorizer;
use piping_inventory_domain::inventory::application::connection_target_authorization::resolve_typed_connection_target_authorization_facets;
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::domain::native::dataflow::DataflowEndpoint;
use piping_inventory_domain::shared::request_context::{ApiTokenScopeContext, RequestContext};

/// Borrowed request authority for one mutation path.
pub(crate) struct MutationAccess<'a> {
    state: &'a AppState,
    context: &'a RequestContext,
}

fn validate_projection(attributes: &HashMap<String, Value>) -> Result<(), AppError> {
    let token = attributes
        .get("object_type")
        .and_then(Value::as_str)
        .filter(|token| content_type::by_token(token).is_some())
        .ok_or_else(|| {
            AppError::Internal("Inventory mutation projection has no registered type".into())
        })?;
    let keys = content_type::inventory_type_attribute_keys(token).unwrap_or_default();
    if keys.iter().any(|key| !attributes.contains_key(*key)) {
        return Err(AppError::Internal(
            "Inventory mutation projection omits declared attributes".into(),
        ));
    }
    Ok(())
}

impl<'a> MutationAccess<'a> {
    pub(crate) fn new(state: &'a AppState, context: &'a RequestContext) -> Self {
        Self { state, context }
    }

    /// Revalidate the middleware-authenticated job binding on the writer's
    /// locked connection, then enforce the CURRENT scope ceiling.
    ///
    /// Job tokens stay scope-only: this never synthesizes a user identity and
    /// never evaluates an Inventory policy leg. Middleware already proved the
    /// opaque token id/run/target binding carried by the request context; the
    /// playbook owner rechecks that exact binding, token lifecycle, live run,
    /// run group and active sandbox owner, and returns the current scopes.
    async fn authorize_current_job_binding(
        &self,
        connection: &mut PgConnection,
        action: Action,
        resource_type: ResourceType,
        resource: &str,
        attributes: HashMap<String, Value>,
    ) -> Result<(), AppError> {
        let binding = self
            .context
            .playbook_job_binding
            .as_ref()
            .ok_or_else(|| AppError::Auth("TOKEN_INVALID".to_string()))?;
        let token = self
            .state
            .services
            .playbooks
            .revalidate_current_job_binding(connection, binding, chrono::Utc::now())
            .await?;
        let mut current = self.context.clone();
        current.api_token_scopes = inventory_job_token_scope_contexts(&token.scopes);
        self.state
            .services
            .policy_evaluation
            .ensure_access_with_attributes_on_connection(
                connection,
                &current,
                action,
                resource_type,
                Some(resource),
                Some(attributes),
            )
            .await
    }

    /// The one current-authority decision shared by the Inventory object leg and
    /// the connection-target leg. Both resolve the caller's policies, roles,
    /// groups, account state and token scopes on the writer's connection, so a
    /// revoke committed while the writer waited is observed before any write.
    async fn decide(
        &self,
        connection: &mut PgConnection,
        action: Action,
        resource_type: ResourceType,
        resource: String,
        attributes: HashMap<String, Value>,
    ) -> Result<(), AppError> {
        if self.context.auth_method == "playbook_job_token" {
            return self
                .authorize_current_job_binding(
                    connection,
                    action,
                    resource_type,
                    &resource,
                    attributes,
                )
                .await;
        }
        self.state
            .services
            .policy_evaluation
            .ensure_access_with_attributes_on_connection(
                connection,
                self.context,
                action.clone(),
                resource_type.clone(),
                Some(&resource),
                Some(attributes.clone()),
            )
            .await?;
        if self.context.auth_method == "api_token" {
            let token_id = self
                .context
                .api_token_id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok())
                .ok_or_else(|| AppError::Auth("Invalid API token identity".into()))?;
            let user_id = self.context.require_authenticated_user_id()?;
            let token = self
                .state
                .services
                .user_api_tokens
                .ensure_current_by_id_on_connection(
                    connection,
                    token_id,
                    user_id,
                    chrono::Utc::now(),
                )
                .await?;
            let mut current = self.context.clone();
            current.api_token_scopes = token
                .scopes
                .iter()
                .map(ApiTokenScopeContext::from)
                .collect();
            current.api_token_scope_resource_override = None;
            self.state
                .services
                .policy_evaluation
                .ensure_access_with_attributes_on_connection(
                    connection,
                    &current,
                    action,
                    resource_type,
                    Some(&resource),
                    Some(attributes),
                )
                .await?;
        }
        Ok(())
    }
}

impl InventoryMutationAuthorizer for MutationAccess<'_> {
    fn authorize<'a>(
        &'a mut self,
        connection: &'a mut PgConnection,
        action: Action,
        id: Uuid,
        attributes: Value,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            let attributes: HashMap<String, Value> = serde_json::from_value(attributes)?;
            validate_projection(&attributes)?;
            self.decide(
                connection,
                action,
                ResourceType::Inventory,
                format!("inventory:{id}"),
                attributes,
            )
            .await
        })
    }

    /// The `Read × CONNECTION_TARGET` ceiling of one persisted Device or
    /// VirtualMachine, resolved from the canonical typed host facets on the
    /// writer's own connection and evaluated through the same current-authority
    /// path as the Inventory leg.
    ///
    /// The caller states the typed host it attached; a non-host type is refused by
    /// the facet resolver and never guessed from the id. A host that does not
    /// resolve is a validation refusal, never a grant.
    fn authorize_connection_target<'a>(
        &'a mut self,
        connection: &'a mut PgConnection,
        action: Action,
        host: DataflowEndpoint,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            let facets = resolve_typed_connection_target_authorization_facets(
                connection,
                &BTreeSet::from([host.clone()]),
            )
            .await?;
            let facets = facets
                .get(&host)
                .ok_or_else(|| AppError::Validation("Connection target does not exist".into()))?;
            self.decide(
                connection,
                action,
                ResourceType::ConnectionTarget,
                format!("connection_target:{}", host.object_id),
                connection_target_authz_attributes(facets, None),
            )
            .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn incomplete_mutation_projection_fails_closed_instead_of_dropping_a_deny_key() {
        let mut attributes: HashMap<String, Value> = serde_json::from_value(json!({
            "object_type": "dcim.site", "tenant_id": null,
        }))
        .unwrap();
        assert!(validate_projection(&attributes).is_err());
        attributes.insert("status".into(), json!("active"));
        assert!(validate_projection(&attributes).is_ok());
    }

    #[test]
    fn mutation_projection_must_name_a_registered_type() {
        for value in [json!({}), json!({"object_type": "dcim.not_registered"})] {
            let attributes = serde_json::from_value(value).unwrap();
            assert!(validate_projection(&attributes).is_err());
        }
    }
}
