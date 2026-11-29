//! Native projection of a selection observation for already-bound VMs.

use std::collections::{BTreeSet, HashMap};

use serde::Serialize;
use serde_json::Value;
use sqlx::{Postgres, QueryBuilder, Transaction};
use uuid::Uuid;

use piping_inventory_domain::access_control::application::PolicyEvaluationServiceType;
use piping_inventory_domain::access_control::domain::{
    Action, Policy, ResourceType, SYNC_DOMAIN_CONDITION_KEY, VisibilityPredicate,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_and;
use piping_inventory_domain::shared::request_context::RequestContext;

use super::{PreparedColumns, bind_mapping, find_binding};
use crate::contexts::sync::domain::inventory_selection::{SelectionOutcome, SelectionReason};
use crate::contexts::sync::domain::inventory_sync::{
    InventoryIdentity, MappingConfigDocument, SelectedPullSnapshot, SourceEntity, SourceRecord,
};
use crate::contexts::sync::domain::inventory_target_schema::{FieldKind, InventoryEntity};
use crate::contexts::sync::domain::{FieldMapping, MappingConfigurationStatus};

/// One previewed local object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub(crate) struct BoundPreviewRow {
    /// Local native id the source record is bound to.
    pub(crate) local_id: Uuid,
    /// Selection decision for the record.
    pub(crate) outcome: SelectionOutcome,
    /// Value-free explanation. Field names are limited to the mapped scalars.
    pub(crate) reason: SelectionReason,
    /// Proposed cluster, when the rule maps `cluster` and the relation is
    /// confirmed. Absent for excluded/unknown outcomes and scalar-only rules.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cluster_id: Option<Uuid>,
}

pub(crate) struct BoundPreviewRead<'a> {
    pub(crate) vm: &'a VisibilityPredicate,
    pub(crate) cluster: &'a VisibilityPredicate,
    pub(crate) actor: &'a RequestContext,
    pub(crate) policy: &'a PolicyEvaluationServiceType,
    pub(crate) policies: &'a [Policy],
}

// Unconditional fields of the native VM read projection. A matching source
// name alone is not enough: the saved rule must map it by identity.
const SCALAR_FIELDS: &[&str] = &["name", "vcpus", "memory"];

pub(crate) struct BoundPreviewRule<'a> {
    config: &'a MappingConfigDocument,
    pub(crate) source: SourceEntity,
    pub(crate) cluster: Option<&'a FieldMapping>,
}

/// Limit preview to same-name VM scalars and the native cluster relation.
pub(crate) fn validate_rule(
    config: &MappingConfigDocument,
) -> Result<BoundPreviewRule<'_>, AppError> {
    let virtual_machine = InventoryEntity::VirtualMachine;
    let source = SourceEntity::new(virtual_machine.source_key()).map_err(|_| unsupported())?;
    let target = virtual_machine.target_key();

    config
        .target_sync_request()
        .ensure_supported()
        .map_err(|_| unsupported())?;
    if config.absence_policy.removes_source_owned_units()
        || config.selection.is_none()
        || config.status != MappingConfigurationStatus::Active
        || config.retired_at.is_some()
    {
        return Err(unsupported());
    }

    let mut enabled = config
        .entity_mappings
        .iter()
        .filter(|mapping| mapping.enabled);
    let Some(mapping) = enabled.next() else {
        return Err(unsupported());
    };
    if enabled.next().is_some()
        || mapping.source_entity != source.as_str()
        || mapping.target_entity != target
        || mapping.mapping_config_logical_id != config.reference.logical_id
        || mapping.mapping_config_version_id != config.reference.version_id
    {
        return Err(unsupported());
    }

    let mut mapped = BTreeSet::new();
    let mut cluster = None;
    for field in config
        .field_mappings
        .iter()
        .filter(|field| field.entity_mapping_id == mapping.id)
    {
        if !field_is_previewable(&field.target_field, virtual_machine)
            || field.source_field != field.target_field
            || field.forward_transform_json != identity_expression(&field.target_field)
            || !mapped.insert(field.target_field.as_str())
        {
            return Err(unsupported());
        }
        if field.target_field == "cluster" {
            cluster = Some(field);
        }
    }
    if !SCALAR_FIELDS.iter().any(|name| mapped.contains(*name)) {
        return Err(unsupported());
    }

    let selection = config.selection.as_ref().ok_or_else(unsupported)?;
    for (entity, object_selection) in &selection.filters {
        if entity != &source {
            return Err(unsupported());
        }
        for predicate in object_selection
            .include
            .iter()
            .chain(object_selection.exclude.iter())
        {
            let mapped_scalar = SCALAR_FIELDS.contains(&predicate.field.as_str())
                && mapped.contains(predicate.field.as_str());
            if !mapped_scalar {
                return Err(unsupported());
            }
        }
    }

    Ok(BoundPreviewRule {
        config,
        source,
        cluster,
    })
}

/// Both typed visibility and the addressed read use the caller's snapshot.
pub(crate) async fn project(
    transaction: &mut Transaction<'_, Postgres>,
    rule: &BoundPreviewRule<'_>,
    observed: &SelectedPullSnapshot,
    access: &BoundPreviewRead<'_>,
) -> Result<Vec<BoundPreviewRow>, AppError> {
    let config = rule.config;
    if !observed.matches(config) {
        return Err(unsupported());
    }

    let virtual_machine = InventoryEntity::VirtualMachine;
    let included: HashMap<_, _> = if rule.cluster.is_some() {
        observed
            .snapshot()
            .records
            .iter()
            .filter(|record| {
                record.identity.entity == rule.source
                    && record.identity.source_domain_id == config.source_domain_id
            })
            .map(|record| (record.identity.external_id.as_str(), record))
            .collect()
    } else {
        HashMap::new()
    };

    // Traversal rejects duplicate source identities; the binding table has
    // a unique native target key.
    let mut rows = Vec::new();
    for decision in observed.decisions() {
        if decision.identity.entity != rule.source
            || decision.identity.source_domain_id != config.source_domain_id
        {
            continue;
        }
        let identity = InventoryIdentity {
            domain_id: decision.identity.source_domain_id,
            entity: virtual_machine,
            external_id: decision.identity.external_id.clone(),
        };
        let Some(local_id) = readable_binding(transaction, &identity, access.vm, access).await?
        else {
            continue;
        };

        let cluster_id = match (decision.outcome, rule.cluster) {
            (SelectionOutcome::Included, Some(field_mapping)) => {
                let Some(record) = included.get(decision.identity.external_id.as_str()) else {
                    continue;
                };
                let Some(cluster_id) =
                    resolve_cluster(transaction, access, record, field_mapping).await?
                else {
                    continue;
                };
                Some(cluster_id)
            }
            _ => None,
        };

        rows.push(BoundPreviewRow {
            local_id,
            outcome: decision.outcome,
            reason: decision.reason.clone(),
            cluster_id,
        });
    }
    Ok(rows)
}

fn field_is_previewable(name: &str, virtual_machine: InventoryEntity) -> bool {
    match name {
        name if SCALAR_FIELDS.contains(&name) => virtual_machine
            .field(name)
            .is_some_and(|field| matches!(field.kind(), FieldKind::Scalar)),
        "cluster" => virtual_machine.field("cluster").is_some_and(|field| {
            matches!(
                field.kind(),
                FieldKind::ForeignKey {
                    target: Some(InventoryEntity::Cluster)
                }
            )
        }),
        _ => false,
    }
}

fn identity_expression(field: &str) -> Value {
    serde_json::json!({ "op": "identity", "args": [{ "field": field }] })
}

fn unsupported() -> AppError {
    AppError::Validation("sync.bound_preview:unsupported_rule".into())
}

fn access_unavailable() -> AppError {
    AppError::Internal("sync.bound_preview:access_unavailable".into())
}

async fn readable_binding(
    transaction: &mut Transaction<'_, Postgres>,
    identity: &InventoryIdentity,
    visibility: &VisibilityPredicate,
    access: &BoundPreviewRead<'_>,
) -> Result<Option<Uuid>, AppError> {
    let Some(local_id) = find_binding(transaction, identity).await? else {
        return Ok(None);
    };
    let Some(row) =
        visible_row_attributes(transaction, identity.entity, local_id, visibility).await?
    else {
        return Ok(None);
    };
    Ok(
        authorized_read(access, local_id, identity.entity, &row, identity.domain_id)?
            .then_some(local_id),
    )
}

/// The native row as JSON when it exists and passes the caller's typed
/// visibility. The same projection feeds the addressed policy attributes.
async fn visible_row_attributes(
    transaction: &mut Transaction<'_, Postgres>,
    entity: InventoryEntity,
    local_id: Uuid,
    visibility: &VisibilityPredicate,
) -> Result<Option<Value>, AppError> {
    let (app_label, model) = entity
        .content_type()
        .ok_or_else(|| AppError::Internal("bound preview entity has no content type".into()))?;
    let token = content_type::token(app_label, model);
    let definition = content_type::by_token(&token)
        .ok_or_else(|| AppError::Internal("bound preview content type is not registered".into()))?;
    let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(definition.table)
        .push(" t WHERE t.id = ")
        .push_bind(local_id);
    push_visibility_and(
        &mut query,
        visibility,
        &object_ref_visibility_columns(definition),
    );
    Ok(query
        .build_query_scalar()
        .fetch_optional(&mut **transaction)
        .await?)
}

/// The addressed Inventory `Read` leg. Typed visibility can drop a
/// `sync_domain_id`-scoped deny, so the exact bound object is evaluated with
/// its own attributes and its own confirmed domain. `Forbidden` hides the row;
/// any other failure aborts the preview without detail.
fn authorized_read(
    access: &BoundPreviewRead<'_>,
    local_id: Uuid,
    entity: InventoryEntity,
    row: &Value,
    domain_id: Uuid,
) -> Result<bool, AppError> {
    let attributes = super::template_validation::mutation_policy_attributes(entity, row)
        .map_err(|_| access_unavailable())?;
    let mut attributes: HashMap<String, Value> =
        serde_json::from_value(attributes).map_err(|_| access_unavailable())?;
    attributes.insert(
        SYNC_DOMAIN_CONDITION_KEY.to_owned(),
        Value::String(domain_id.to_string()),
    );
    let resource = format!("inventory:{local_id}");
    match access.policy.ensure_access_with_policies(
        access.actor,
        Action::Read,
        ResourceType::Inventory,
        Some(&resource),
        Some(&attributes),
        access.policies,
    ) {
        Ok(()) => Ok(true),
        Err(AppError::Forbidden(_)) => Ok(false),
        Err(_) => Err(access_unavailable()),
    }
}

/// Resolve the confirmed `cluster` relation. Any missing, explicit-null,
/// unbound or unauthorized relation withholds the dependent included row.
async fn resolve_cluster(
    transaction: &mut Transaction<'_, Postgres>,
    access: &BoundPreviewRead<'_>,
    record: &SourceRecord,
    field_mapping: &FieldMapping,
) -> Result<Option<Uuid>, AppError> {
    let virtual_machine = InventoryEntity::VirtualMachine;
    let cluster = InventoryEntity::Cluster;
    let cluster_field = virtual_machine
        .field("cluster")
        .ok_or_else(|| AppError::Internal("virtual machine cluster field is missing".into()))?;

    let sample = Value::Object(record.fields.clone());
    let mut columns = PreparedColumns::default();
    if bind_mapping(
        virtual_machine,
        record,
        field_mapping,
        &sample,
        &mut columns,
    )
    .is_err()
    {
        return Ok(None);
    }
    // An explicit null would clear a previous relation that this preview cannot
    // observe, so it is not a confirmed plan either.
    if columns.cleared.iter().any(|field| *field == cluster_field) {
        return Ok(None);
    }
    let mut references = columns
        .references
        .into_iter()
        .filter(|(field, _)| *field == cluster_field);
    let Some((_, binding)) = references.next() else {
        return Ok(None);
    };
    if references.next().is_some() || binding.target != Some(cluster) {
        return Ok(None);
    }

    let identity = InventoryIdentity {
        domain_id: record.identity.source_domain_id,
        entity: cluster,
        external_id: binding.external_id,
    };
    readable_binding(transaction, &identity, access.cluster, access).await
}
