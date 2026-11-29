//! Per-request target visibility of the public audit read.
//!
//! Audit events record the identity of an inventory row at event time. A reader
//! denied that row must not learn it from a page, a total, a search match, a
//! target suggestion or a direct read, so the route resolves the caller's typed
//! `Read × Inventory` projection here and hands the repository ONE descriptor
//! used by list, count, lookup and detail.
//!
//! Per-type compilation is the canonical object-reference projection in
//! `association_access`: declared attribute keys become the supported facets and
//! Device/VirtualMachine rows also require the connection-target predicate the
//! host lists apply. Sync job targets instead use the addressed policy on
//! their persisted sources; SQL matches only the approved source pairs.
//!
//! A recorded target outside the inventory model keeps its own read owner: a
//! connection-config record is visible only to a caller the config record routes
//! would serve, never to an audit grant alone.

use std::collections::{BTreeSet, HashMap};

use crate::api::connection_target_visibility::{
    InventoryReadPolicyContext, resolve_inventory_read_context,
};
use crate::api::rest::routes::inventory::association_access::{
    HostVisibility, resolve_inventory_type_read_predicate,
};
use crate::api::rest::routes::sources::source_policy_target;
use crate::app::AppState;
use crate::contexts::sync::domain::sync_job::SYNC_JOB_AUDIT_TARGET_TYPE;
use piping_inventory_domain::access_control::application::PolicyEvaluationServiceType;
use piping_inventory_domain::access_control::domain::{
    Action, ResourceType, VisibilityPredicate, validate_constraints,
};
use piping_inventory_domain::audit::infrastructure::persistence::{
    AuditSyncJobCandidates, AuditTargetHost, AuditTargetRule, AuditTargetScope,
    AuditTargetVisibility,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::content_type::{self, ContentTypeDef};
use piping_inventory_domain::secrets::application::consumer_type::INVENTORY_FHRP_GROUP_CONSUMER_TYPE;
use piping_inventory_domain::shared::request_context::RequestContext;

/// Recorded target types that name one inventory row by a semantic name instead
/// of the generic `inventory:<token>` form. Every entry is a spelling a public
/// emitter actually writes: `device`/`virtual_machine`/`tenant` are resolved by
/// the existing audit label projection, and the FHRP entry is the secret-field
/// consumer type of the auth-key reveal
/// (`api/rest/routes/inventory/ipam/fhrp_auth_key.rs`), whose usage binding
/// already resolves that consumer type to the `ipam_fhrpgroup` row. The value is
/// always a canonical content-type registry token, so `registered_definition`
/// fails the read closed if a token ever stops being registered. No other bare
/// name and no user-controlled identifier is resolved: a recorded target type
/// outside this table is not an inventory identity and stays untouched.
const INVENTORY_TARGET_NAMES: &[(&str, &str)] = &[
    ("device", "dcim.device"),
    ("virtual_machine", "virtualization.virtualmachine"),
    ("tenant", "tenancy.tenant"),
    (INVENTORY_FHRP_GROUP_CONSUMER_TYPE, "ipam.fhrpgroup"),
];

const DEVICE_TOKEN: &str = "dcim.device";
const VIRTUAL_MACHINE_TOKEN: &str = "virtualization.virtualmachine";

/// Recorded target type of a connection-config record. Its read is a
/// `ConfigContext` administrative surface, not an inventory row, so the audit
/// read must apply that separate decision instead of inventing an inventory
/// facet for it.
const CONNECTION_CONFIG_RECORD_TARGET_TYPE: &str = "connection_config:record";

/// The target scope of one public audit read, or `None` when the caller's
/// projection hides nothing (no SQL is emitted for an unrestricted reader).
pub(crate) async fn resolve_audit_target_visibility(
    state: &AppState,
    context: &RequestContext,
    sync_job_candidates: AuditSyncJobCandidates<'_>,
) -> Result<Option<AuditTargetVisibility>, AppError> {
    let policy_context = resolve_inventory_read_context(state, context).await?;
    let mut tokens: BTreeSet<String> = BTreeSet::new();
    for (_, token) in INVENTORY_TARGET_NAMES {
        tokens.insert((*token).to_owned());
    }
    tokens.insert(DEVICE_TOKEN.to_owned());
    tokens.insert(VIRTUAL_MACHINE_TOKEN.to_owned());
    // Every registered public inventory type can be recorded as
    // `inventory:<token>`; admin-owned models are registered for label
    // resolution only and carry no Inventory read grant.
    for definition in content_type::CONTENT_TYPES {
        let token = definition.token();
        if content_type::inventory_type_policy(&token).is_some() {
            tokens.insert(token);
        }
    }

    let mut predicates: HashMap<String, VisibilityPredicate> = HashMap::new();
    let mut host_visibility = HostVisibility::default();
    for token in &tokens {
        let predicate = match resolve_inventory_type_read_predicate(
            state,
            context,
            &policy_context,
            &mut host_visibility,
            token,
        )
        .await
        {
            Ok(predicate) => predicate,
            // A stored constraint this row projection cannot represent is
            // hidden, not guessed and not a refusal of the whole collection:
            // refusing would also drop non-inventory compliance events. No
            // constraint value reaches the log.
            Err(error) => {
                tracing::warn!(
                    event = "audit.target_visibility.unrepresentable",
                    content_type = token.as_str(),
                    error = %error,
                    "Audit target scope hides one inventory type"
                );
                VisibilityPredicate::Never
            }
        };
        predicates.insert(token.clone(), predicate);
    }

    let mut rules = Vec::new();
    for (target_type, token) in INVENTORY_TARGET_NAMES {
        rules.push(AuditTargetRule::new(
            *target_type,
            AuditTargetScope::Row {
                definition: registered_definition(token)?,
                predicate: compiled_predicate(&predicates, token)?,
            },
        ));
    }
    for definition in content_type::CONTENT_TYPES {
        let token = definition.token();
        let Some(compiled) = predicates.get(&token) else {
            continue;
        };
        rules.push(AuditTargetRule::new(
            format!("inventory:{token}"),
            AuditTargetScope::Row {
                definition,
                predicate: compiled.clone(),
            },
        ));
    }
    let host = |token: &str| -> Result<AuditTargetHost, AppError> {
        Ok(AuditTargetHost {
            definition: registered_definition(token)?,
            predicate: compiled_predicate(&predicates, token)?,
        })
    };
    let device = host(DEVICE_TOKEN)?;
    let virtual_machine = host(VIRTUAL_MACHINE_TOKEN)?;
    rules.push(AuditTargetRule::new(
        "connection_target",
        AuditTargetScope::Host {
            device: device.clone(),
            virtual_machine: virtual_machine.clone(),
        },
    ));
    rules.push(AuditTargetRule::new(
        "connection_session",
        AuditTargetScope::Session {
            device,
            virtual_machine,
        },
    ));
    // A recorded connection-config record is only readable through the record
    // routes' own guard. Reuse that exact decision: allowed keeps the event in
    // the unrestricted path, denied hides every recorded record target from the
    // page, its total, its search matches, the target lookup and a direct read,
    // and any other resolution failure is propagated rather than widened.
    match crate::api::rest::routes::connection_config::ensure_config_read(state, context).await {
        Ok(()) => {}
        Err(AppError::Forbidden(_)) => rules.push(AuditTargetRule::new(
            CONNECTION_CONFIG_RECORD_TARGET_TYPE,
            AuditTargetScope::Never,
        )),
        Err(error) => return Err(error),
    }
    rules.push(AuditTargetRule::new(
        SYNC_JOB_AUDIT_TARGET_TYPE,
        resolve_sync_job_scope(state, context, &policy_context, sync_job_candidates).await?,
    ));
    let visibility = AuditTargetVisibility::new(rules);
    Ok(visibility.hides_anything().then_some(visibility))
}

async fn resolve_sync_job_scope(
    state: &AppState,
    context: &RequestContext,
    policy_context: &InventoryReadPolicyContext,
    candidates: AuditSyncJobCandidates<'_>,
) -> Result<AuditTargetScope, AppError> {
    // A dispatcher override for one object cannot authorize an audit collection.
    if context.api_token_scope_resource_override.is_some() {
        return Ok(AuditTargetScope::Never);
    }
    let policies = policy_context.policies();
    match PolicyEvaluationServiceType::ensure_access_with_resolved_policies(
        policies,
        context,
        Action::Read,
        ResourceType::Inventory,
        None,
        None,
    ) {
        Ok(()) => {}
        Err(AppError::Forbidden(_)) => return Ok(AuditTargetScope::Never),
        Err(error) => return Err(error),
    }

    let mut conditional = false;
    for constraints in policies
        .iter()
        .filter(|policy| {
            policy.actions.contains(&Action::Read)
                && policy.resource_types.contains(&ResourceType::Inventory)
        })
        .filter_map(|policy| policy.constraints.as_ref())
    {
        // The evaluator skips an unknown condition even on a deny policy.
        if validate_constraints(constraints).is_err() {
            return Ok(AuditTargetScope::Never);
        }
        conditional = true;
    }
    if !conditional {
        // Global Read requires a type-wide allow and no deny. With no
        // constraints or scope override, that decision covers every source.
        return Ok(AuditTargetScope::SyncJobSource {
            readable_pairs: None,
        });
    }

    let pairs = state
        .repositories
        .audit
        .sync_job_source_pairs(SYNC_JOB_AUDIT_TARGET_TYPE, candidates)
        .await?;
    let mut readable_pairs = Vec::new();
    for (provider_id, domain_id) in pairs {
        let (resource, attributes) = source_policy_target(provider_id, Some(domain_id));
        match PolicyEvaluationServiceType::ensure_access_with_resolved_policies(
            policies,
            context,
            Action::Read,
            ResourceType::Inventory,
            Some(&resource),
            attributes,
        ) {
            Ok(()) => readable_pairs.push((provider_id, domain_id)),
            Err(AppError::Forbidden(_)) => {}
            Err(error) => return Err(error),
        }
    }
    if readable_pairs.is_empty() {
        Ok(AuditTargetScope::Never)
    } else {
        Ok(AuditTargetScope::SyncJobSource {
            readable_pairs: Some(readable_pairs),
        })
    }
}

fn registered_definition(token: &str) -> Result<&'static ContentTypeDef, AppError> {
    content_type::by_token(token).ok_or_else(|| {
        AppError::Internal(format!("Inventory content type {token} is unregistered"))
    })
}

fn compiled_predicate(
    predicates: &HashMap<String, VisibilityPredicate>,
    token: &str,
) -> Result<VisibilityPredicate, AppError> {
    predicates
        .get(token)
        .cloned()
        .ok_or_else(|| AppError::Internal(format!("Inventory content type {token} is unscoped")))
}
