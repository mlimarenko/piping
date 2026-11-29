//! Ordered typed selector rows of the optional `data-flows` namespace.
//!
//! `inventory_dataflow_selector` holds one row per selector with an owner
//! column (`dataflow_id` for flow endpoints, `group_id` for address-group
//! members), a side, a position and its native endpoint representation. The
//! generic two-column junction writer cannot express that shape, so this module
//! owns the binder, the change check and the additive write for
//! [`FieldKind::SelectorRows`].
//!
//! Every identity is resolved through the shared provider binding table by the
//! caller: a selector never carries an upstream id into a local column. Array
//! order determines the order of additions; existing positions are preserved.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use piping_inventory_domain::inventory::domain::native::catalog::MAX_ADDRESS_GROUP_MEMBERS;
use piping_inventory_domain::inventory::domain::native::dataflow::{DataflowAddressMode, DataflowEndpointInput, EndpointType};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::native::dataflow_repository::selectors::{self, Owner};
use crate::contexts::sync::domain::{FieldKind, FieldSpec, InventoryEntity};
use piping_inventory_domain::errors::AppError;

use super::{ReferenceBinding, external_id_of};

/// One flow side admits at most 32 selectors, the native endpoint bound.
const MAX_FLOW_SELECTORS: usize = 32;
/// The only address mode the optional projection emits.
const ADDRESS_MODE: &str = "default";
/// The only keys a projected selector object may carry.
const SELECTOR_FIELDS: &[&str] = &["object_type", "object_id", "address_mode"];

fn reject(code: &'static str) -> AppError {
    AppError::Validation(format!("inventory_preflight:{code}"))
}

/// The declared shape of one selector field.
#[derive(Debug, Clone, Copy)]
struct SelectorShape {
    table: &'static str,
    owner_column: &'static str,
    side: &'static str,
    allowed: &'static [(&'static str, &'static str, InventoryEntity)],
}

impl SelectorShape {
    fn of(kind: &FieldKind) -> Option<Self> {
        match *kind {
            FieldKind::SelectorRows {
                table,
                owner_column,
                side,
                allowed,
            } => Some(Self {
                table,
                owner_column,
                side,
                allowed,
            }),
            _ => None,
        }
    }

    fn limit(self) -> usize {
        if self.side == "member" {
            MAX_ADDRESS_GROUP_MEMBERS
        } else {
            MAX_FLOW_SELECTORS
        }
    }

    fn column_of(self, object_type: &str) -> Option<&'static str> {
        self.allowed
            .iter()
            .find(|(token, _, _)| *token == object_type)
            .map(|(_, column, _)| *column)
    }

    fn entity_of(self, object_type: &str) -> Option<InventoryEntity> {
        self.allowed
            .iter()
            .find(|(token, _, _)| *token == object_type)
            .map(|(_, _, entity)| *entity)
    }
}

/// Bind one projected selector array into ordered provider references.
///
/// Every entry names its own admitted object type and provider identity; an
/// unknown key, object type, address mode or duplicate entry fails closed.
pub(super) fn bind(
    kind: &FieldKind,
    source_entity: &str,
    name: &str,
    value: &Value,
) -> Result<Vec<ReferenceBinding>, AppError> {
    let shape = SelectorShape::of(kind).ok_or_else(|| reject("selector_kind"))?;
    let items = value.as_array().ok_or_else(|| {
        AppError::Validation(format!("relation {source_entity}::{name} is not a list"))
    })?;
    if items.len() > shape.limit() {
        return Err(AppError::Validation(format!(
            "relation {source_entity}::{name} must contain 0..={} selectors",
            shape.limit()
        )));
    }
    let mut bindings = Vec::with_capacity(items.len());
    let mut seen = HashSet::new();
    for item in items {
        let object = item.as_object().ok_or_else(|| {
            AppError::Validation(format!(
                "relation {source_entity}::{name} has a non-object entry"
            ))
        })?;
        if object
            .keys()
            .any(|key| !SELECTOR_FIELDS.contains(&key.as_str()))
        {
            return Err(AppError::Validation(format!(
                "relation {source_entity}::{name} has an unapproved selector field"
            )));
        }
        let object_type = object
            .get("object_type")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                AppError::Validation(format!(
                    "relation {source_entity}::{name} entry has no object type"
                ))
            })?;
        let entity = shape.entity_of(object_type).ok_or_else(|| {
            AppError::Validation(format!(
                "relation {source_entity}::{name} does not admit object type '{object_type}'"
            ))
        })?;
        if let Some(mode) = object.get("address_mode")
            && mode.as_str() != Some(ADDRESS_MODE)
        {
            return Err(AppError::Validation(format!(
                "relation {source_entity}::{name} only admits the default address mode"
            )));
        }
        let external_id = object
            .get("object_id")
            .and_then(external_id_of)
            .ok_or_else(|| {
                AppError::Validation(format!(
                    "relation {source_entity}::{name} entry has no provider identity"
                ))
            })?;
        if !seen.insert((object_type.to_string(), external_id.clone())) {
            return Err(AppError::Validation(format!(
                "relation {source_entity}::{name} repeats one selector"
            )));
        }
        bindings.push(ReferenceBinding {
            target: Some(entity),
            type_token: Some(object_type.to_string()),
            external_id,
        });
    }
    Ok(bindings)
}

/// One resolved selector row, in source order.
#[derive(Debug, Clone)]
pub(super) struct PlannedSelectorRow {
    pub(super) object_type: String,
    pub(super) local_id: Uuid,
}

impl PlannedSelectorRow {
    /// The native selector input this planned row appends.
    pub(super) fn endpoint(&self) -> Result<DataflowEndpointInput, AppError> {
        Ok(DataflowEndpointInput {
            object_type: EndpointType::parse(&self.object_type)?,
            object_id: Some(self.local_id),
            address_mode: DataflowAddressMode::Default,
            tag_object_type: None,
            ipaddresses: Vec::new(),
        })
    }
}

/// The complete ordered selector set of one owner and side.
#[derive(Debug, Clone)]
pub(super) struct PlannedSelectorRows {
    table: &'static str,
    owner_column: &'static str,
    side: &'static str,
    allowed: &'static [(&'static str, &'static str, InventoryEntity)],
    rows: Vec<PlannedSelectorRow>,
}

impl PlannedSelectorRows {
    pub(super) fn side(&self) -> &'static str {
        self.side
    }
    pub(super) fn field_name(&self, entity: InventoryEntity) -> Result<&'static str, AppError> {
        entity
            .field_iter()
            .find_map(|field| match field.kind() {
                FieldKind::SelectorRows {
                    table,
                    owner_column,
                    side,
                    ..
                } if table == self.table
                    && owner_column == self.owner_column
                    && side == self.side =>
                {
                    Some(field.name())
                }
                _ => None,
            })
            .ok_or_else(|| reject("selector_field"))
    }

    pub(super) fn contains(&self, stored: &selectors::StoredSelector) -> bool {
        stored.side == self.side
            && stored.input.address_mode == DataflowAddressMode::Default
            && stored.input.tag_object_type.is_none()
            && stored.input.ipaddresses.is_empty()
            && self.rows.iter().any(|row| {
                stored.input.object_id == Some(row.local_id)
                    && stored.input.object_type.as_str() == row.object_type
            })
    }

    /// Hash the resolved selector set so the transfer pin covers it.
    pub(super) fn digest(&self) -> Value {
        let rows: Vec<_> = self
            .rows
            .iter()
            .map(|row| serde_json::json!([row.object_type, row.local_id]))
            .collect();
        serde_json::json!([self.table, self.side, rows])
    }

    fn shape(&self) -> SelectorShape {
        SelectorShape {
            table: self.table,
            owner_column: self.owner_column,
            side: self.side,
            allowed: self.allowed,
        }
    }
}

/// Resolve bound selector identities against the provider binding table.
pub(super) fn plan(
    field: &FieldSpec,
    bindings: &[ReferenceBinding],
    local_ids: &HashMap<(String, String), Uuid>,
) -> Result<PlannedSelectorRows, AppError> {
    let shape = SelectorShape::of(&field.kind).ok_or_else(|| reject("selector_kind"))?;
    let mut rows = Vec::with_capacity(bindings.len());
    for binding in bindings {
        let object_type = binding.type_token.as_deref().ok_or_else(|| {
            AppError::Validation(format!(
                "selector {}::{} has no object type",
                field.entity.source_key(),
                field.name
            ))
        })?;
        shape.column_of(object_type).ok_or_else(|| {
            AppError::Validation(format!(
                "selector {}::{} admits no object type '{}'",
                field.entity.source_key(),
                field.name,
                object_type
            ))
        })?;
        let local_id = super::resolve_reference(binding, local_ids).ok_or_else(|| {
            AppError::Validation(format!(
                "Unresolved relation {}::{}",
                field.entity.source_key(),
                field.name
            ))
        })?;
        rows.push(PlannedSelectorRow {
            object_type: object_type.to_string(),
            local_id,
        });
    }
    Ok(PlannedSelectorRows {
        table: shape.table,
        owner_column: shape.owner_column,
        side: shape.side,
        allowed: shape.allowed,
        rows,
    })
}

/// Whether the source contains selectors that are not already stored.
pub(super) async fn changed(
    transaction: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    planned: &PlannedSelectorRows,
) -> Result<bool, AppError> {
    let stored = stored_rows(transaction, owner_id, planned).await?;
    Ok(!missing_rows(&stored, planned).is_empty())
}

#[derive(Debug)]
struct StoredSelectorRow {
    object_type: String,
    local_id: Option<Uuid>,
    position: i16,
    default_mode: bool,
}

fn missing_rows<'a>(
    stored: &[StoredSelectorRow],
    planned: &'a PlannedSelectorRows,
) -> Vec<&'a PlannedSelectorRow> {
    let mut seen: HashSet<(&str, Uuid)> = stored
        .iter()
        .filter(|row| row.default_mode)
        .filter_map(|row| row.local_id.map(|id| (row.object_type.as_str(), id)))
        .collect();
    planned
        .rows
        .iter()
        .filter(|row| seen.insert((row.object_type.as_str(), row.local_id)))
        .collect()
}

fn ensure_capacity(stored: usize, missing: usize, limit: usize) -> Result<(), AppError> {
    if stored.saturating_add(missing) > limit {
        return Err(AppError::Conflict(
            "inventory_ownership:selector_capacity_clear_target_manually".into(),
        ));
    }
    Ok(())
}

async fn stored_rows(
    transaction: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    planned: &PlannedSelectorRows,
) -> Result<Vec<StoredSelectorRow>, AppError> {
    Ok(stored_view(
        &native_rows(transaction, owner_id, planned).await?,
    ))
}

/// The preimage view the append compares against: default-mode rows by their
/// resolved identity, keeping the stored position for the next addition.
fn stored_view(rows: &[selectors::StoredSelector]) -> Vec<StoredSelectorRow> {
    rows.iter()
        .map(|row| StoredSelectorRow {
            object_type: row.input.object_type.as_str().to_string(),
            local_id: row.input.object_id,
            position: row.position,
            default_mode: row.input.address_mode == DataflowAddressMode::Default
                && row.input.tag_object_type.is_none()
                && row.input.ipaddresses.is_empty(),
        })
        .collect()
}

/// The planned selectors the append inserts over this persisted preimage.
///
/// A caller that decides the references those rows attach reads the same
/// preimage, so an unchanged selector never becomes a new dependency.
pub(super) fn appended_rows<'a>(
    planned: &'a PlannedSelectorRows,
    stored: &[selectors::StoredSelector],
) -> Vec<&'a PlannedSelectorRow> {
    missing_rows(&stored_view(stored), planned)
}

pub(super) async fn native_rows(
    transaction: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    planned: &PlannedSelectorRows,
) -> Result<Vec<selectors::StoredSelector>, AppError> {
    let owner = match planned.owner_column {
        "dataflow_id" => Owner::Flow(owner_id),
        "group_id" => Owner::Group(owner_id),
        _ => return Err(reject("selector_owner")),
    };
    let mut rows = selectors::load(&mut **transaction, owner).await?;
    rows.sort_by_key(|row| (row.position, row.id));
    Ok(rows
        .into_iter()
        .filter(|row| row.side == planned.side)
        .collect())
}

/// Add source selectors without removing or rewriting existing native rows.
pub(super) async fn append(
    transaction: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    planned: &PlannedSelectorRows,
) -> Result<Vec<Uuid>, AppError> {
    let stored = stored_rows(transaction, owner_id, planned).await?;
    let missing = missing_rows(&stored, planned);
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    ensure_capacity(stored.len(), missing.len(), planned.shape().limit())?;
    let mut position = stored.iter().map(|row| row.position).max().unwrap_or(0);
    let mut inserted = Vec::with_capacity(missing.len());
    for row in missing {
        position = position
            .checked_add(1)
            .ok_or_else(|| reject("selector_position"))?;
        let owner = match planned.owner_column {
            "dataflow_id" => Owner::Flow(owner_id),
            "group_id" => Owner::Group(owner_id),
            _ => return Err(reject("selector_owner")),
        };
        let input = row.endpoint()?;
        inserted.push(
            selectors::insert(&mut **transaction, owner, planned.side, position, &input).await?,
        );
    }
    Ok(inserted)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::contexts::sync::domain::{Absent, FieldKind, PgType};

    #[test]
    fn selector_union_capacity_requires_manual_clearance() {
        assert!(ensure_capacity(31, 1, 32).is_ok());
        assert!(matches!(
            ensure_capacity(32, 1, 32),
            Err(AppError::Conflict(message))
                if message == "inventory_ownership:selector_capacity_clear_target_manually"
        ));
    }

    fn flow() -> FieldKind {
        FieldKind::SelectorRows {
            table: "inventory_dataflow_selector",
            owner_column: "dataflow_id",
            side: "source",
            allowed: &[(
                "inventory.addressgroup",
                "addressgroup_id",
                InventoryEntity::AddressGroup,
            )],
        }
    }

    fn members() -> FieldKind {
        FieldKind::SelectorRows {
            table: "inventory_dataflow_selector",
            owner_column: "group_id",
            side: "member",
            allowed: &[
                ("ipam.prefix", "prefix_id", InventoryEntity::Prefix),
                ("ipam.ipaddress", "ipaddress_id", InventoryEntity::IpAddress),
            ],
        }
    }

    fn member_spec() -> FieldSpec {
        FieldSpec {
            entity: InventoryEntity::AddressGroup,
            name: "members",
            column: "inventory_dataflow_selector",
            sql_type: PgType::Json,
            nullable: false,
            default: None,
            kind: members(),
            choice_normalized: false,
            absent: Absent::Reject,
        }
    }

    #[test]
    fn missing_rows_retains_unobserved_and_local_members() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let c = Uuid::from_u128(3);
        let stored = vec![
            StoredSelectorRow {
                object_type: "ipam.prefix".into(),
                local_id: Some(a),
                position: 1,
                default_mode: true,
            },
            StoredSelectorRow {
                object_type: "ipam.prefix".into(),
                local_id: Some(b),
                position: 3,
                default_mode: true,
            },
        ];
        let planned = PlannedSelectorRows {
            table: "inventory_dataflow_selector",
            owner_column: "group_id",
            side: "member",
            allowed: SelectorShape::of(&members()).expect("shape").allowed,
            rows: vec![
                PlannedSelectorRow {
                    object_type: "ipam.prefix".into(),
                    local_id: a,
                },
                PlannedSelectorRow {
                    object_type: "ipam.prefix".into(),
                    local_id: c,
                },
            ],
        };
        let missing = missing_rows(&stored, &planned);
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].local_id, c);
        assert_eq!(stored[1].local_id, Some(b));
        assert_eq!(planned.rows.len(), 2);
    }

    #[test]
    fn native_builtins_and_nondefault_rows_do_not_satisfy_source_selection() {
        let id = Uuid::from_u128(7);
        let stored = vec![
            StoredSelectorRow {
                object_type: "all".into(),
                local_id: None,
                position: 1,
                default_mode: true,
            },
            StoredSelectorRow {
                object_type: "ipam.prefix".into(),
                local_id: Some(id),
                position: 2,
                default_mode: false,
            },
        ];
        let planned = PlannedSelectorRows {
            table: "inventory_dataflow_selector",
            owner_column: "group_id",
            side: "member",
            allowed: SelectorShape::of(&members()).expect("shape").allowed,
            rows: vec![PlannedSelectorRow {
                object_type: "ipam.prefix".into(),
                local_id: id,
            }],
        };
        assert_eq!(missing_rows(&stored, &planned).len(), 1);
    }

    #[test]
    fn ordered_selector_entries_keep_their_provider_identities() {
        let bindings = bind(
            &members(),
            "data-flows.objectalias",
            "members",
            &json!([
                {"object_type": "ipam.prefix", "object_id": 11},
                {"object_type": "ipam.ipaddress", "object_id": 12},
            ]),
        )
        .expect("canonical selectors");
        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0].external_id, "11");
        assert_eq!(bindings[0].target, Some(InventoryEntity::Prefix));
        assert_eq!(bindings[0].type_token.as_deref(), Some("ipam.prefix"));
        assert_eq!(bindings[1].target, Some(InventoryEntity::IpAddress));

        let flows = bind(
            &flow(),
            "data-flows.dataflows",
            "sources",
            &json!([{
                "object_type": "inventory.addressgroup",
                "object_id": 8,
                "address_mode": "default",
            }]),
        )
        .expect("canonical flow endpoints");
        assert_eq!(flows[0].target, Some(InventoryEntity::AddressGroup));
    }

    #[test]
    fn address_group_members_follow_native_bounds() {
        assert!(
            bind(&members(), "data-flows.objectalias", "members", &json!([]))
                .expect("empty group")
                .is_empty()
        );
        let values: Vec<Value> = (1..=MAX_ADDRESS_GROUP_MEMBERS + 1)
            .map(|id| json!({"object_type": "ipam.prefix", "object_id": id}))
            .collect();
        assert!(
            bind(
                &members(),
                "data-flows.objectalias",
                "members",
                &json!(&values[..MAX_ADDRESS_GROUP_MEMBERS])
            )
            .is_ok()
        );
        assert!(
            bind(
                &members(),
                "data-flows.objectalias",
                "members",
                &json!(values)
            )
            .is_err()
        );
    }

    #[test]
    fn flow_side_can_be_empty() {
        assert!(
            bind(&flow(), "data-flows.dataflows", "sources", &json!([]))
                .expect("empty flow side")
                .is_empty()
        );
    }

    #[test]
    fn unsupported_selector_shapes_fail_closed() {
        for value in [
            json!([{"object_type": "dcim.device", "object_id": 1}]),
            json!([{"object_type": "inventory.addressgroup"}]),
            json!([{"object_type": "inventory.addressgroup", "object_id": 1, "widgets": 2}]),
            json!([{
                "object_type": "inventory.addressgroup",
                "object_id": 1,
                "address_mode": "all"
            }]),
            json!([
                {"object_type": "inventory.addressgroup", "object_id": 1},
                {"object_type": "inventory.addressgroup", "object_id": 1}
            ]),
        ] {
            assert!(
                bind(&flow(), "data-flows.dataflows", "sources", &value).is_err(),
                "{value} must fail closed"
            );
        }
        let too_many: Vec<Value> = (1..=33)
            .map(|id| json!({"object_type": "inventory.addressgroup", "object_id": id}))
            .collect();
        assert!(
            bind(
                &flow(),
                "data-flows.dataflows",
                "sources",
                &Value::Array(too_many)
            )
            .is_err(),
            "a flow side admits at most 32 selectors"
        );
    }

    #[test]
    fn planned_rows_stay_in_source_order_and_resolve_through_bindings() {
        let bindings = vec![
            ReferenceBinding {
                target: Some(InventoryEntity::Prefix),
                type_token: Some("ipam.prefix".into()),
                external_id: "11".into(),
            },
            ReferenceBinding {
                target: Some(InventoryEntity::IpAddress),
                type_token: Some("ipam.ipaddress".into()),
                external_id: "12".into(),
            },
        ];
        let mut local_ids = HashMap::new();
        local_ids.insert(
            ("ipam.prefixes".to_string(), "11".to_string()),
            Uuid::from_u128(11),
        );
        local_ids.insert(
            ("ipam.ip-addresses".to_string(), "12".to_string()),
            Uuid::from_u128(12),
        );
        let planned = plan(&member_spec(), &bindings, &local_ids).expect("resolved members");
        assert_eq!(planned.side, "member");
        assert_eq!(planned.owner_column, "group_id");
        let rows: Vec<_> = planned
            .rows
            .iter()
            .map(|row| (row.object_type.as_str(), row.local_id))
            .collect();
        assert_eq!(
            rows,
            [
                ("ipam.prefix", Uuid::from_u128(11)),
                ("ipam.ipaddress", Uuid::from_u128(12)),
            ]
        );
        assert_eq!(
            planned.digest(),
            json!([
                "inventory_dataflow_selector",
                "member",
                [
                    ["ipam.prefix", Uuid::from_u128(11)],
                    ["ipam.ipaddress", Uuid::from_u128(12)]
                ]
            ])
        );
    }

    #[test]
    fn an_unresolved_selector_identity_is_not_planned() {
        let bindings = vec![ReferenceBinding {
            target: Some(InventoryEntity::Prefix),
            type_token: Some("ipam.prefix".into()),
            external_id: "11".into(),
        }];
        assert!(plan(&member_spec(), &bindings, &HashMap::new()).is_err());
        let mut untyped = bindings.clone();
        untyped[0].type_token = None;
        assert!(
            plan(&member_spec(), &untyped, &HashMap::new()).is_err(),
            "a selector without an object type is not plannable"
        );
    }
}
