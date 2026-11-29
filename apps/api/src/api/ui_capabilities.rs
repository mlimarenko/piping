//! Presentation metadata for non-filtered and single-instance UI surfaces.
//!
//! [`resolve_ui_capabilities`] asks the same entry/global question each owning
//! REST route already asks, through the canonical authorization entry points
//! ([`permission_helpers`](crate::api::permission_helpers) and the audit
//! collection guard). It never authorizes a request and it does not replace the
//! any-object `effective_authorization` grid: it only reports which of those
//! decisions the current request actually passes.
//!
//! Two rules keep this from becoming a second policy engine:
//!
//! - every entry reuses a route's deciding guard (or a guard extracted from it),
//!   so PAT scope ceilings, principal resolution, deny-override and constraint
//!   evaluation are owned by one implementation;
//! - only a `Forbidden` verdict means "unavailable". A policy-resolution or
//!   query failure propagates, so the session response fails instead of
//!   silently presenting fewer entries.
//!
//! Composite entries mirror composite route guards: `Update × BACKUP` means the
//! full restore authority (backup update + policy and role management), and
//! `ProxyNode` create/update/delete include the global secret-variable guard the
//! node and assignment mutations also enforce. Plain reads stay plain.
//!
//! Object-scoped CRUD rows are deliberately absent. A collection-level verdict
//! cannot represent every row; the existing any-object `capabilities` grid stays
//! the affordance hint for those, and filtered inventory lists keep their typed
//! any-object read model.

use crate::api::permission_helpers::{
    ensure_access, ensure_branding_access, ensure_full_backup_restore_access,
    ensure_inventory_collection_access, ensure_keycloak_settings_access,
    ensure_proxy_node_administration, ensure_settings_access,
};
use crate::app::AppState;
use piping_inventory_domain::access_control::application::Capability;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::audit::application::ensure_audit_collection_access;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::shared::request_context::RequestContext;

/// Map one guard verdict to UI availability. A denial hides the entry; every
/// other error is a real failure and must not be flattened into "unavailable".
fn available(verdict: Result<(), AppError>) -> Result<bool, AppError> {
    match verdict {
        Ok(()) => Ok(true),
        Err(AppError::Forbidden(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

async fn push_collection_entry(
    capabilities: &mut Vec<Capability>,
    state: &AppState,
    request_context: &RequestContext,
    action: Action,
    resource_type: ResourceType,
) -> Result<(), AppError> {
    if available(
        ensure_access(
            state,
            request_context,
            action.clone(),
            resource_type.clone(),
        )
        .await,
    )? {
        capabilities.push(Capability {
            action,
            resource_type,
        });
    }
    Ok(())
}

/// Resolve the current request's exact entry/global UI decisions.
///
/// The returned order is stable (collection entries, instance identities, audit)
/// so consumers can compare or snapshot it without sorting.
pub(crate) async fn resolve_ui_capabilities(
    state: &AppState,
    request_context: &RequestContext,
) -> Result<Vec<Capability>, AppError> {
    let mut capabilities = Vec::new();

    // Access-control collections: the list handlers guard these with a
    // collection-wide `Read` (`ensure_access(..., None)`).
    push_collection_entry(
        &mut capabilities,
        state,
        request_context,
        Action::Read,
        ResourceType::User,
    )
    .await?;
    push_collection_entry(
        &mut capabilities,
        state,
        request_context,
        Action::Read,
        ResourceType::Group,
    )
    .await?;
    push_collection_entry(
        &mut capabilities,
        state,
        request_context,
        Action::Read,
        ResourceType::Role,
    )
    .await?;
    push_collection_entry(
        &mut capabilities,
        state,
        request_context,
        Action::Read,
        ResourceType::Policy,
    )
    .await?;

    // The native inventory catalogue uses the bare Inventory read guard.
    push_collection_entry(
        &mut capabilities,
        state,
        request_context,
        Action::Read,
        ResourceType::Inventory,
    )
    .await?;

    // Saved selection preview (`/api/v1/sync/mapping-configurations/{id}/selection-preview`)
    // and the live sample record (`/api/v1/providers/{id}/sample-record`) both ask
    // for collection-wide inventory `Execute` before they observe a provider. The
    // preview calls this exact collection guard, which requires a global grant; the
    // live sample asks the same collection-only question through the bare type check
    // and additionally needs collection `Read`, already an entry above. This stays an
    // availability hint: both routes keep their own per-provider address check.
    if available(ensure_inventory_collection_access(state, request_context, Action::Execute).await)?
    {
        capabilities.push(Capability {
            action: Action::Execute,
            resource_type: ResourceType::Inventory,
        });
    }

    // Playbook setup workspaces: every list handler (`/api/v1/playbooks/...`)
    // requires an authenticated user and guards the bare resource type with
    // `Read` and no resource id, so the whole collection — not one row — is the
    // question. A row-scoped grant therefore stays an any-object capability and
    // is not an entry. The handlers perform no row filtering, so this reuses
    // their exact `ensure_access(..., None)` decision instead of a new guard.
    for resource_type in [
        ResourceType::PlaybookProject,
        ResourceType::PlaybookJobTemplate,
        ResourceType::PlaybookExecutionEnvironment,
        ResourceType::PlaybookRunGroup,
        ResourceType::PlaybookTargetSet,
        ResourceType::PlaybookAssignment,
        ResourceType::PlaybookSchedule,
        ResourceType::ServicePrincipal,
    ] {
        push_collection_entry(
            &mut capabilities,
            state,
            request_context,
            Action::Read,
            resource_type,
        )
        .await?;
    }

    // License: `/api/v1/license/state` and `health/details` need `Read`,
    // activate/refresh need `Update`, all against the bare `License` type.
    push_collection_entry(
        &mut capabilities,
        state,
        request_context,
        Action::Read,
        ResourceType::License,
    )
    .await?;
    push_collection_entry(
        &mut capabilities,
        state,
        request_context,
        Action::Update,
        ResourceType::License,
    )
    .await?;

    // Backup: export needs `Read`; restore needs the composite restore
    // authority (backup update + policy and role management), because a restore
    // replaces the RBAC tables themselves. Exporting secrets is the exact global
    // `Secret × SecretVariable` guard, independent of restore.
    push_collection_entry(
        &mut capabilities,
        state,
        request_context,
        Action::Read,
        ResourceType::Backup,
    )
    .await?;
    if available(ensure_full_backup_restore_access(state, request_context).await)? {
        capabilities.push(Capability {
            action: Action::Update,
            resource_type: ResourceType::Backup,
        });
    }
    push_collection_entry(
        &mut capabilities,
        state,
        request_context,
        Action::Secret,
        ResourceType::SecretVariable,
    )
    .await?;

    // Webhook subscriptions: every handler guards the bare collection.
    for action in [Action::Read, Action::Create, Action::Update, Action::Delete] {
        push_collection_entry(
            &mut capabilities,
            state,
            request_context,
            action,
            ResourceType::Webhook,
        )
        .await?;
    }

    // Monitoring configuration: list/read and the CRUD handlers all guard the
    // bare `Monitoring` collection.
    for action in [Action::Read, Action::Create, Action::Update, Action::Delete] {
        push_collection_entry(
            &mut capabilities,
            state,
            request_context,
            action,
            ResourceType::Monitoring,
        )
        .await?;
    }

    // Proxy nodes: list/get use the plain collection READ. Node and assignment
    // mutations use the composite administration guard (base action + global
    // `Secret × SecretVariable`), so a type-level ProxyNode grant alone is not
    // advertised as administration authority. Target-object assignment surfaces
    // keep their per-target ConnectionTarget guard and are not entries here.
    push_collection_entry(
        &mut capabilities,
        state,
        request_context,
        Action::Read,
        ResourceType::ProxyNode,
    )
    .await?;
    for action in [Action::Create, Action::Update, Action::Delete] {
        if available(
            ensure_proxy_node_administration(state, request_context, action.clone()).await,
        )? {
            capabilities.push(Capability {
                action,
                resource_type: ResourceType::ProxyNode,
            });
        }
    }

    // Instance settings and Keycloak both key the `settings` resource identity;
    // branding keys `branding`.
    for action in [Action::Read, Action::Update] {
        if available(ensure_settings_access(state, request_context, action.clone()).await)? {
            capabilities.push(Capability {
                action: action.clone(),
                resource_type: ResourceType::Settings,
            });
        }
        if available(ensure_keycloak_settings_access(state, request_context, action.clone()).await)?
        {
            capabilities.push(Capability {
                action,
                resource_type: ResourceType::Keycloak,
            });
        }
    }
    for action in [Action::Read, Action::Update] {
        if available(ensure_branding_access(state, request_context, action.clone()).await)? {
            capabilities.push(Capability {
                action,
                resource_type: ResourceType::Branding,
            });
        }
    }

    // The audit log is a global collection: a scoped `ViewAudit` grant is not an
    // entry, so reuse the audit owner's global guard (token scope, deny veto and
    // global-resource requirement) instead of a bare policy check.
    if available(
        ensure_audit_collection_access(&state.services.access_control, request_context).await,
    )? {
        capabilities.push(Capability {
            action: Action::ViewAudit,
            resource_type: ResourceType::AuditEvent,
        });
    }

    Ok(capabilities)
}
