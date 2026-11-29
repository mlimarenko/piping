//! Helpers for mapping request intents to policy actions, plus the single
//! authorization entry point every route handler funnels through.

use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::shared::request_context::RequestContext;

/// Enforce an access-control policy for `request_context` against a resource.
///
/// This is the one place route handlers reach the policy engine, so the
/// authorization contract lives in a single spot rather than being copy-pasted
/// into every route module. It reads the cached [`AppState::services`] policy
/// evaluator directly — do not route this through the `build_*` alias getters,
/// which merely clone the same `Arc`.
///
/// Pass `resource_id` when the policy is scoped to a specific object; use
/// [`ensure_access`] when it is not. `None` means collection-wide authority,
/// never an "any object" capability probe: object-scoped grants cannot satisfy
/// it.
pub(crate) async fn ensure_access_with_resource(
    state: &AppState,
    request_context: &RequestContext,
    action: Action,
    resource_type: ResourceType,
    resource_id: Option<&str>,
) -> Result<(), AppError> {
    state
        .services
        .policy_evaluation
        .ensure_access(request_context, action, resource_type, resource_id)
        .await
}

/// Enforce an access-control policy that is not scoped to a specific object id.
///
/// This is a collection-wide check: it names no object, so only a policy that
/// covers the whole resource type (no `resources`, `*`, or `<type>:*`) can
/// grant it. An object-scoped grant is a capability on that object and cannot
/// authorize the collection; routes that mutate one object must pass its id
/// through [`ensure_access_with_resource`]. An object-scoped Deny still vetoes
/// the collection because no id proves the operation is outside its scope.
///
/// Thin convenience over [`ensure_access_with_resource`] with `resource_id` set
/// to `None`.
pub(crate) async fn ensure_access(
    state: &AppState,
    request_context: &RequestContext,
    action: Action,
    resource_type: ResourceType,
) -> Result<(), AppError> {
    ensure_access_with_resource(state, request_context, action, resource_type, None).await
}

/// Enforce the instance-settings guard (`Settings` × the `settings` identity).
///
/// Instance-default settings routes and UI metadata share this resource id.
pub(crate) async fn ensure_settings_access(
    state: &AppState,
    request_context: &RequestContext,
    action: Action,
) -> Result<(), AppError> {
    ensure_access_with_resource(
        state,
        request_context,
        action,
        ResourceType::Settings,
        Some("settings"),
    )
    .await
}

/// Enforce the OIDC/Keycloak settings guard (`Keycloak` × `settings`).
///
/// `GET`/`PUT /api/v1/admin/auth/oidc/settings` own this exact scope; the
/// `test-connection` probe uses its own id and is deliberately not this guard.
pub(crate) async fn ensure_keycloak_settings_access(
    state: &AppState,
    request_context: &RequestContext,
    action: Action,
) -> Result<(), AppError> {
    ensure_access_with_resource(
        state,
        request_context,
        action,
        ResourceType::Keycloak,
        Some("settings"),
    )
    .await
}

/// Enforce the instance-branding guard (`Branding` × the `branding` identity).
///
/// `PUT /api/v1/instance/branding` is the mutation owner; the public `GET`
/// carries no policy check. The UI metadata additionally asks the same guard
/// for `Read` because the existing view gate admits `READ | UPDATE`.
pub(crate) async fn ensure_branding_access(
    state: &AppState,
    request_context: &RequestContext,
    action: Action,
) -> Result<(), AppError> {
    ensure_access_with_resource(
        state,
        request_context,
        action,
        ResourceType::Branding,
        Some("branding"),
    )
    .await
}

/// Enforce the full-backup restore authority composite.
///
/// A restore replaces whole tables, including the RBAC policies, roles and
/// identities that decide who may administer the instance, so the route requires
/// `Update × BACKUP` plus explicit policy and role management. The import handler
/// and the UI restore entry call this one guard; the guard itself is unchanged.
pub(crate) async fn ensure_full_backup_restore_access(
    state: &AppState,
    request_context: &RequestContext,
) -> Result<(), AppError> {
    ensure_access(state, request_context, Action::Update, ResourceType::Backup).await?;
    ensure_access(
        state,
        request_context,
        Action::ManagePolicies,
        ResourceType::Policy,
    )
    .await?;
    ensure_access(
        state,
        request_context,
        Action::ManageRoles,
        ResourceType::Role,
    )
    .await
}

/// Enforce proxy-node administration: the requested `ProxyNode` action plus
/// global `Secret × SecretVariable` authority.
///
/// Collection node/assignment mutations use this composite because a routing
/// administrator chooses where future resolved credentials go. Proxy-node
/// `Read` (list/get) and the target-object assignment surfaces use their own
/// guards and are not widened by it.
pub(crate) async fn ensure_proxy_node_administration(
    state: &AppState,
    request_context: &RequestContext,
    action: Action,
) -> Result<(), AppError> {
    ensure_access(state, request_context, action, ResourceType::ProxyNode).await?;
    ensure_access(
        state,
        request_context,
        Action::Secret,
        ResourceType::SecretVariable,
    )
    .await
}

/// Enforce collection-wide inventory access without promoting object grants.
pub(crate) async fn ensure_inventory_collection_access(
    state: &AppState,
    request_context: &RequestContext,
    action: Action,
) -> Result<(), AppError> {
    state
        .services
        .policy_evaluation
        .ensure_inventory_collection_access(request_context, action)
        .await
}

/// Resolve secret field permission action by intent.
///
/// Every supported field mutation requires `UPDATE`; value reveal is a separate surface.
pub fn secret_field_action_for_intent(intent: &str) -> Option<Action> {
    piping_inventory_domain::secrets::application::SecretFieldIntent::parse(intent)
        .ok()
        .map(|_| Action::Update)
}

#[cfg(test)]
mod tests {
    use super::secret_field_action_for_intent;
    use piping_inventory_domain::access_control::domain::Action;

    #[test]
    fn maps_secret_field_edit_intents_to_update_action() {
        for intent in ["set", "rotate", "clear"] {
            assert_eq!(secret_field_action_for_intent(intent), Some(Action::Update));
        }
    }

    #[test]
    fn rejects_unknown_secret_field_intent() {
        for intent in ["reveal", "convert_to_plain", "unknown"] {
            assert_eq!(secret_field_action_for_intent(intent), None);
        }
    }
}
