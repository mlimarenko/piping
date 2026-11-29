//! Transaction-coalesced inventory changes and catalogue-derived trigger targets.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::inventory_export::digest;
use super::inventory_sync::MappingRef;
use super::inventory_target_schema::{ENTITIES, EntityMeta, FieldKind, InventoryEntity};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureOperation {
    Insert,
    Update,
    Delete,
    Noop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureDestination {
    Unmapped,
    Ambiguous,
    BoundUnavailable {
        domain_id: Uuid,
    },
    Ready {
        provider_id: Uuid,
        mapping: MappingRef,
    },
}

impl CaptureOperation {
    pub(crate) fn from_db_str(value: &str) -> Option<Self> {
        match value {
            "insert" => Some(Self::Insert),
            "update" => Some(Self::Update),
            "delete" => Some(Self::Delete),
            "noop" => Some(Self::Noop),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedChange {
    pub id: Uuid,
    pub transaction_id: i64,
    pub source_entity: String,
    pub local_id: Uuid,
    pub operation: CaptureOperation,
    pub first_preimage: Option<Value>,
    pub final_state: Option<Value>,
    pub junction_preimages: Value,
    pub junction_final_states: Value,
    pub has_junction_changes: bool,
    pub origin: String,
    pub actor_id: Option<Uuid>,
    pub correlation_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub coalesced_at: DateTime<Utc>,
}

impl CapturedChange {
    #[must_use]
    pub fn is_relevant(&self) -> bool {
        self.operation != CaptureOperation::Noop
    }

    #[must_use]
    pub fn is_delete(&self) -> bool {
        self.operation == CaptureOperation::Delete
    }

    #[must_use]
    pub fn entity(&self) -> Option<InventoryEntity> {
        InventoryEntity::from_source_key(&self.source_entity)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct JunctionCaptureTarget {
    pub owner_entity: InventoryEntity,
    pub field_name: &'static str,
    pub table: &'static str,
    local_column: &'static str,
    remote_column: &'static str,
}

pub(crate) fn row_capture_targets() -> &'static [EntityMeta] {
    ENTITIES
}

pub(crate) fn junction_capture_targets() -> Vec<JunctionCaptureTarget> {
    let mut targets = Vec::new();
    let mut seen = BTreeSet::new();
    for entity in ENTITIES {
        for field in entity.fields {
            let (table, local_column, remote_column) = match field.kind {
                FieldKind::Junction {
                    table,
                    local_column,
                    remote_column,
                    ..
                }
                | FieldKind::ContentTypeJunction {
                    table,
                    local_column,
                    remote_column,
                } => (table, local_column, remote_column),
                _ => continue,
            };
            if seen.insert((
                entity.entity,
                field.name,
                table,
                local_column,
                remote_column,
            )) {
                targets.push(JunctionCaptureTarget {
                    owner_entity: entity.entity,
                    field_name: field.name,
                    table,
                    local_column,
                    remote_column,
                });
            }
        }
    }
    targets
}

pub(crate) fn row_trigger_ddl(target: &EntityMeta) -> String {
    format!(
        "CREATE TRIGGER sync_capture_row AFTER INSERT OR UPDATE OR DELETE ON {} \
         FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_row('{}');",
        target.table, target.source_key
    )
}

pub(crate) fn drop_row_trigger_ddl(target: &EntityMeta) -> String {
    format!(
        "DROP TRIGGER IF EXISTS sync_capture_row ON {};",
        target.table
    )
}

impl JunctionCaptureTarget {
    fn trigger_key(&self) -> String {
        // PostgreSQL truncates identifiers at 63 bytes. Hash the entire typed
        // relation identity so long table names and reverse owners stay distinct.
        let identity = format!(
            "{}:{}:{}:{}:{}",
            self.owner_entity.source_key(),
            self.field_name,
            self.table,
            self.local_column,
            self.remote_column
        );
        format!("sync_capture_j_{}", &digest(identity.as_bytes())[..24])
    }

    pub(crate) fn trigger_ddl(&self) -> String {
        let owner = self
            .owner_entity
            .meta()
            .expect("catalogue junction has a row owner");
        let key = self.trigger_key();
        ["BEFORE", "AFTER"].into_iter().map(|timing| format!(
            "CREATE TRIGGER {key}_{suffix} {timing} INSERT OR UPDATE OR DELETE ON {table} \
             FOR EACH ROW EXECUTE FUNCTION sync_capture_inventory_junction('{source}', '{owner}', '{local}', '{remote}', '{field}');",
            suffix=timing.to_ascii_lowercase(), table=self.table, source=owner.source_key,
            owner=owner.table, local=self.local_column, remote=self.remote_column, field=self.field_name
        )).collect::<Vec<_>>().join("\n")
    }

    pub(crate) fn drop_trigger_ddl(&self) -> String {
        let key = self.trigger_key();
        format!(
            "DROP TRIGGER IF EXISTS {key}_before ON {table};\nDROP TRIGGER IF EXISTS {key}_after ON {table};",
            table = self.table
        )
    }
}
