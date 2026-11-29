//! Authorization for inventory association targets and their label projections.

use std::collections::HashMap;
use uuid::Uuid;

use crate::api::connection_target_visibility::{
    ConnectionTargetVisibility, InventoryReadPolicyContext, InventoryReadVisibility,
    combine_inventory_and_connection_visibility, resolve_inventory_connection_target_visibility,
    resolve_inventory_read_context,
};
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::access_control::domain::{Facet, VisibilityPredicate};
use piping_inventory_domain::inventory::domain::ObjectRef;
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::content_type_lookup::lookup_content_type_id;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    FhrpGroupRepository, InterfaceRepository, IpAddressRepository, VmInterfaceRepository,
};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;
use sqlx::Row;

/// Evaluate the requested action with persisted target attributes and the
/// canonical policy service, including its API-token scope ceiling.
pub(crate) async fn ensure_association_target_access(
    state: &AppState,
    context: &RequestContext,
    action: Action,
    object_type: &str,
    id: Uuid,
) -> Result<(), AppError> {
    let target = match object_type {
        "ipam.fhrpgroup" => state
            .repositories
            .fhrp_groups
            .get_by_id(id)
            .await?
            .map(serde_json::to_value)
            .transpose()?,
        "dcim.interface" => state
            .repositories
            .interfaces
            .get_by_id(id)
            .await?
            .map(|row| {
                serde_json::json!({
                    "id": row.id, "device_id": row.device_id, "name": row.name,
                    "label": row.label, "description": row.description, "type": row.type_,
                    "enabled": row.enabled, "mgmt_only": row.mgmt_only,
                })
            }),
        "virtualization.vminterface" => state.repositories.vm_interfaces.get_by_id(id).await?.map(
            |row| {
                serde_json::json!({
                    "id": row.id, "virtual_machine_id": row.virtual_machine_id, "name": row.name,
                    "enabled": row.enabled, "mtu": row.mtu, "mode": row.mode,
                    "description": row.description,
                })
            },
        ),
        "ipam.ipaddress" => state
            .repositories
            .ip_addresses
            .get_by_id(id)
            .await?
            .map(|row| {
                serde_json::json!({
                    "id": row.id, "address": row.address, "status": row.status, "role": row.role,
                    "dns_name": row.dns_name, "description": row.description,
                    "assigned_object_id": row.assigned_object_id,
                    "assigned_object_type_id": row.assigned_object_type_id,
                    "tenant_id": row.tenant_id, "vrf_id": row.vrf_id,
                })
            }),
        _ => {
            return Err(AppError::Validation(
                "Unsupported association target type".into(),
            ));
        }
    }
    .ok_or_else(|| {
        if action == Action::Read {
            AppError::NotFound("Association target not found".into())
        } else {
            AppError::Validation("Association target does not exist for its type".into())
        }
    })?;
    let mut attributes: HashMap<String, serde_json::Value> = serde_json::from_value(target)?;
    attributes.insert("object_type".into(), serde_json::json!(object_type));
    state
        .services
        .policy_evaluation
        .ensure_access_with_attributes(
            context,
            action,
            ResourceType::Inventory,
            Some(&format!("inventory:{id}")),
            Some(attributes),
        )
        .await
}

/// The connection-target leg shared by every host-type projection of one
/// request. It is resolved at most once, so a batch of Device/VirtualMachine
/// references (and the audit target rules) pay for one policy resolution and
/// every host projection of that request sees the same predicate.
#[derive(Default)]
pub(crate) struct HostVisibility {
    resolved: Option<Option<VisibilityPredicate>>,
}

impl HostVisibility {
    pub(crate) fn from_decision(visibility: ConnectionTargetVisibility) -> Self {
        Self {
            resolved: Some(visibility.into_filter()),
        }
    }

    /// The `Read × CONNECTION_TARGET` row filter of this request, or `None`
    /// when it admits every host row.
    pub(crate) async fn resolve(
        &mut self,
        state: &AppState,
        context: &RequestContext,
    ) -> Result<Option<VisibilityPredicate>, AppError> {
        if let Some(resolved) = self.resolved.as_ref() {
            return Ok(resolved.clone());
        }
        let resolved = resolve_inventory_connection_target_visibility(state, context)
            .await?
            .into_filter();
        self.resolved = Some(resolved.clone());
        Ok(resolved)
    }
}

/// The typed `Read × Inventory` row predicate of one canonical content type.
///
/// This is the one per-type projection owner for object-reference labels: the
/// type's declared attribute keys become the supported facets, a missing
/// Inventory read grant is the constant `Never`, and a Device or
/// VirtualMachine row is additionally a connection target, so the
/// connection-target predicate the host lists apply is ANDed in — from the
/// caller's shared [`HostVisibility`], never re-resolved per type. An ambiguous
/// or unrepresentable stored constraint stays an error: the caller decides
/// whether it is a refused request or a hidden row, and no caller may turn it
/// into an unrestricted projection.
pub(crate) async fn resolve_inventory_type_read_predicate(
    state: &AppState,
    context: &RequestContext,
    policy_context: &InventoryReadPolicyContext,
    host_visibility: &mut HostVisibility,
    token: &str,
) -> Result<VisibilityPredicate, AppError> {
    let Some(policy) = content_type::inventory_type_policy(token) else {
        // Admin-owned or unregistered: not an Inventory class, so no row of it
        // is reachable through an Inventory read.
        return Ok(VisibilityPredicate::Never);
    };
    let facets: Vec<Facet> = policy
        .attribute_keys
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect();
    let mut predicate = match policy_context.compile(token, &facets)? {
        InventoryReadVisibility::NoGrant => VisibilityPredicate::Never,
        InventoryReadVisibility::Filtered(predicate) => predicate,
    };
    if matches!(token, "dcim.device" | "virtualization.virtualmachine") {
        predicate = combine_inventory_and_connection_visibility(
            predicate,
            host_visibility.resolve(state, context).await?,
        )
        .unwrap_or(VisibilityPredicate::Always);
    }
    Ok(predicate)
}

/// Preserve identities while filtering batch labels through the same typed
/// Inventory predicate as collection reads. Hidden and missing targets have
/// the same label-less representation.
pub(crate) async fn resolve_association_refs(
    state: &AppState,
    context: &RequestContext,
    pairs: &[(Uuid, Uuid)],
) -> Result<HashMap<(Uuid, Uuid), ObjectRef>, AppError> {
    if pairs.is_empty() {
        return Ok(HashMap::new());
    }
    let policy_context = resolve_inventory_read_context(state, context).await?;
    let mut ids: Vec<Uuid> = pairs.iter().map(|(type_id, _)| *type_id).collect();
    ids.sort_unstable();
    ids.dedup();
    let types = sqlx::query(
        "SELECT app_label, model FROM inventory_content_type WHERE id = ANY($1::uuid[])",
    )
    .bind(ids)
    .fetch_all(&state.db_pool)
    .await?;
    let mut predicates = HashMap::new();
    let mut tokens = std::collections::BTreeSet::new();
    let mut host_visibility = HostVisibility::default();
    for row in types {
        let app_label: String = row.try_get("app_label")?;
        let model: String = row.try_get("model")?;
        let token = content_type::token(&app_label, &model);
        if let Some(parent) =
            content_type::by_token(&token).and_then(|definition| definition.parent)
        {
            if let Some(definition) = content_type::CONTENT_TYPES
                .iter()
                .find(|definition| definition.table == parent.table)
            {
                tokens.insert(definition.token());
            }
        }
        tokens.insert(token);
    }
    for token in tokens {
        let predicate = resolve_inventory_type_read_predicate(
            state,
            context,
            &policy_context,
            &mut host_visibility,
            &token,
        )
        .await?;
        predicates.insert(token, predicate);
    }
    state
        .repositories
        .object_ref_resolver
        .resolve_visible(pairs, &predicates)
        .await
}

pub(crate) async fn visible_primary_ip_addresses(
    state: &AppState,
    context: &RequestContext,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, String>, AppError> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let Some(type_id) = lookup_content_type_id(&state.db_pool, "ipam", "ipaddress").await? else {
        return Err(AppError::Internal(
            "IP address content type is not seeded".to_owned(),
        ));
    };
    let pairs: Vec<_> = ids.iter().map(|id| (type_id, *id)).collect();
    Ok(resolve_association_refs(state, context, &pairs)
        .await?
        .into_iter()
        .filter_map(|((_, id), reference)| {
            reference.label.map(|label| {
                (
                    id,
                    piping_inventory_domain::inventory::application::ipam_service::display_ip_address(
                        &label,
                    ),
                )
            })
        })
        .collect())
}
