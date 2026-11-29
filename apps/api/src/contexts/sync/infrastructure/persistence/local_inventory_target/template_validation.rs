//! Validate merged component templates inside the import transaction.

#[cfg(test)]
mod receipt_tests {
    use std::sync::Mutex;

    use super::super::{PlannedColumn, SourceTimestamps};
    use super::*;

    // A port-contract recorder, not a policy evaluator. The real-policy import
    // tests separately prove the current-user/PAT evaluation behind this port.
    #[derive(Default)]
    struct RecordingAuthority {
        decisions: Mutex<Vec<(Action, Uuid, Value)>>,
        reject_original: Mutex<Option<Uuid>>,
    }

    impl InventoryCommitAuthorisation for RecordingAuthority {
        fn ensure_owned(&self) -> BoxFuture<'_, Result<(), AppError>> {
            Box::pin(async { Ok(()) })
        }

        fn ensure_reference_access(
            &self,
            _: Uuid,
            _: Value,
        ) -> BoxFuture<'_, Result<(), AppError>> {
            Box::pin(async { Err(AppError::Forbidden("Unexpected reference decision".into())) })
        }

        fn ensure_mutation_access(
            &self,
            action: Action,
            id: Uuid,
            attributes: Value,
        ) -> BoxFuture<'_, Result<(), AppError>> {
            Box::pin(async move {
                assert_eq!(action, Action::Update);
                assert_eq!(attributes["object_type"], "dcim.frontporttemplate");
                self.decisions
                    .lock()
                    .unwrap()
                    .push((action, id, attributes.clone()));
                if *self.reject_original.lock().unwrap() == Some(id)
                    && attributes["description"] == "original"
                {
                    return Err(AppError::Forbidden(
                        "Original owner decision revoked".into(),
                    ));
                }
                Ok(())
            })
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL"]
    async fn mapping_owner_preimage_is_rechecked_at_final_commit_boundary()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let pool = sqlx::PgPool::connect(&std::env::var("PIPING_DATABASE__URL")?).await?;
        let mut tx = pool.begin().await?;
        // Transaction-local native row fixtures avoid modifying the disposable
        // database's persistent schema or relying on unrelated inventory seeds.
        sqlx::query("CREATE TEMP TABLE dcim_frontporttemplate (id uuid PRIMARY KEY, description text) ON COMMIT DROP")
            .execute(&mut *tx).await?;
        sqlx::query("CREATE TEMP TABLE dcim_porttemplatemapping (id uuid PRIMARY KEY, front_port_id uuid) ON COMMIT DROP")
            .execute(&mut *tx).await?;
        let original = Uuid::now_v7();
        let destination = Uuid::now_v7();
        let mapping = Uuid::now_v7();
        sqlx::query("INSERT INTO dcim_frontporttemplate (id,description) VALUES ($1,'original'),($2,'destination')")
            .bind(original).bind(destination).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO dcim_porttemplatemapping (id,front_port_id) VALUES ($1,$2)")
            .bind(mapping)
            .bind(original)
            .execute(&mut *tx)
            .await?;
        let planned = [PlannedRow {
            entity: E::PortTemplateMapping,
            source_entity: E::PortTemplateMapping.source_key().into(),
            external_id: "mapping".into(),
            local_id: mapping,
            source_timestamps: SourceTimestamps::default(),
            columns: vec![PlannedColumn {
                column: "front_port_id",
                value: ColumnValue::Uuid(Some(destination)),
                updatable: true,
            }],
            reference_targets: Default::default(),
            relations: vec![],
            junctions: vec![],
            selectors: vec![],
        }];
        let authority = RecordingAuthority::default();
        let domain_id = Uuid::now_v7();
        let receipt = authorize_mutations(
            &mut tx,
            &planned,
            &HashSet::from([(E::PortTemplateMapping, mapping)]),
            domain_id,
            &authority,
        )
        .await?;
        let initial = authority.decisions.lock().unwrap().clone();
        assert_eq!(initial.len(), 2);
        assert!(initial.iter().any(|(_, id, _)| *id == original));
        assert!(initial.iter().any(|(_, id, _)| *id == destination));
        sqlx::query("UPDATE dcim_porttemplatemapping SET front_port_id=$2 WHERE id=$1")
            .bind(mapping)
            .bind(destination)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE dcim_frontporttemplate SET description='changed' WHERE id=$1")
            .bind(original)
            .execute(&mut *tx)
            .await?;
        *authority.reject_original.lock().unwrap() = Some(original);
        let result =
            authorize_final_component_mutations(&mut tx, receipt, domain_id, &authority).await;
        assert!(matches!(result, Err(AppError::Forbidden(_))));
        assert!(
            authority
                .decisions
                .lock()
                .unwrap()
                .iter()
                .skip(initial.len())
                .any(|(_, id, attributes)| *id == original
                    && attributes["description"] == "original")
        );
        tx.rollback().await?;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL"]
    async fn incoming_inventory_component_must_exist_at_final_commit_boundary()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let pool = sqlx::PgPool::connect(&std::env::var("PIPING_DATABASE__URL")?).await?;
        let mut tx = pool.begin().await?;
        sqlx::query("CREATE TEMP TABLE inventory_content_type (id uuid PRIMARY KEY, app_label text, model text) ON COMMIT DROP")
            .execute(&mut *tx).await?;
        sqlx::query(
            "CREATE TEMP TABLE dcim_interface (id uuid PRIMARY KEY, device_id uuid) ON COMMIT DROP",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("CREATE TEMP TABLE dcim_inventoryitem (id uuid PRIMARY KEY, component_id uuid, component_type_id uuid) ON COMMIT DROP")
            .execute(&mut *tx).await?;
        let component_type = Uuid::now_v7();
        let component = Uuid::now_v7();
        let item = Uuid::now_v7();
        sqlx::query("INSERT INTO inventory_content_type VALUES ($1,'dcim','interface')")
            .bind(component_type)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO dcim_inventoryitem VALUES ($1,$2,$3)")
            .bind(item)
            .bind(component)
            .bind(component_type)
            .execute(&mut *tx)
            .await?;
        let planned: Vec<_> = [(E::InventoryItem, item), (E::Interface, component)]
            .into_iter()
            .map(|(entity, local_id)| PlannedRow {
                entity,
                source_entity: entity.source_key().into(),
                external_id: local_id.to_string(),
                local_id,
                source_timestamps: SourceTimestamps::default(),
                columns: vec![],
                reference_targets: Default::default(),
                relations: vec![],
                junctions: vec![],
                selectors: vec![],
            })
            .collect();
        let authority = RecordingAuthority::default();
        let domain_id = Uuid::now_v7();
        let receipt =
            authorize_mutations(&mut tx, &planned, &HashSet::new(), domain_id, &authority).await?;
        assert_eq!(receipt.references.len(), 1);
        assert_eq!(receipt.references[0].id, component);
        let result =
            authorize_final_component_mutations(&mut tx, receipt, domain_id, &authority).await;
        assert!(matches!(result, Err(AppError::Validation(_))));
        tx.rollback().await?;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL"]
    async fn component_reference_scope_holds_binding_until_commit()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let pool = sqlx::PgPool::connect(&std::env::var("PIPING_DATABASE__URL")?).await?;
        let domain = Uuid::now_v7();
        let local_id = Uuid::now_v7();
        let entity = E::InterfaceTemplate;
        let mut setup = pool.begin().await?;
        sqlx::query("INSERT INTO sync_domain (id, name) VALUES ($1, $2)")
            .bind(domain)
            .bind(format!("template-reference-{domain}"))
            .execute(&mut *setup)
            .await?;
        sqlx::query(
            "INSERT INTO sync_inventory_binding (domain_id,source_entity,external_id,target_entity,local_id) \
             VALUES ($1,$2,'1',$3,$4)",
        )
        .bind(domain)
        .bind(entity.source_key())
        .bind(entity.target_key())
        .bind(local_id)
        .execute(&mut *setup)
        .await?;
        setup.commit().await?;

        let mut reader = pool.begin().await?;
        let attributes = super::super::with_sync_binding_scope(
            reader.as_mut(),
            entity,
            local_id,
            domain,
            json!({"object_type": "dcim.interfacetemplate"}),
        )
        .await?;
        let lock_query = "SELECT local_id FROM sync_inventory_binding WHERE domain_id=$1 AND local_id=$2 FOR UPDATE NOWAIT";
        let blocked = sqlx::query_scalar::<_, Uuid>(lock_query)
            .bind(domain)
            .bind(local_id)
            .fetch_one(&pool)
            .await;
        reader.commit().await?;
        let released: Uuid = sqlx::query_scalar(lock_query)
            .bind(domain)
            .bind(local_id)
            .fetch_one(&pool)
            .await?;
        sqlx::query("DELETE FROM sync_inventory_binding WHERE domain_id=$1")
            .bind(domain)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM sync_domain WHERE id=$1")
            .bind(domain)
            .execute(&pool)
            .await?;
        assert_eq!(
            attributes[super::super::SYNC_DOMAIN_CONDITION_KEY],
            json!(domain.to_string())
        );
        assert!(
            matches!(blocked, Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("55P03"))
        );
        assert_eq!(released, local_id);
        Ok(())
    }
}

use std::collections::HashSet;

use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use super::{ColumnValue, FieldKind, InventoryCommitAuthorisation, InventoryEntity as E, InventoryValue, PlannedRow};
use piping_inventory_domain::access_control::domain::Action;
use piping_inventory_domain::inventory::domain::content_type::INVENTORY_ITEM_TEMPLATE_COMPONENT_OBJECT_TYPES;
use piping_inventory_domain::inventory::application::InventoryMutationAuthorizer;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::component_template_repository::ComponentTemplateKind as K;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::component_template_repository::ensure_inventory_sibling_name_unique;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::inventory_item_repository::{RuntimeInterfaceComponent, ensure_interface_component_device, lookup_runtime_interface_component};
use piping_inventory_domain::errors::AppError;

/// A component reference gets domain scope only from its own binding in the caller's transaction.
pub(super) struct ReferenceAuthorizer<'a> {
    pub(super) authorisation: &'a dyn InventoryCommitAuthorisation,
    pub(super) domain_id: Option<Uuid>,
}

impl InventoryMutationAuthorizer for ReferenceAuthorizer<'_> {
    fn authorize<'a>(
        &'a mut self,
        connection: &'a mut PgConnection,
        action: Action,
        reference: Uuid,
        mut attributes: Value,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            if action != Action::Read {
                return Err(AppError::Forbidden(
                    "inventory_preflight:reference_action".into(),
                ));
            }
            let entity = attributes
                .get("object_type")
                .and_then(Value::as_str)
                .and_then(E::from_content_type_token);
            if let Some(object) = attributes.as_object_mut() {
                object.remove(super::SYNC_DOMAIN_CONDITION_KEY);
            }
            let attributes = match (self.domain_id, entity) {
                (Some(domain_id), Some(entity)) => {
                    super::with_sync_binding_scope(
                        connection, entity, reference, domain_id, attributes,
                    )
                    .await?
                }
                _ => attributes,
            };
            self.authorisation
                .ensure_reference_access(reference, attributes)
                .await
        })
    }
}

pub(super) fn kind(entity: E) -> Option<K> {
    Some(match entity {
        E::ConsolePortTemplate => K::ConsolePort,
        E::ConsoleServerPortTemplate => K::ConsoleServerPort,
        E::DeviceBayTemplate => K::DeviceBay,
        E::FrontPortTemplate => K::FrontPort,
        E::InterfaceTemplate => K::Interface,
        E::InventoryItemTemplate => K::InventoryItem,
        E::PowerOutletTemplate => K::PowerOutlet,
        E::PowerPortTemplate => K::PowerPort,
        E::RearPortTemplate => K::RearPort,
        _ => return None,
    })
}

fn native_column(value: &ColumnValue) -> Result<Value, AppError> {
    Ok(match value {
        ColumnValue::Uuid(value) => json!(value),
        ColumnValue::Copy(value) => json!(value),
        ColumnValue::Tags(value) => json!(value),
        ColumnValue::Scalar(_, InventoryValue::Null) => Value::Null,
        ColumnValue::Scalar(_, InventoryValue::Boolean { value }) => json!(value),
        ColumnValue::Scalar(_, InventoryValue::Integer { value }) => json!(value),
        ColumnValue::Scalar(_, InventoryValue::Number { value }) => {
            Value::Number(serde_json::Number::from_f64(*value).ok_or_else(|| {
                AppError::Validation("inventory_preflight:mutation_attributes".into())
            })?)
        }
        ColumnValue::Scalar(_, InventoryValue::Text { value }) => json!(value),
        ColumnValue::Scalar(_, InventoryValue::Json { value }) => value.clone(),
        ColumnValue::Literal("0") => json!(0),
        ColumnValue::Literal("'{}'::jsonb") => json!({}),
        ColumnValue::Literal(_) => {
            return Err(AppError::Validation(
                "inventory_preflight:mutation_attributes".into(),
            ));
        }
    })
}

pub(super) fn admitted_native_mutation(entity: E) -> bool {
    matches!(
        entity,
        E::Tag | E::Vlan | E::Contact | E::ContactGroup | E::ContactRole | E::ContactAssignment
    ) || is_extended_admitted(entity)
}

fn is_extended_admitted(entity: E) -> bool {
    matches!(
        entity,
        E::Device
            | E::Site
            | E::VirtualMachine
            | E::Prefix
            | E::IpAddress
            | E::Tenant
            | E::Manufacturer
            | E::Platform
            | E::DeviceRole
            | E::DeviceType
            | E::Rack
            | E::RackGroup
            | E::Location
            | E::VlanGroup
            | E::Vrf
            // `circuits.provider`, `circuits.provideraccount` and
            // `circuits.providernetwork` are registered coarse public types:
            // their closed projection is the `object_type` discriminator with no
            // declared attribute keys, so the stored and proposed records project
            // alike.
            | E::Provider
            | E::ProviderAccount
            | E::ProviderNetwork
    )
}

fn content_type_token(entity: E) -> Result<String, AppError> {
    let (app, model) = entity
        .content_type()
        .ok_or_else(|| AppError::Internal("inventory_preflight:mutation_type".into()))?;
    Ok(format!("{app}.{model}"))
}

/// Closed policy projection: registry-declared keys plus the discriminator.
/// Legacy admitted types keep their exact full-record projection so existing
/// protections are not weakened.
pub(super) fn mutation_policy_attributes(entity: E, record: &Value) -> Result<Value, AppError> {
    let token = content_type_token(entity)?;
    if !is_extended_admitted(entity) {
        let mut record = record.clone();
        record["object_type"] = json!(token);
        return Ok(record);
    }
    let keys =
        piping_inventory_domain::inventory::domain::content_type::inventory_type_attribute_keys(
            &token,
        )
        .ok_or_else(|| AppError::Validation("inventory_preflight:mutation_type".into()))?;
    let mut object = serde_json::Map::new();
    object.insert("object_type".into(), json!(token));
    for key in keys {
        let value = match record.get(*key) {
            Some(value) => value.clone(),
            None => {
                let field = entity
                    .field_iter()
                    .find(|field| field.column() == *key)
                    .ok_or_else(|| {
                        AppError::Validation("inventory_preflight:mutation_attributes".into())
                    })?;
                if !field.nullable() {
                    return Err(AppError::Validation(
                        "inventory_preflight:mutation_attributes".into(),
                    ));
                }
                Value::Null
            }
        };
        if value.is_null()
            && entity
                .field_iter()
                .find(|field| field.column() == *key)
                .is_some_and(|field| !field.nullable())
        {
            return Err(AppError::Validation(
                "inventory_preflight:mutation_attributes".into(),
            ));
        }
        object.insert((*key).into(), value);
    }
    Ok(Value::Object(object))
}

/// Project a reference target by canonical token. The six extended types use
/// their closed registry keys; the native assignment targets use the exact REST
/// projections; legacy targets keep the full record.
fn reference_policy_attributes(token: &str, record: &Value) -> Result<Value, AppError> {
    if let Some(entity) = E::all().find(|entity| {
        entity
            .content_type()
            .is_some_and(|(app, model)| format!("{app}.{model}") == token)
    }) {
        if is_extended_admitted(entity) {
            return mutation_policy_attributes(entity, record);
        }
    }
    if token == "ipam.fhrpgroup" {
        let protocol = record.get("protocol").cloned().ok_or_else(|| {
            AppError::Validation("inventory_preflight:reference_attributes".into())
        })?;
        return Ok(json!({"object_type": token, "protocol": protocol}));
    }
    if matches!(token, "dcim.interface" | "virtualization.vminterface") {
        return Ok(json!({"object_type": token}));
    }
    let mut record = record.clone();
    record["object_type"] = json!(token);
    Ok(record)
}

async fn project_junctions(
    tx: &mut Transaction<'_, Postgres>,
    entity: E,
    id: Uuid,
    proposed_row: Option<&PlannedRow>,
    record: &mut Value,
) -> Result<(), AppError> {
    for field in entity.field_iter() {
        let (table, local_column, remote_column, content_type_scope) = match field.kind() {
            FieldKind::Junction {
                table,
                local_column,
                remote_column,
                ..
            } => (table, local_column, remote_column, false),
            FieldKind::ContentTypeJunction {
                table,
                local_column,
                remote_column,
            } => (table, local_column, remote_column, true),
            _ => continue,
        };
        let ordering = if content_type_scope {
            remote_column
        } else {
            "id"
        };
        let mut query = sqlx::QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(remote_column)
            .push(" FROM ")
            .push(table)
            .push(" WHERE ")
            .push(local_column)
            .push("=")
            .push_bind(id)
            .push(" ORDER BY ")
            .push(ordering);
        let current: Vec<Uuid> = query.build_query_scalar().fetch_all(&mut **tx).await?;
        let incoming = proposed_row.and_then(|row| {
            row.junctions.iter().find(|j| {
                j.table == table
                    && j.local_column == local_column
                    && j.remote_column == remote_column
            })
        });
        let ids = if proposed_row.is_some() {
            if let Some(junction) = incoming {
                let mut old_set = current.clone();
                let mut new_set = junction.refs.clone();
                old_set.sort_unstable();
                new_set.sort_unstable();
                new_set.dedup();
                if old_set == new_set {
                    current
                } else {
                    junction.refs.clone()
                }
            } else {
                current
            }
        } else {
            current
        };
        let object = record.as_object_mut().ok_or_else(|| {
            AppError::Validation("inventory_preflight:mutation_attributes".into())
        })?;
        if content_type_scope && entity == E::Tag {
            let tokens: Vec<String> = sqlx::query_scalar(
                "SELECT app_label || '.' || model FROM inventory_content_type WHERE id=ANY($1) ORDER BY app_label,model",
            )
            .bind(&ids)
            .fetch_all(&mut **tx)
            .await?;
            if tokens.len() != ids.iter().collect::<HashSet<_>>().len() {
                return Err(AppError::Validation(
                    "inventory_preflight:mutation_attributes".into(),
                ));
            }
            object.insert(field.name().into(), json!(tokens));
        } else {
            object.insert(field.name().into(), json!(ids));
        }
        if entity == E::Contact && field.name() == "groups" {
            object.insert("group_id".into(), json!(ids.first()));
        }
    }
    Ok(())
}

async fn create_projection(
    tx: &mut Transaction<'_, Postgres>,
    row: &PlannedRow,
) -> Result<Value, AppError> {
    let mut record = json!({"id": row.local_id, "external_id": null, "piping_synced_at": null});
    let object = record.as_object_mut().expect("object literal");
    for field in row.entity.field_iter() {
        match field.kind() {
            FieldKind::Scalar | FieldKind::ForeignKey { .. } => {
                if let Some(default) = field.spec().default {
                    // The expression comes only from the closed catalogue, not
                    // source data. Authorize the native INSERT default as well.
                    let mut query = sqlx::QueryBuilder::<Postgres>::new("SELECT to_jsonb(");
                    query.push(default).push(")");
                    let value: Option<Value> =
                        query.build_query_scalar().fetch_one(&mut **tx).await?;
                    object.insert(field.column().into(), value.unwrap_or(Value::Null));
                } else if field.nullable() {
                    object.insert(field.column().into(), Value::Null);
                }
            }
            FieldKind::GenericReference { type_column, .. } => {
                if field.nullable() {
                    object.insert(field.column().into(), Value::Null);
                    object.insert(type_column.into(), Value::Null);
                }
            }
            FieldKind::Tags => {
                object.insert(field.column().into(), json!([]));
            }
            _ => {}
        }
    }
    Ok(record)
}

struct AdmittedMutationDecision {
    entity: E,
    id: Uuid,
    action: Action,
    preimage: Option<Value>,
}

pub(super) struct AdmittedMutationReceipt(Vec<AdmittedMutationDecision>);

impl AdmittedMutationReceipt {
    pub(super) fn create_targets(&self) -> HashSet<(E, Uuid)> {
        self.0
            .iter()
            .filter(|decision| decision.action == Action::Create)
            .map(|decision| (decision.entity, decision.id))
            .collect()
    }
}

struct ReferenceDecision {
    token: String,
    id: Uuid,
    action: Action,
}

pub(super) struct AdmittedReferenceReceipt(Vec<ReferenceDecision>);

struct ComponentMutationDecision {
    entity: E,
    id: Uuid,
    action: Action,
    preimage: Option<Value>,
}

pub(super) struct ComponentMutationReceipt {
    mutations: Vec<ComponentMutationDecision>,
    references: Vec<ReferenceDecision>,
}

impl ComponentMutationReceipt {
    /// The component-template rows this boundary decided as a real CREATE.
    ///
    /// The caller must write exactly these rows insert-only, so the domain scope
    /// stated here is the one its own insert produced. A `PortTemplateMapping`
    /// row is never here: its delete/reinsert is a mapping edit, not a template
    /// creation.
    pub(super) fn create_targets(&self) -> HashSet<(E, Uuid)> {
        self.mutations
            .iter()
            .filter(|decision| decision.action == Action::Create)
            .map(|decision| (decision.entity, decision.id))
            .collect()
    }
}

fn reference_uuid(value: Option<&Value>) -> Result<Option<Uuid>, AppError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Uuid::parse_str(value)
            .map(Some)
            .map_err(|_| AppError::Validation("inventory_preflight:reference_attributes".into())),
        _ => Err(AppError::Validation(
            "inventory_preflight:reference_attributes".into(),
        )),
    }
}

fn entity_token(target: E) -> Result<String, AppError> {
    let (app, model) = target
        .content_type()
        .ok_or_else(|| AppError::Validation("inventory_preflight:reference_type".into()))?;
    Ok(format!("{app}.{model}"))
}

async fn authorize_reference_decision(
    tx: &mut Transaction<'_, Postgres>,
    decision: &ReferenceDecision,
    allow_planned_missing: bool,
    planned: &[PlannedRow],
    domain_id: Uuid,
    authorisation: &dyn InventoryCommitAuthorisation,
) -> Result<(), AppError> {
    use piping_inventory_domain::inventory::domain::content_type::by_token;
    let def = by_token(&decision.token)
        .ok_or_else(|| AppError::Validation("inventory_preflight:reference_type".into()))?;
    let mut query = sqlx::QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(def.table)
        .push(" t WHERE id=")
        .push_bind(decision.id);
    let record: Option<Value> = query.build_query_scalar().fetch_optional(&mut **tx).await?;
    let Some(mut record) = record else {
        let incoming = planned.iter().any(|row| {
            row.local_id == decision.id
                && row
                    .entity
                    .content_type()
                    .is_some_and(|(app, model)| format!("{app}.{model}") == decision.token)
        });
        if allow_planned_missing && incoming {
            return Ok(());
        }
        return Err(AppError::Validation(
            "inventory_preflight:reference_missing".into(),
        ));
    };
    let target = E::from_content_type_token(&decision.token);
    if let Some(target) = target {
        project_junctions(tx, target, decision.id, None, &mut record).await?;
    }
    let mut attributes = reference_policy_attributes(&decision.token, &record)?;
    attributes
        .as_object_mut()
        .ok_or_else(|| AppError::Validation("inventory_preflight:reference_attributes".into()))?
        .remove(super::SYNC_DOMAIN_CONDITION_KEY);
    if let Some(target) = target {
        attributes =
            super::with_sync_binding_scope(&mut **tx, target, decision.id, domain_id, attributes)
                .await?;
    }
    match decision.action {
        Action::Read => {
            authorisation
                .ensure_reference_access(decision.id, attributes)
                .await
        }
        Action::Update => {
            authorisation
                .ensure_mutation_access(Action::Update, decision.id, attributes)
                .await
        }
        _ => Err(AppError::Forbidden(
            "inventory_preflight:reference_action".into(),
        )),
    }
}

fn untyped_reference_token(entity: E, field: &str) -> Option<&'static str> {
    match (entity, field) {
        (E::Prefix, "role") => Some("ipam.role"),
        (E::Device, "virtual_chassis") => Some("dcim.virtualchassis"),
        _ => None,
    }
}

fn is_changed_reference(
    entity: E,
    field: crate::contexts::sync::domain::InventoryField,
    stored: &Option<Value>,
    merged: &Value,
) -> Result<bool, AppError> {
    if !is_extended_admitted(entity) {
        return Ok(true);
    }
    let old = stored
        .as_ref()
        .and_then(|record| record.get(field.column()))
        .cloned()
        .unwrap_or(Value::Null);
    let new = merged.get(field.column()).cloned().unwrap_or(Value::Null);
    if old != new {
        return Ok(true);
    }
    if let FieldKind::GenericReference { type_column, .. } = field.kind() {
        let old_type = stored
            .as_ref()
            .and_then(|record| record.get(type_column))
            .cloned()
            .unwrap_or(Value::Null);
        let new_type = merged.get(type_column).cloned().unwrap_or(Value::Null);
        if old_type != new_type {
            return Ok(true);
        }
    }
    Ok(false)
}

fn push_reference(decisions: &mut Vec<ReferenceDecision>, token: String, id: Uuid, action: Action) {
    decisions.push(ReferenceDecision { token, id, action });
}

async fn build_admitted_reference_decisions(
    tx: &mut Transaction<'_, Postgres>,
    planned: &[PlannedRow],
) -> Result<Vec<ReferenceDecision>, AppError> {
    let mut decisions = Vec::new();
    for row in planned.iter().filter(|row| {
        admitted_native_mutation(row.entity)
            || row.entity == E::Prefix
            || row
                .entity
                .field_iter()
                .any(|field| matches!(field.kind(), FieldKind::Tags))
    }) {
        let table = row
            .entity
            .table()
            .ok_or_else(|| AppError::Internal("inventory_preflight:reference_table".into()))?;
        let stored: Option<Value> = {
            let mut query = sqlx::QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
            query
                .push(table)
                .push(" t WHERE id=")
                .push_bind(row.local_id);
            query.build_query_scalar().fetch_optional(&mut **tx).await?
        };
        let mut merged = stored.clone().unwrap_or_else(|| json!({}));
        let object = merged.as_object_mut().ok_or_else(|| {
            AppError::Validation("inventory_preflight:reference_attributes".into())
        })?;
        for column in &row.columns {
            if !column.updatable && stored.is_some() {
                continue;
            }
            object.insert(column.column.to_string(), native_column(&column.value)?);
        }

        if row.entity == E::IpAddress {
            // Native IP contract: both persisted and effective assigned targets
            // require UPDATE, even for metadata-only writes.
            if let Some(record) = &stored
                && let (Some(type_id), Some(id)) = (
                    reference_uuid(record.get("assigned_object_type_id"))?,
                    reference_uuid(record.get("assigned_object_id"))?,
                )
                && let Some(token) = content_type_token_for_id(tx, type_id).await?
            {
                push_reference(&mut decisions, token, id, Action::Update);
            }
        }
        for field in row.entity.field_iter() {
            match field.kind() {
                FieldKind::ForeignKey {
                    target: Some(target),
                } => {
                    if let Some(id) = reference_uuid(merged.get(field.column()))?
                        && is_changed_reference(row.entity, field, &stored, &merged)?
                    {
                        push_reference(&mut decisions, entity_token(target)?, id, Action::Read);
                    }
                }
                FieldKind::ForeignKey { target: None } => {
                    if let Some(id) = reference_uuid(merged.get(field.column()))?
                        && is_changed_reference(row.entity, field, &stored, &merged)?
                    {
                        let source_type = content_type_token(row.entity)?;
                        let token =
                            untyped_reference_token(row.entity, field.name()).ok_or_else(|| {
                                AppError::Validation(format!(
                                    "inventory_preflight:unresolved_reference:{}.{}",
                                    source_type,
                                    field.name()
                                ))
                            })?;
                        push_reference(&mut decisions, token.to_string(), id, Action::Read);
                    }
                }
                FieldKind::Tags => {
                    let changed = is_changed_reference(row.entity, field, &stored, &merged)?;
                    match merged.get(field.column()) {
                        None | Some(Value::Null) if stored.is_none() => {}
                        Some(Value::Array(tags)) if changed => {
                            for tag in tags {
                                let id = reference_uuid(Some(tag))?.ok_or_else(|| {
                                    AppError::Validation(
                                        "inventory_preflight:reference_attributes".into(),
                                    )
                                })?;
                                push_reference(
                                    &mut decisions,
                                    "extras.tag".into(),
                                    id,
                                    Action::Read,
                                );
                            }
                        }
                        _ if changed => {
                            return Err(AppError::Validation(
                                "inventory_preflight:reference_attributes".into(),
                            ));
                        }
                        _ => {}
                    }
                }
                FieldKind::GenericReference {
                    type_column,
                    allowed,
                    ..
                } => {
                    let id = reference_uuid(merged.get(field.column()))?;
                    let type_id = reference_uuid(merged.get(type_column))?;
                    let was_assigned =
                        row.entity == E::IpAddress && field.name() == "assigned_object";
                    if let (Some(id), Some(type_id)) = (id, type_id)
                        && (was_assigned
                            || is_changed_reference(row.entity, field, &stored, &merged)?)
                    {
                        let target = content_type_token_for_id(tx, type_id)
                            .await?
                            .and_then(|token| {
                                allowed.iter().copied().find(|target| {
                                    target.content_type().is_some_and(|(app, model)| {
                                        format!("{app}.{model}") == token
                                    })
                                })
                            })
                            .ok_or_else(|| {
                                AppError::Validation("inventory_preflight:reference_type".into())
                            })?;
                        push_reference(
                            &mut decisions,
                            entity_token(target)?,
                            id,
                            if row.entity == E::IpAddress && field.name() == "assigned_object" {
                                Action::Update
                            } else {
                                Action::Read
                            },
                        );
                    } else if id.is_some() != type_id.is_some() {
                        return Err(AppError::Validation(
                            "inventory_preflight:reference_attributes".into(),
                        ));
                    }
                }
                _ => {}
            }
        }
    }
    Ok(decisions)
}

async fn content_type_token_for_id(
    tx: &mut Transaction<'_, Postgres>,
    type_id: Uuid,
) -> Result<Option<String>, AppError> {
    Ok(sqlx::query_as::<_, (String, String)>(
        "SELECT app_label, model FROM inventory_content_type WHERE id=$1",
    )
    .bind(type_id)
    .fetch_optional(&mut **tx)
    .await?
    .map(|(app, model)| format!("{app}.{model}")))
}

pub(super) async fn authorize_bound_reference(
    tx: &mut Transaction<'_, Postgres>,
    entity: E,
    id: Uuid,
    domain_id: Uuid,
    authorisation: &dyn InventoryCommitAuthorisation,
) -> Result<(), AppError> {
    let decision = ReferenceDecision {
        token: content_type_token(entity)?,
        id,
        action: Action::Read,
    };
    authorize_reference_decision(tx, &decision, false, &[], domain_id, authorisation).await
}

pub(super) async fn authorize_original_admitted_references(
    tx: &mut Transaction<'_, Postgres>,
    planned: &[PlannedRow],
    domain_id: Uuid,
    authorisation: &dyn InventoryCommitAuthorisation,
) -> Result<AdmittedReferenceReceipt, AppError> {
    let decisions = build_admitted_reference_decisions(tx, planned).await?;
    for decision in &decisions {
        authorize_reference_decision(tx, decision, true, planned, domain_id, authorisation).await?;
    }
    Ok(AdmittedReferenceReceipt(decisions))
}

pub(super) async fn authorize_final_admitted_references(
    tx: &mut Transaction<'_, Postgres>,
    receipt: AdmittedReferenceReceipt,
    domain_id: Uuid,
    authorisation: &dyn InventoryCommitAuthorisation,
) -> Result<(), AppError> {
    for decision in &receipt.0 {
        authorize_reference_decision(tx, decision, false, &[], domain_id, authorisation).await?;
    }
    Ok(())
}

/// Decide the READ of each address group a selector set newly attaches.
///
/// A selector row records a pointer, so the parent collection action says
/// nothing about the visibility of the attached group; the group's own stored
/// row decides. The decisions join the admitted-reference receipt, so the
/// canonical final replay re-reads them after every write wait instead of
/// trusting this pre-write check.
pub(super) async fn authorize_attached_group_reads(
    tx: &mut Transaction<'_, Postgres>,
    receipt: &mut AdmittedReferenceReceipt,
    groups: &[Uuid],
    planned: &[PlannedRow],
    domain_id: Uuid,
    authorisation: &dyn InventoryCommitAuthorisation,
) -> Result<(), AppError> {
    let token = entity_token(E::AddressGroup)?;
    let mut decisions = Vec::with_capacity(groups.len());
    for id in groups {
        let decision = ReferenceDecision {
            token: token.clone(),
            id: *id,
            action: Action::Read,
        };
        authorize_reference_decision(tx, &decision, true, planned, domain_id, authorisation)
            .await?;
        decisions.push(decision);
    }
    receipt.0.extend(decisions);
    Ok(())
}

async fn holds_plan_binding(
    tx: &mut Transaction<'_, Postgres>,
    row: &PlannedRow,
    domain_id: Uuid,
) -> Result<bool, AppError> {
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT true FROM sync_inventory_binding WHERE domain_id=$1 \
         AND source_entity=$2 AND external_id=$3 AND target_entity=$4 AND local_id=$5 FOR SHARE",
    )
    .bind(domain_id)
    .bind(&row.source_entity)
    .bind(&row.external_id)
    .bind(row.entity.target_key())
    .bind(row.local_id)
    .fetch_optional(&mut **tx)
    .await?
    .is_some())
}

/// Check both stored and proposed native records before writing admitted models.
pub(super) async fn authorize_admitted_mutations(
    tx: &mut Transaction<'_, Postgres>,
    planned: &[PlannedRow],
    changed: &HashSet<(E, Uuid)>,
    domain_id: Uuid,
    authorisation: &dyn InventoryCommitAuthorisation,
) -> Result<AdmittedMutationReceipt, AppError> {
    if domain_id.is_nil() {
        return Err(AppError::Validation("inventory_scope:nil_identity".into()));
    }
    let mut receipt = Vec::new();
    for row in planned
        .iter()
        .filter(|row| admitted_native_mutation(row.entity))
    {
        if row.local_id.is_nil() {
            return Err(AppError::Validation("inventory_scope:nil_identity".into()));
        }
        if !changed.contains(&(row.entity, row.local_id))
            && holds_plan_binding(tx, row, domain_id).await?
        {
            continue;
        }
        let table = row
            .entity
            .table()
            .ok_or_else(|| AppError::Internal("inventory_preflight:mutation_table".into()))?;
        let old: Option<Value> = {
            let mut query = sqlx::QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
            query
                .push(table)
                .push(" t WHERE id=")
                .push_bind(row.local_id)
                .push(" FOR UPDATE");
            query.build_query_scalar().fetch_optional(&mut **tx).await?
        };
        let action = if old.is_some() {
            Action::Update
        } else {
            Action::Create
        };
        let preimage = if let Some(mut record) = old.clone() {
            project_junctions(tx, row.entity, row.local_id, None, &mut record).await?;
            let attributes = super::with_sync_binding_scope(
                &mut **tx,
                row.entity,
                row.local_id,
                domain_id,
                mutation_policy_attributes(row.entity, &record)?,
            )
            .await?;
            authorisation
                .ensure_mutation_access(Action::Update, row.local_id, attributes.clone())
                .await?;
            Some(attributes)
        } else {
            None
        };
        let mut proposed = match old {
            Some(record) => record,
            None => create_projection(tx, row).await?,
        };
        let object = proposed.as_object_mut().ok_or_else(|| {
            AppError::Validation("inventory_preflight:mutation_attributes".into())
        })?;
        for column in &row.columns {
            if action == Action::Update && !column.updatable {
                continue;
            }
            object.insert(column.column.to_string(), native_column(&column.value)?);
        }
        project_junctions(tx, row.entity, row.local_id, Some(row), &mut proposed).await?;
        let postimage = mutation_policy_attributes(row.entity, &proposed)?;
        let postimage = if action == Action::Create {
            let mut postimage = postimage;
            let object = postimage.as_object_mut().ok_or_else(|| {
                AppError::Validation("inventory_preflight:mutation_attributes".into())
            })?;
            object.insert(
                super::SYNC_DOMAIN_CONDITION_KEY.into(),
                Value::String(domain_id.to_string()),
            );
            postimage
        } else {
            super::with_sync_binding_scope(
                &mut **tx,
                row.entity,
                row.local_id,
                domain_id,
                postimage,
            )
            .await?
        };
        authorisation
            .ensure_mutation_access(action.clone(), row.local_id, postimage)
            .await?;
        receipt.push(AdmittedMutationDecision {
            entity: row.entity,
            id: row.local_id,
            action,
            preimage,
        });
    }
    Ok(AdmittedMutationReceipt(receipt))
}

/// Replay the recorded preimage and the stored result after every write wait.
pub(super) async fn authorize_final_admitted_mutations(
    tx: &mut Transaction<'_, Postgres>,
    receipt: AdmittedMutationReceipt,
    domain_id: Uuid,
    authorisation: &dyn InventoryCommitAuthorisation,
) -> Result<(), AppError> {
    for decision in receipt.0 {
        let table = decision
            .entity
            .table()
            .ok_or_else(|| AppError::Internal("inventory_preflight:mutation_table".into()))?;
        let mut record: Value = {
            let mut query = sqlx::QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
            query
                .push(table)
                .push(" t WHERE id=")
                .push_bind(decision.id);
            query.build_query_scalar().fetch_optional(&mut **tx).await?
        }
        .ok_or_else(|| AppError::Validation("inventory_preflight:mutation_missing".into()))?;
        project_junctions(tx, decision.entity, decision.id, None, &mut record).await?;
        let postimage = super::with_sync_binding_scope(
            &mut **tx,
            decision.entity,
            decision.id,
            domain_id,
            mutation_policy_attributes(decision.entity, &record)?,
        )
        .await?;
        if decision.action == Action::Update {
            let preimage = decision.preimage.ok_or_else(|| {
                AppError::Internal("inventory_preflight:mutation_preimage".into())
            })?;
            authorisation
                .ensure_mutation_access(Action::Update, decision.id, preimage)
                .await?;
        }
        authorisation
            .ensure_mutation_access(decision.action, decision.id, postimage)
            .await?;
    }
    Ok(())
}

/// Authorize actual component-template writes before any inventory mutation.
/// The plan carries resolved final references, not the temporary first-pass row.
pub(super) async fn authorize_mutations(
    tx: &mut Transaction<'_, Postgres>,
    planned: &[PlannedRow],
    changed: &HashSet<(E, Uuid)>,
    domain_id: Uuid,
    authorisation: &dyn InventoryCommitAuthorisation,
) -> Result<ComponentMutationReceipt, AppError> {
    if domain_id.is_nil() {
        return Err(AppError::Validation("inventory_scope:nil_identity".into()));
    }
    let mut receipt = Vec::new();
    let references =
        authorize_original_inventory_components(tx, planned, domain_id, authorisation).await?;
    for row in planned {
        let Some(template) = kind(row.entity) else {
            continue;
        };
        // Matching values do not authorize creating a binding to an existing row.
        if !changed.contains(&(row.entity, row.local_id))
            && holds_plan_binding(tx, row, domain_id).await?
        {
            continue;
        }
        let table = row
            .entity
            .table()
            .ok_or_else(|| AppError::Internal("template table missing".into()))?;
        let old: Option<Value> = {
            let mut query = sqlx::QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
            query
                .push(table)
                .push(" t WHERE id=")
                .push_bind(row.local_id)
                .push(" FOR UPDATE");
            query.build_query_scalar().fetch_optional(&mut **tx).await?
        };
        let action = if old.is_some() {
            Action::Update
        } else {
            Action::Create
        };
        let preimage = if let Some(mut persisted) = old.clone() {
            persisted["object_type"] = json!(template.content_type());
            let attributes = super::with_sync_binding_scope(
                &mut **tx,
                row.entity,
                row.local_id,
                domain_id,
                persisted,
            )
            .await?;
            authorisation
                .ensure_mutation_access(Action::Update, row.local_id, attributes.clone())
                .await?;
            Some(attributes)
        } else {
            None
        };
        let mut proposed = old.unwrap_or_else(|| template.create_defaults(row.local_id));
        {
            let object = proposed.as_object_mut().ok_or_else(|| {
                AppError::Validation("inventory_preflight:mutation_attributes".into())
            })?;
            for column in &row.columns {
                if action == Action::Update && !column.updatable {
                    continue;
                }
                object.insert(column.column.to_string(), native_column(&column.value)?);
            }
            object.insert("object_type".into(), json!(template.content_type()));
        }
        let proposed = if action == Action::Create {
            // A true CREATE has no binding to read a domain from: the
            // server-resolved operation domain is the only scope it may state.
            let mut proposed = proposed;
            proposed
                .as_object_mut()
                .ok_or_else(|| {
                    AppError::Validation("inventory_preflight:mutation_attributes".into())
                })?
                .insert(
                    super::SYNC_DOMAIN_CONDITION_KEY.into(),
                    Value::String(domain_id.to_string()),
                );
            proposed
        } else {
            super::with_sync_binding_scope(&mut **tx, row.entity, row.local_id, domain_id, proposed)
                .await?
        };
        authorisation
            .ensure_mutation_access(action.clone(), row.local_id, proposed)
            .await?;
        receipt.push(ComponentMutationDecision {
            entity: row.entity,
            id: row.local_id,
            action,
            preimage,
        });
    }
    let mut owners = HashSet::new();
    let mut previous_owners = HashSet::new();
    for row in planned.iter().filter(|row| {
        row.entity == E::PortTemplateMapping && changed.contains(&(row.entity, row.local_id))
    }) {
        let previous: Option<Uuid> =
            sqlx::query_scalar("SELECT front_port_id FROM dcim_porttemplatemapping WHERE id=$1")
                .bind(row.local_id)
                .fetch_optional(&mut **tx)
                .await?;
        if let Some(id) = previous {
            owners.insert(id);
            previous_owners.insert(id);
        }
        let next = row
            .columns
            .iter()
            .find(|column| column.column == "front_port_id")
            .and_then(|column| match &column.value {
                ColumnValue::Uuid(Some(id)) => Some(*id),
                _ => None,
            })
            .ok_or_else(|| {
                AppError::Validation("inventory_preflight:template_mapping_front".into())
            })?;
        owners.insert(next);
    }
    let mut owners: Vec<_> = owners.into_iter().collect();
    owners.sort_unstable();
    for id in owners {
        let persisted: Option<Value> = sqlx::query_scalar(
            "SELECT to_jsonb(t) FROM dcim_frontporttemplate t WHERE id=$1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(mut record) = persisted {
            record["object_type"] = json!(K::FrontPort.content_type());
            let attributes = super::with_sync_binding_scope(
                &mut **tx,
                E::FrontPortTemplate,
                id,
                domain_id,
                record,
            )
            .await?;
            authorisation
                .ensure_mutation_access(Action::Update, id, attributes.clone())
                .await?;
            receipt.push(ComponentMutationDecision {
                entity: E::FrontPortTemplate,
                id,
                action: Action::Update,
                preimage: Some(attributes),
            });
        } else if previous_owners.contains(&id)
            || !planned.iter().any(|row| {
                row.entity == E::FrontPortTemplate
                    && row.local_id == id
                    && changed.contains(&(row.entity, id))
            })
        {
            return Err(AppError::Validation(
                "inventory_preflight:template_mapping_front".into(),
            ));
        }
    }
    Ok(ComponentMutationReceipt {
        mutations: receipt,
        references,
    })
}

/// Replay component-template preimage and stored postimage after all waits.
pub(super) async fn authorize_final_component_mutations(
    tx: &mut Transaction<'_, Postgres>,
    receipt: ComponentMutationReceipt,
    domain_id: Uuid,
    authorisation: &dyn InventoryCommitAuthorisation,
) -> Result<(), AppError> {
    for reference in &receipt.references {
        authorize_reference_decision(tx, reference, false, &[], domain_id, authorisation).await?;
    }
    for decision in receipt.mutations {
        let table = decision
            .entity
            .table()
            .ok_or_else(|| AppError::Internal("template table missing".into()))?;
        let template = kind(decision.entity)
            .ok_or_else(|| AppError::Internal("template kind missing".into()))?;
        let mut record: Value = {
            let mut query = sqlx::QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
            query
                .push(table)
                .push(" t WHERE id=")
                .push_bind(decision.id);
            query.build_query_scalar().fetch_optional(&mut **tx).await?
        }
        .ok_or_else(|| AppError::Validation("inventory_preflight:mutation_missing".into()))?;
        record["object_type"] = json!(template.content_type());
        if decision.action == Action::Update {
            let preimage = decision.preimage.ok_or_else(|| {
                AppError::Internal("inventory_preflight:mutation_preimage".into())
            })?;
            authorisation
                .ensure_mutation_access(Action::Update, decision.id, preimage)
                .await?;
        }
        let postimage = super::with_sync_binding_scope(
            &mut **tx,
            decision.entity,
            decision.id,
            domain_id,
            record,
        )
        .await?;
        authorisation
            .ensure_mutation_access(decision.action, decision.id, postimage)
            .await?;
    }
    Ok(())
}

// Evaluate the final binding against original target attributes before any row
// changes. Explicitly removed bindings require no READ of the former target.
async fn authorize_original_inventory_components(
    tx: &mut Transaction<'_, Postgres>,
    planned: &[PlannedRow],
    domain_id: Uuid,
    authorisation: &dyn InventoryCommitAuthorisation,
) -> Result<Vec<ReferenceDecision>, AppError> {
    let mut receipt = Vec::new();
    let mut items: HashSet<Uuid> = planned
        .iter()
        .filter(|row| row.entity == E::InventoryItem)
        .map(|row| row.local_id)
        .collect();
    for row in planned.iter().filter(|row| row.entity == E::Interface) {
        let dependents: Vec<Uuid> = sqlx::query_scalar(
            "SELECT item.id FROM dcim_inventoryitem item JOIN inventory_content_type ct ON ct.id=item.component_type_id WHERE item.component_id=$1 AND ct.app_label='dcim' AND ct.model='interface'",
        ).bind(row.local_id).fetch_all(&mut **tx).await?;
        items.extend(dependents);
    }
    let mut items: Vec<_> = items.into_iter().collect();
    items.sort_unstable();
    for id in items {
        let old: Option<(Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
            "SELECT component_id, component_type_id FROM dcim_inventoryitem WHERE id=$1",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
        let existed = old.is_some();
        let (mut component, mut component_type) = old.unwrap_or((None, None));
        if let Some(row) = planned
            .iter()
            .find(|row| row.entity == E::InventoryItem && row.local_id == id)
        {
            for column in &row.columns {
                if existed && !column.updatable {
                    continue;
                }
                let destination = match column.column {
                    "component_id" => &mut component,
                    "component_type_id" => &mut component_type,
                    _ => continue,
                };
                *destination = match &column.value {
                    ColumnValue::Uuid(value) => *value,
                    _ => {
                        return Err(AppError::Validation(
                            "inventory_preflight:inventory_component".into(),
                        ));
                    }
                };
            }
        }
        let (component, component_type) = match (component, component_type) {
            (None, None) => continue,
            (Some(component), Some(component_type)) => (component, component_type),
            _ => {
                return Err(AppError::Validation(
                    "inventory_preflight:inventory_component".into(),
                ));
            }
        };
        match lookup_runtime_interface_component(&mut **tx, component_type, component).await? {
            RuntimeInterfaceComponent::Found { mut attributes, .. } => {
                attributes["object_type"] = json!("dcim.interface");
                let attributes = super::with_sync_binding_scope(
                    &mut **tx,
                    E::Interface,
                    component,
                    domain_id,
                    attributes,
                )
                .await?;
                authorisation
                    .ensure_reference_access(component, attributes)
                    .await?;
                push_reference(
                    &mut receipt,
                    "dcim.interface".into(),
                    component,
                    Action::Read,
                );
            }
            RuntimeInterfaceComponent::Missing
                if planned
                    .iter()
                    .any(|row| row.entity == E::Interface && row.local_id == component) =>
            {
                push_reference(
                    &mut receipt,
                    "dcim.interface".into(),
                    component,
                    Action::Read,
                );
            }
            RuntimeInterfaceComponent::Missing | RuntimeInterfaceComponent::OtherType => {
                return Err(AppError::Validation(
                    "inventory_preflight:inventory_component".into(),
                ));
            }
        }
    }
    Ok(receipt)
}

/// Called after the two-pass write, before commit, while the hardware graph is locked.
pub(super) async fn validate(
    tx: &mut Transaction<'_, Postgres>,
    planned: &[PlannedRow],
    domain_id: Uuid,
    authorisation: &dyn InventoryCommitAuthorisation,
) -> Result<(), AppError> {
    validate_inventory_components(tx, planned, domain_id, authorisation).await?;
    let mut affected: HashSet<(E, Uuid)> = planned
        .iter()
        .filter_map(|row| kind(row.entity).map(|_| (row.entity, row.local_id)))
        .collect();
    for row in planned
        .iter()
        .filter(|row| row.entity == E::PortTemplateMapping)
    {
        let front: Uuid =
            sqlx::query_scalar("SELECT front_port_id FROM dcim_porttemplatemapping WHERE id=$1")
                .bind(row.local_id)
                .fetch_one(&mut **tx)
                .await?;
        affected.insert((E::FrontPortTemplate, front));
    }
    for row in planned {
        if let Some((app, model)) = row.entity.content_type() {
            let token = format!("{app}.{model}");
            if INVENTORY_ITEM_TEMPLATE_COMPONENT_OBJECT_TYPES.contains(&token.as_str()) {
                let ids: Vec<Uuid> = sqlx::query_scalar(
                    "SELECT item.id FROM dcim_inventoryitemtemplate item JOIN inventory_content_type ct ON ct.id=item.component_type_id WHERE item.component_id=$1 AND ct.app_label=$2 AND ct.model=$3",
                )
                .bind(row.local_id)
                .bind(app)
                .bind(model)
                .fetch_all(&mut **tx)
                .await?;
                affected.extend(ids.into_iter().map(|id| (E::InventoryItemTemplate, id)));
            }
        }
        let dependency = match row.entity {
            E::DeviceType => Some((
                E::DeviceBayTemplate,
                "SELECT id FROM dcim_devicebaytemplate WHERE device_type_id=$1",
            )),
            E::RearPortTemplate => Some((
                E::FrontPortTemplate,
                "SELECT DISTINCT front_port_id FROM dcim_porttemplatemapping WHERE rear_port_id=$1",
            )),
            E::PowerPortTemplate => Some((
                E::PowerOutletTemplate,
                "SELECT id FROM dcim_poweroutlettemplate WHERE power_port_id=$1",
            )),
            E::InterfaceTemplate => Some((
                E::InterfaceTemplate,
                "SELECT id FROM dcim_interfacetemplate WHERE bridge_id=$1",
            )),
            E::InventoryItemTemplate => Some((
                E::InventoryItemTemplate,
                "SELECT id FROM dcim_inventoryitemtemplate WHERE parent_id=$1",
            )),
            _ => None,
        };
        if let Some((entity, query)) = dependency {
            let ids: Vec<Uuid> = sqlx::query_scalar(query)
                .bind(row.local_id)
                .fetch_all(&mut **tx)
                .await?;
            affected.extend(ids.into_iter().map(|id| (entity, id)));
        }
    }
    let mut affected: Vec<_> = affected.into_iter().collect();
    affected.sort_unstable();
    for (entity, id) in affected {
        let table = entity
            .table()
            .ok_or_else(|| AppError::Internal("template table missing".into()))?;
        let mut record: Value = {
            let mut query = sqlx::QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
            query.push(table).push(" t WHERE id=").push_bind(id);
            query.build_query_scalar().fetch_one(&mut **tx).await?
        };
        let (app, model) = entity
            .content_type()
            .ok_or_else(|| AppError::Internal("template content type missing".into()))?;
        record["object_type"] = json!(format!("{app}.{model}"));
        let attributes =
            super::with_sync_binding_scope(&mut **tx, entity, id, domain_id, record.clone())
                .await?;
        authorisation
            .ensure_reference_access(id, attributes)
            .await?;
        let mut changes = json!({});
        if entity == E::FrontPortTemplate {
            let mismatch: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM dcim_porttemplatemapping m JOIN dcim_frontporttemplate f ON f.id=m.front_port_id WHERE m.front_port_id=$1 AND (m.device_type_id IS DISTINCT FROM f.device_type_id OR m.module_type_id IS DISTINCT FROM f.module_type_id))")
                .bind(id).fetch_one(&mut **tx).await?;
            if mismatch {
                return Err(AppError::Validation(
                    "inventory_preflight:template_mapping_parent".into(),
                ));
            }
            let mappings: Value = sqlx::query_scalar("SELECT COALESCE(jsonb_agg(jsonb_build_object('position', front_port_position, 'rear_port', rear_port_id, 'rear_port_position', rear_port_position) ORDER BY front_port_position), '[]'::jsonb) FROM dcim_porttemplatemapping WHERE front_port_id=$1")
                .bind(id).fetch_one(&mut **tx).await?;
            changes["rear_ports"] = mappings;
        }
        let template =
            kind(entity).ok_or_else(|| AppError::Internal("template kind missing".into()))?;
        template.validate(&record)?;
        let mut authorize = ReferenceAuthorizer {
            authorisation,
            domain_id: Some(domain_id),
        };
        template
            .validate_references(tx, &record, id, &changes, false, &mut authorize)
            .await?;
        ensure_inventory_sibling_name_unique(tx, template, &record, id, false, &mut authorize)
            .await?;
    }
    Ok(())
}

// Validate final stored bindings, including omitted components and reverse
// dependencies of moved interfaces, under the transfer's hardware graph lock.
async fn validate_inventory_components(
    tx: &mut Transaction<'_, Postgres>,
    planned: &[PlannedRow],
    domain_id: Uuid,
    authorisation: &dyn InventoryCommitAuthorisation,
) -> Result<(), AppError> {
    let mut items: HashSet<Uuid> = planned
        .iter()
        .filter(|row| row.entity == E::InventoryItem)
        .map(|row| row.local_id)
        .collect();
    for row in planned.iter().filter(|row| row.entity == E::Interface) {
        let dependents: Vec<Uuid> = sqlx::query_scalar(
            "SELECT item.id FROM dcim_inventoryitem item JOIN inventory_content_type ct ON ct.id=item.component_type_id WHERE item.component_id=$1 AND ct.app_label='dcim' AND ct.model='interface'",
        ).bind(row.local_id).fetch_all(&mut **tx).await?;
        items.extend(dependents);
    }
    let mut items: Vec<_> = items.into_iter().collect();
    items.sort_unstable();
    for id in items {
        let (device, component, component_type): (Uuid, Option<Uuid>, Option<Uuid>) =
            sqlx::query_as("SELECT device_id, component_id, component_type_id FROM dcim_inventoryitem WHERE id=$1")
                .bind(id).fetch_one(&mut **tx).await?;
        let (component, component_type) = match (component, component_type) {
            (None, None) => continue,
            (Some(component), Some(component_type)) => (component, component_type),
            _ => {
                return Err(AppError::Validation(
                    "inventory_preflight:inventory_component".into(),
                ));
            }
        };
        let (target_device, mut attributes) =
            match lookup_runtime_interface_component(&mut **tx, component_type, component).await? {
                RuntimeInterfaceComponent::Found { device, attributes } => (device, attributes),
                RuntimeInterfaceComponent::Missing | RuntimeInterfaceComponent::OtherType => {
                    return Err(AppError::Validation(
                        "inventory_preflight:inventory_component".into(),
                    ));
                }
            };
        attributes["object_type"] = json!("dcim.interface");
        let attributes = super::with_sync_binding_scope(
            &mut **tx,
            E::Interface,
            component,
            domain_id,
            attributes,
        )
        .await?;
        authorisation
            .ensure_reference_access(component, attributes)
            .await?;
        ensure_interface_component_device(device, target_device)?;
    }
    Ok(())
}
