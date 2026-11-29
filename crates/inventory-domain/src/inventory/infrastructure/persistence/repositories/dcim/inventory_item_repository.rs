//! Inventory item repository — typed read scope and transaction-bound writers.
//!
//! `dcim.inventoryitem` is a registered coarse public type: its closed
//! projection is the row identity plus the `object_type` discriminator, so no
//! Device/site/role facet is invented here. The caller's typed `Read ×
//! Inventory` row predicate decides the page, the `COUNT(*) OVER()` total and
//! the empty-page count fallback, so a hidden row is never counted.
//!
//! Every public writer decides on its own transaction, after the shared
//! membership → hardware-graph lock order: the candidate `Create` before the
//! insert (a denied caller cannot probe a reference or a conflict), a `Read` on
//! each newly attached reference locked `FOR SHARE`, the same decisions replayed
//! immediately before commit, and a stored echo read back on the transaction.
//! `device_id` is a connection target, so its reference decision also takes the
//! typed `Read × CONNECTION_TARGET` ceiling.
//!
//! Runtime sqlx only (`sqlx::query` + `.bind`) so the crate type-checks and the
//! contract verifies via `cargo check` without a database.
//!
//! NOTE: `dcim_inventoryitem` HAS the piping envelope columns (`external_id`,
//! `piping_synced_at`, `tags`), but this repository neither reads nor
//! writes them — as with the other half of the inventory repositories.
//! Nothing populates `external_id` anywhere today, so this is an
//! unfinished envelope rather than a data-loss path; wire it up here when
//! the sync engine actually starts writing it.
//!
//! MPTT columns (`lft`, `rght`, `tree_id`, `level`) are seeded to 0 on INSERT
//! and are not updated by this repository — tree maintenance is left to the
//! application layer or a future MPTT migration.

use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{Acquire, PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::{
    closed_reference_projection, current_reference_read,
};
use crate::inventory::domain::ObjectRef;
use crate::inventory::domain::content_type;
use crate::inventory::domain::native::dataflow::{DataflowEndpoint, EndpointType};
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, filter_column, push_order_by, push_search_ilike,
    push_string_in, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of an inventory item.
const INVENTORY_ITEM_CONTENT_TYPE: &str = "dcim.inventoryitem";

/// `parent_id` points at another row of the same class.
const INVENTORY_ITEM_PARENT_CONTENT_TYPE: &str = "dcim.inventoryitem";

/// `device_id` is the owning Device.
const INVENTORY_ITEM_DEVICE_CONTENT_TYPE: &str = "dcim.device";

/// `role_id` is an inventory item role.
const INVENTORY_ITEM_ROLE_CONTENT_TYPE: &str = "dcim.inventoryitemrole";

/// `manufacturer_id` is a manufacturer.
const INVENTORY_ITEM_MANUFACTURER_CONTENT_TYPE: &str = "dcim.manufacturer";

/// The row predicate of `dcim.inventoryitem`. The class is a registered coarse
/// public type with empty declared keys, so a stored constraint naming another
/// facet is unrepresentable here and compiles to "no row", never to an invented
/// column.
const INVENTORY_ITEM_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "dcim_inventoryitem.id",
    object_type: "'dcim.inventoryitem'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn inventory_item_policy_attributes() -> Value {
    json!({"object_type": INVENTORY_ITEM_CONTENT_TYPE})
}

/// A runtime component lookup performed while the hardware graph is locked.
pub enum RuntimeInterfaceComponent {
    OtherType,
    Missing,
    Found {
        device: Option<Uuid>,
        attributes: serde_json::Value,
    },
}

pub async fn lookup_runtime_interface_component(
    connection: &mut PgConnection,
    component_type: Uuid,
    component: Uuid,
) -> Result<RuntimeInterfaceComponent, AppError> {
    let interface_type: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM inventory_content_type WHERE id=$1 AND app_label='dcim' AND model='interface')")
        .bind(component_type).fetch_one(&mut *connection).await?;
    if !interface_type {
        return Ok(RuntimeInterfaceComponent::OtherType);
    }
    let row: Option<(Option<Uuid>, serde_json::Value)> =
        sqlx::query_as("SELECT device_id, to_jsonb(i) FROM dcim_interface i WHERE id=$1")
            .bind(component)
            .fetch_optional(&mut *connection)
            .await?;
    Ok(match row {
        Some((device, attributes)) => RuntimeInterfaceComponent::Found { device, attributes },
        None => RuntimeInterfaceComponent::Missing,
    })
}

pub fn ensure_interface_component_device(
    device: Uuid,
    target: Option<Uuid>,
) -> Result<(), AppError> {
    if Some(device) != target {
        return Err(AppError::Validation(
            "inventory_preflight:inventory_component_device".into(),
        ));
    }
    Ok(())
}

async fn validate_native_interface_component(
    connection: &mut PgConnection,
    device: Uuid,
    component_type: Option<Uuid>,
    component: Option<Uuid>,
) -> Result<(), AppError> {
    let (Some(component_type), Some(component)) = (component_type, component) else {
        return Ok(());
    };
    match lookup_runtime_interface_component(connection, component_type, component).await? {
        RuntimeInterfaceComponent::OtherType => Ok(()),
        RuntimeInterfaceComponent::Missing => Err(AppError::Validation(
            "inventory_preflight:inventory_component".into(),
        )),
        RuntimeInterfaceComponent::Found { device: target, .. } => {
            ensure_interface_component_device(device, target)
        }
    }
}

pub const INVENTORY_ITEM_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "device_id",
        "device_id",
        "device_id",
        "device_id",
        "devices",
        "inventory.inventoryItems.columns.device",
    ),
    ListColumn::fk_filter(
        "parent_id",
        "parent_id",
        "parent_id",
        "parent_id",
        "inventoryItems",
        "inventory.inventoryItems.columns.parent",
    ),
    ListColumn::fk_filter(
        "role_id",
        "role_id",
        "role_id",
        "role_id",
        "inventoryItemRoles",
        "inventory.inventoryItems.columns.role",
    ),
    ListColumn::fk_filter(
        "manufacturer_id",
        "manufacturer_id",
        "manufacturer_id",
        "manufacturer_id",
        "manufacturers",
        "inventory.inventoryItems.columns.manufacturer",
    ),
    ListColumn::sortable("name", "name", "inventory.inventoryItems.columns.name"),
    ListColumn::sortable("label", "label", "inventory.inventoryItems.columns.label"),
    ListColumn::sortable(
        "part_id",
        "part_id",
        "inventory.inventoryItems.columns.partId",
    ),
    ListColumn::sortable(
        "serial",
        "serial",
        "inventory.inventoryItems.columns.serial",
    ),
    ListColumn::sortable(
        "asset_tag",
        "asset_tag",
        "inventory.inventoryItems.columns.assetTag",
    ),
    ListColumn::enum_filter(
        "discovered",
        "discovered",
        "discovered::text",
        "inventory.inventoryItems.columns.discovered",
    ),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.inventoryItems.columns.description",
    ),
    ListColumn::enum_filter(
        "status",
        "status",
        "status",
        "inventory.inventoryItems.columns.status",
    ),
    ListColumn::fk_filter(
        "component_type_id",
        "component_type_id",
        "component_type_id",
        "component_type_id",
        "contentTypes",
        "inventory.inventoryItems.columns.componentType",
    ),
    ListColumn::fk_filter(
        "component_id",
        "component_id",
        "component_id",
        "component_id",
        "components",
        "inventory.inventoryItems.columns.component",
    ),
];

/// Representation of a `dcim_inventoryitem` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct InventoryItemRecord {
    pub id: Uuid,
    pub device_id: Uuid,
    pub parent_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub manufacturer_id: Option<Uuid>,
    pub name: String,
    pub label: String,
    pub part_id: String,
    pub serial: String,
    pub asset_tag: Option<String>,
    pub discovered: bool,
    pub description: String,
    pub status: String,
    pub component_type_id: Option<Uuid>,
    pub component_id: Option<Uuid>,
    /// The rendered polymorphic component reference. A list or detail read leaves
    /// it `None` and the route fills it through the visible association resolver;
    /// a mutation echo materializes it on the writer's own transaction.
    pub component: Option<ObjectRef>,
    pub custom_fields: Option<serde_json::Value>,
}

/// Input for creating a new `dcim_inventoryitem` row.
#[derive(Debug, Clone)]
pub struct NewInventoryItem {
    pub id: Uuid,
    pub device_id: Uuid,
    pub parent_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub manufacturer_id: Option<Uuid>,
    pub name: String,
    pub label: Option<String>,
    pub part_id: Option<String>,
    pub serial: Option<String>,
    pub asset_tag: Option<String>,
    pub discovered: Option<bool>,
    pub description: Option<String>,
    pub status: Option<String>,
    pub component_type_id: Option<Uuid>,
    pub component_id: Option<Uuid>,
}

/// Fields that may be updated on an existing `dcim_inventoryitem` row.
#[derive(Debug, Clone)]
pub struct UpdateInventoryItem {
    pub parent_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub manufacturer_id: Option<Uuid>,
    pub name: Option<String>,
    pub label: Option<String>,
    pub part_id: Option<String>,
    pub serial: Option<String>,
    pub asset_tag: Option<String>,
    pub discovered: Option<bool>,
    pub description: Option<String>,
    pub status: Option<String>,
    pub component_type_id: Option<Uuid>,
    pub component_id: Option<Uuid>,
}

/// Result of a bulk-create operation.
#[derive(Debug, Clone)]
pub struct BulkInventoryItemResult {
    pub created: Vec<InventoryItemRecord>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct InventoryItemFilter {
    pub device_id: Vec<Uuid>,
    pub parent_id: Vec<Uuid>,
    pub role_id: Vec<Uuid>,
    pub manufacturer_id: Vec<Uuid>,
    pub discovered: Vec<String>,
    pub status: Vec<String>,
    pub component_type_id: Vec<Uuid>,
    pub component_id: Vec<Uuid>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row and a filter or search never reaches one.
    pub visibility: Option<VisibilityPredicate>,
}

impl InventoryItemFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some()
            || self.search.is_some()
            || !self.device_id.is_empty()
            || !self.parent_id.is_empty()
            || !self.role_id.is_empty()
            || !self.manufacturer_id.is_empty()
            || !self.discovered.is_empty()
            || !self.status.is_empty()
            || !self.component_type_id.is_empty()
            || !self.component_id.is_empty()
    }
}

/// One reference the request newly attaches. A create attaches every stated
/// reference; an update only those whose stored value actually changes.
#[derive(Debug, Clone)]
enum InventoryItemReference {
    Device(Uuid),
    Parent(Uuid),
    Role(Uuid),
    Manufacturer(Uuid),
    Component { type_id: Uuid, component_id: Uuid },
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait InventoryItemRepository: Send + Sync {
    /// The one inventory-item detail read: the caller's typed Inventory row
    /// predicate decides the row.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<InventoryItemRecord>, AppError>;
    async fn list(
        &self,
        filter: InventoryItemFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<InventoryItemRecord>, i64), AppError>;
    /// Insert one item, decided by the canonical authorizer on the candidate row
    /// and on every newly attached reference.
    async fn create(
        &self,
        new_item: &NewInventoryItem,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<InventoryItemRecord, AppError>;
    /// Apply the payload's own columns to the locked row.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateInventoryItem,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<InventoryItemRecord>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewInventoryItem],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkInventoryItemResult, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// The one row projection shared by the list candidate set, the detail read and
/// the writer's stored echo. The rendered `component` label is decided by the
/// route's visible association resolver, never by a privileged lookup here.
const INVENTORY_ITEM_SELECT_HEAD: &str = r#"
            SELECT id, device_id, parent_id, role_id, manufacturer_id,
                   name, label, part_id, serial, asset_tag, discovered,
                   description, status, component_type_id, component_id,
                   custom_field_data
            "#;

const INVENTORY_ITEM_SELECT_FROM: &str = " FROM dcim_inventoryitem ";

/// Authorize one persisted reference row for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator.
async fn authorize_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &'static str,
    field: &str,
    id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token(token).ok_or_else(|| {
        AppError::Internal(format!("unregistered inventory item reference {token}"))
    })?;
    let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(definition.table)
        .push(" t WHERE t.id = ")
        .push_bind(id)
        .push(" FOR SHARE");
    let row: Option<Value> = query
        .build_query_scalar()
        .fetch_optional(&mut **transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let row = row.ok_or_else(|| AppError::Validation(format!("{field} does not exist")))?;
    authorize
        .authorize(
            transaction.as_mut(),
            Action::Read,
            id,
            closed_reference_projection(token, &row)?,
        )
        .await
}

/// The stored declared type of one attached component: the registry definition
/// named by its `inventory_content_type` row, read inside the transaction. The
/// kind is never guessed from the UUID and never resolved through a privileged
/// lookup.
async fn stored_component_definition(
    transaction: &mut Transaction<'_, Postgres>,
    component_type: Uuid,
) -> Result<&'static content_type::ContentTypeDef, AppError> {
    let declared: Option<(String, String)> =
        sqlx::query_as("SELECT app_label, model FROM inventory_content_type WHERE id = $1")
            .bind(component_type)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(classify_sqlx_error_owned)?;
    let (app_label, model) = declared
        .ok_or_else(|| AppError::Validation("component_type_id does not exist".to_string()))?;
    content_type::by_app_model(&app_label, &model).ok_or_else(|| {
        AppError::Internal(format!(
            "unregistered inventory item component {app_label}.{model}"
        ))
    })
}

/// The typed connection-target identity of a component's host parent. Only the
/// two host kinds the read projection exposes carry the
/// `Read × CONNECTION_TARGET` ceiling; any other parent needs no second decision.
fn host_parent_endpoint(parent_table: &str) -> Option<(&'static str, EndpointType)> {
    match parent_table {
        "dcim_device" => Some((INVENTORY_ITEM_DEVICE_CONTENT_TYPE, EndpointType::Device)),
        "virtualization_virtualmachine" => Some((
            "virtualization.virtualmachine",
            EndpointType::VirtualMachine,
        )),
        _ => None,
    }
}

/// Authorize one attached polymorphic component. The stored declared type is
/// read from `inventory_content_type` inside the transaction, so the target
/// table and its token come from the row's own kind — never guessed from the
/// UUID and never resolved through a privileged lookup.
async fn authorize_component_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    component_type: Uuid,
    component: Uuid,
) -> Result<(), AppError> {
    let definition = stored_component_definition(transaction, component_type).await?;
    let token = definition.token();
    let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(definition.table)
        .push(" t WHERE t.id = ")
        .push_bind(component)
        .push(" FOR SHARE");
    let row: Option<Value> = query
        .build_query_scalar()
        .fetch_optional(&mut **transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let row = row.ok_or_else(|| AppError::Validation("component_id does not exist".to_string()))?;
    authorize
        .authorize(
            transaction.as_mut(),
            Action::Read,
            component,
            closed_reference_projection(&token, &row)?,
        )
        .await
}

/// The stored component reference of one mutation echo, materialized on the
/// writer's own connection after the final replay.
///
/// The rule is the canonical resolver's: the target's CURRENT `Read` decides
/// whether it is labelled at all, and a readable host parent qualifies that label
/// as `"<name> @ <parent name>"`. A masked target keeps its structural
/// `object_type`/`object_id` with a null label; a hidden host only withholds the
/// qualifier and never hides the readable target. Only `Forbidden` or an absent
/// row masks, and every other failure propagates.
async fn stored_component_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    component_type: Option<Uuid>,
    component_id: Option<Uuid>,
) -> Result<Option<ObjectRef>, AppError> {
    let (Some(component_type), Some(component_id)) = (component_type, component_id) else {
        return Ok(None);
    };
    let definition = stored_component_definition(transaction, component_type).await?;
    let token = definition.token();
    let reference = |label: Option<String>| ObjectRef {
        object_type: token.clone(),
        object_id: component_id,
        label,
    };
    let Some(row) =
        current_reference_read(transaction.as_mut(), authorize, &token, component_id).await?
    else {
        return Ok(Some(reference(None)));
    };
    // The registry's label column is the canonical base label of this row; a
    // stored null stays an absent label rather than an invented one.
    let Some(base) = row.get(definition.label_column()).and_then(Value::as_str) else {
        return Ok(Some(reference(None)));
    };
    let label = match host_parent_qualifier(transaction, authorize, definition, &row).await? {
        Some(parent_name) => format!("{base} @ {parent_name}"),
        None => base.to_string(),
    };
    Ok(Some(reference(Some(label))))
}

/// The host qualifier of one readable component: the parent row the resolver's
/// `LEFT JOIN` would render, decided on the writer's connection. A parent this
/// caller may not read — neither its Inventory row nor its connection-target
/// ceiling — or one that is gone yields no qualifier, so the readable target keeps
/// its base label.
async fn host_parent_qualifier(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    definition: &content_type::ContentTypeDef,
    row: &Value,
) -> Result<Option<String>, AppError> {
    let Some(parent) = definition.parent else {
        return Ok(None);
    };
    let Some((parent_token, endpoint_type)) = host_parent_endpoint(parent.table) else {
        return Ok(None);
    };
    let Some(parent_id) = row
        .get(parent.fk)
        .and_then(Value::as_str)
        .and_then(|value| Uuid::parse_str(value).ok())
    else {
        return Ok(None);
    };
    let Some(parent_row) =
        current_reference_read(transaction.as_mut(), authorize, parent_token, parent_id).await?
    else {
        return Ok(None);
    };
    match authorize
        .authorize_connection_target(
            transaction.as_mut(),
            Action::Read,
            DataflowEndpoint {
                object_type: endpoint_type,
                object_id: parent_id,
            },
        )
        .await
    {
        Ok(()) => {}
        Err(AppError::Forbidden(_)) => return Ok(None),
        Err(error) => return Err(error),
    }
    Ok(parent_row
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

/// Authorize every newly attached reference of one candidate. The Device is a
/// structural owner of the row, not a rendered label: the response exposes only
/// `device_id`, so its closed Inventory `Read` is the whole reference decision
/// and no `Read × CONNECTION_TARGET` ceiling is claimed here.
async fn authorize_references(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    references: &[InventoryItemReference],
) -> Result<(), AppError> {
    for reference in references {
        match reference {
            InventoryItemReference::Device(device_id) => {
                authorize_reference(
                    transaction,
                    authorize,
                    INVENTORY_ITEM_DEVICE_CONTENT_TYPE,
                    "device_id",
                    *device_id,
                )
                .await?;
            }
            InventoryItemReference::Parent(id) => {
                authorize_reference(
                    transaction,
                    authorize,
                    INVENTORY_ITEM_PARENT_CONTENT_TYPE,
                    "parent_id",
                    *id,
                )
                .await?;
            }
            InventoryItemReference::Role(id) => {
                authorize_reference(
                    transaction,
                    authorize,
                    INVENTORY_ITEM_ROLE_CONTENT_TYPE,
                    "role_id",
                    *id,
                )
                .await?;
            }
            InventoryItemReference::Manufacturer(id) => {
                authorize_reference(
                    transaction,
                    authorize,
                    INVENTORY_ITEM_MANUFACTURER_CONTENT_TYPE,
                    "manufacturer_id",
                    *id,
                )
                .await?;
            }
            InventoryItemReference::Component {
                type_id,
                component_id,
            } => {
                authorize_component_reference(transaction, authorize, *type_id, *component_id)
                    .await?;
            }
        }
    }
    Ok(())
}

/// Every reference of a create: a create has no preimage, so all stated
/// references are newly attached.
fn created_references(new_item: &NewInventoryItem) -> Vec<InventoryItemReference> {
    let mut references = vec![InventoryItemReference::Device(new_item.device_id)];
    if let Some(id) = new_item.parent_id {
        references.push(InventoryItemReference::Parent(id));
    }
    if let Some(id) = new_item.role_id {
        references.push(InventoryItemReference::Role(id));
    }
    if let Some(id) = new_item.manufacturer_id {
        references.push(InventoryItemReference::Manufacturer(id));
    }
    if let (Some(type_id), Some(component_id)) = (new_item.component_type_id, new_item.component_id)
    {
        references.push(InventoryItemReference::Component {
            type_id,
            component_id,
        });
    }
    references
}

/// The references an update actually attaches: an unchanged value keeps its row
/// and needs no new read right, and `device_id` is not authorable, so the owning
/// Device can never move here.
fn changed_references(
    existing: &InventoryItemRecord,
    parent_id: Option<Uuid>,
    role_id: Option<Uuid>,
    manufacturer_id: Option<Uuid>,
    component_type_id: Option<Uuid>,
    component_id: Option<Uuid>,
) -> Vec<InventoryItemReference> {
    let mut references = Vec::new();
    if parent_id != existing.parent_id
        && let Some(id) = parent_id
    {
        references.push(InventoryItemReference::Parent(id));
    }
    if role_id != existing.role_id
        && let Some(id) = role_id
    {
        references.push(InventoryItemReference::Role(id));
    }
    if manufacturer_id != existing.manufacturer_id
        && let Some(id) = manufacturer_id
    {
        references.push(InventoryItemReference::Manufacturer(id));
    }
    if (component_type_id, component_id) != (existing.component_type_id, existing.component_id)
        && let (Some(type_id), Some(component_id)) = (component_type_id, component_id)
    {
        references.push(InventoryItemReference::Component {
            type_id,
            component_id,
        });
    }
    references
}

#[derive(Clone)]
pub struct SqlxInventoryItemRepository {
    pool: PgPool,
}

impl SqlxInventoryItemRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. Inventory items store but never
    /// write `tags` or `custom_field_data`, so they take no field-catalog lock.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    fn push_projection(builder: &mut QueryBuilder<Postgres>, with_total: bool) {
        builder.push(INVENTORY_ITEM_SELECT_HEAD);
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count\n            ");
        }
        builder.push(INVENTORY_ITEM_SELECT_FROM);
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<InventoryItemRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &INVENTORY_ITEM_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load inventory_item: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored values an omission keeps and for which
    /// references the request actually changes.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<InventoryItemRecord>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT id, device_id, parent_id, role_id, manufacturer_id,
                   name, label, part_id, serial, asset_tag, discovered,
                   description, status, component_type_id, component_id,
                   custom_field_data
            FROM dcim_inventoryitem
            WHERE id = $1
            FOR UPDATE
            "#,
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock inventory_item: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction. No preflight
    /// scope is restated and no row predicate is claimed — the mutation decision
    /// is the writer's authority. The one rendered reference is materialized here,
    /// on the same connection, after the final replay: a route-level label lookup
    /// after this transaction committed would answer from stale authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        id: Uuid,
    ) -> Result<Option<InventoryItemRecord>, AppError> {
        let Some(mut record) = Self::load(transaction.as_mut(), id, None).await? else {
            return Ok(None);
        };
        record.component = stored_component_reference(
            transaction,
            authorize,
            record.component_type_id,
            record.component_id,
        )
        .await?;
        Ok(Some(record))
    }

    /// The one insert owner shared by the single and bulk writers.
    async fn insert_row(
        connection: &mut PgConnection,
        new_item: &NewInventoryItem,
    ) -> Result<(), AppError> {
        let label = new_item.label.clone().unwrap_or_default();
        let part_id = new_item.part_id.clone().unwrap_or_default();
        let serial = new_item.serial.clone().unwrap_or_default();
        let discovered = new_item.discovered.unwrap_or(false);
        let description = new_item.description.clone().unwrap_or_default();
        let status = new_item
            .status
            .clone()
            .unwrap_or_else(|| "active".to_string());

        sqlx::query(
            r#"
            INSERT INTO dcim_inventoryitem (
                id, custom_field_data, device_id, parent_id, role_id, manufacturer_id,
                name, label, part_id, serial, asset_tag, discovered, description,
                status, component_type_id, component_id,
                lft, rght, tree_id, level
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                    0, 0, 0, 0)
            "#,
        )
        .bind(new_item.id)
        .bind(new_item.device_id)
        .bind(new_item.parent_id)
        .bind(new_item.role_id)
        .bind(new_item.manufacturer_id)
        .bind(&new_item.name)
        .bind(&label)
        .bind(&part_id)
        .bind(&serial)
        .bind(&new_item.asset_tag)
        .bind(discovered)
        .bind(&description)
        .bind(&status)
        .bind(new_item.component_type_id)
        .bind(new_item.component_id)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create inventory_item: {}", e)))?;
        Ok(())
    }

    /// The candidate decision of one create: the object identity and every newly
    /// attached reference. The single writer and each bulk savepoint call it
    /// before the insert, and the bulk batch replays it for every inserted
    /// candidate immediately before the owning commit.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        new_item: &NewInventoryItem,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the references, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_item.id,
                inventory_item_policy_attributes(),
            )
            .await?;
        authorize_references(transaction, authorize, &created_references(new_item)).await
    }

    /// One create unit: candidate decision, the business component check, the
    /// insert, the replay and the stored echo. The single writer wraps it in its
    /// own transaction; the bulk writer wraps each item in a savepoint of the
    /// batch transaction.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        new_item: &NewInventoryItem,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<InventoryItemRecord, AppError> {
        Self::authorize_create_candidate(transaction, new_item, authorize).await?;

        validate_native_interface_component(
            transaction.as_mut(),
            new_item.device_id,
            new_item.component_type_id,
            new_item.component_id,
        )
        .await?;

        Self::insert_row(transaction.as_mut(), new_item).await?;

        // The insert and its FK waits can outlive the first decisions; replay the
        // stored identity and every attached reference before the savepoint is
        // released.
        Self::authorize_create_candidate(transaction, new_item, authorize).await?;

        Self::stored_row(transaction, authorize, new_item.id)
            .await?
            .ok_or_else(|| AppError::Database("Created inventory item disappeared".to_string()))
    }

    fn parse_row(row: &PgRow) -> Result<InventoryItemRecord, AppError> {
        Ok(InventoryItemRecord {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read inventory_item id: {}", e))
            })?,
            device_id: row.try_get("device_id").map_err(|e| {
                AppError::Database(format!("Failed to read inventory_item device_id: {}", e))
            })?,
            parent_id: row.try_get::<Option<Uuid>, _>("parent_id").ok().flatten(),
            role_id: row.try_get::<Option<Uuid>, _>("role_id").ok().flatten(),
            manufacturer_id: row
                .try_get::<Option<Uuid>, _>("manufacturer_id")
                .ok()
                .flatten(),
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read inventory_item name: {}", e))
            })?,
            label: row.try_get("label").map_err(|e| {
                AppError::Database(format!("Failed to read inventory_item label: {}", e))
            })?,
            part_id: row.try_get("part_id").map_err(|e| {
                AppError::Database(format!("Failed to read inventory_item part_id: {}", e))
            })?,
            serial: row.try_get("serial").map_err(|e| {
                AppError::Database(format!("Failed to read inventory_item serial: {}", e))
            })?,
            asset_tag: row.try_get::<Option<String>, _>("asset_tag").ok().flatten(),
            discovered: row.try_get("discovered").map_err(|e| {
                AppError::Database(format!("Failed to read inventory_item discovered: {}", e))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!("Failed to read inventory_item description: {}", e))
            })?,
            status: row.try_get("status").map_err(|e| {
                AppError::Database(format!("Failed to read inventory_item status: {}", e))
            })?,
            component_type_id: row
                .try_get::<Option<Uuid>, _>("component_type_id")
                .ok()
                .flatten(),
            component_id: row
                .try_get::<Option<Uuid>, _>("component_id")
                .ok()
                .flatten(),
            // A page or detail row leaves the rendered reference to the route;
            // only the mutation echo materializes it on the transaction.
            component: None,
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
        })
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        filter: &InventoryItemFilter,
    ) -> Result<(), AppError> {
        if !filter.has_row_filter() {
            return Ok(());
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &INVENTORY_ITEM_VISIBILITY_COLUMNS);
        }
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(INVENTORY_ITEM_COLUMNS, "inventory item", "device_id")?.sql,
            &filter.device_id,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(INVENTORY_ITEM_COLUMNS, "inventory item", "parent_id")?.sql,
            &filter.parent_id,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(INVENTORY_ITEM_COLUMNS, "inventory item", "role_id")?.sql,
            &filter.role_id,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(INVENTORY_ITEM_COLUMNS, "inventory item", "manufacturer_id")?.sql,
            &filter.manufacturer_id,
        );
        push_string_in(
            builder,
            &mut where_state,
            filter_column(INVENTORY_ITEM_COLUMNS, "inventory item", "discovered")?.sql,
            &filter.discovered,
        );
        push_string_in(
            builder,
            &mut where_state,
            filter_column(INVENTORY_ITEM_COLUMNS, "inventory item", "status")?.sql,
            &filter.status,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(
                INVENTORY_ITEM_COLUMNS,
                "inventory item",
                "component_type_id",
            )?
            .sql,
            &filter.component_type_id,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(INVENTORY_ITEM_COLUMNS, "inventory item", "component_id")?.sql,
            &filter.component_id,
        );
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "name",
                "label",
                "part_id",
                "serial",
                "asset_tag",
                "discovered",
                "description",
                "status",
            ],
            filter.search.as_deref(),
        );
        Ok(())
    }

    async fn count_filtered(&self, filter: &InventoryItemFilter) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::new("SELECT COUNT(*) FROM dcim_inventoryitem");
        Self::push_list_filters(&mut builder, filter)?;
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count inventory_items: {}", e)))
    }
}

impl InventoryItemRepository for SqlxInventoryItemRepository {
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<InventoryItemRecord>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(
            &mut connection,
            id,
            (!visibility.is_always()).then_some(visibility),
        )
        .await
    }

    async fn list(
        &self,
        filter: InventoryItemFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<InventoryItemRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::new("");
        Self::push_projection(&mut builder, true);
        Self::push_list_filters(&mut builder, &filter)?;
        push_order_by(
            &mut builder,
            INVENTORY_ITEM_COLUMNS,
            filter.sort.as_ref(),
            "name",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows =
            builder.build().fetch_all(&self.pool).await.map_err(|e| {
                AppError::Database(format!("Failed to list inventory_items: {}", e))
            })?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read inventory_item total_count: {}", e))
            })?,
            None => self.count_filtered(&filter).await?,
        };

        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<InventoryItemRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_item: &NewInventoryItem,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<InventoryItemRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record = Self::create_in_transaction(&mut transaction, new_item, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateInventoryItem,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<InventoryItemRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row. Update needs its own
        // action only, so no standalone item read is claimed.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                inventory_item_policy_attributes(),
            )
            .await?;

        let parent_id = if changes.parent_id.is_some() {
            changes.parent_id
        } else {
            existing.parent_id
        };
        let role_id = if changes.role_id.is_some() {
            changes.role_id
        } else {
            existing.role_id
        };
        let manufacturer_id = if changes.manufacturer_id.is_some() {
            changes.manufacturer_id
        } else {
            existing.manufacturer_id
        };
        let component_type_id = if changes.component_type_id.is_some() {
            changes.component_type_id
        } else {
            existing.component_type_id
        };
        let component_id = if changes.component_id.is_some() {
            changes.component_id
        } else {
            existing.component_id
        };

        // Only a reference the payload actually attaches is newly attached; an
        // unchanged reference keeps its row and needs no new read right.
        let references = changed_references(
            &existing,
            parent_id,
            role_id,
            manufacturer_id,
            component_type_id,
            component_id,
        );
        authorize_references(&mut transaction, authorize, &references).await?;

        let name = changes.name.clone().unwrap_or(existing.name);
        let label = changes.label.clone().unwrap_or(existing.label);
        let part_id = changes.part_id.clone().unwrap_or(existing.part_id);
        let serial = changes.serial.clone().unwrap_or(existing.serial);
        let asset_tag = if changes.asset_tag.is_some() {
            changes.asset_tag.clone()
        } else {
            existing.asset_tag
        };
        let discovered = changes.discovered.unwrap_or(existing.discovered);
        let description = changes.description.clone().unwrap_or(existing.description);
        let status = changes.status.clone().unwrap_or(existing.status);

        validate_native_interface_component(
            transaction.as_mut(),
            existing.device_id,
            component_type_id,
            component_id,
        )
        .await?;

        sqlx::query(
            r#"
            UPDATE dcim_inventoryitem
            SET name = $2, label = $3, part_id = $4, serial = $5, asset_tag = $6,
                discovered = $7, description = $8, status = $9,
                parent_id = $10, role_id = $11, manufacturer_id = $12,
                component_type_id = $13, component_id = $14
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(&label)
        .bind(&part_id)
        .bind(&serial)
        .bind(&asset_tag)
        .bind(discovered)
        .bind(&description)
        .bind(&status)
        .bind(parent_id)
        .bind(role_id)
        .bind(manufacturer_id)
        .bind(component_type_id)
        .bind(component_id)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update inventory_item: {}", e)))?;

        // Replay immediately before commit; the write may have waited on a row
        // lock, a trigger or the FK check.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                inventory_item_policy_attributes(),
            )
            .await?;
        authorize_references(&mut transaction, authorize, &references).await?;

        let record = Self::stored_row(&mut transaction, authorize, id).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn bulk_create(
        &self,
        items: &[NewInventoryItem],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkInventoryItemResult, AppError> {
        let mut inserted = Vec::new();
        let mut errors = Vec::new();

        // One batch transaction and one graph lock, with one savepoint per item: a
        // refused or failed item rolls back alone while the others still commit.
        // Constraints are made immediate so a bad reference surfaces inside its
        // own savepoint.
        let mut transaction = self.begin_mutation().await?;
        super::super::bulk_insert::prepare(&mut transaction).await?;

        for item in items {
            let mut savepoint = transaction.begin().await.map_err(|error| {
                AppError::Database(format!("Failed to open savepoint: {error}"))
            })?;
            match Self::create_in_transaction(&mut savepoint, item, authorize).await {
                Ok(record) => {
                    savepoint.commit().await.map_err(|error| {
                        AppError::Database(format!("Failed to release savepoint: {error}"))
                    })?;
                    // The echo is rebuilt after the final replay below, so no
                    // state rendered before a later wait is returned as current.
                    inserted.push(record.id);
                }
                Err(AppError::Validation(reason)) => {
                    savepoint.rollback().await.map_err(|rollback_error| {
                        AppError::Database(format!(
                            "Failed to roll back savepoint: {rollback_error}"
                        ))
                    })?;
                    errors.push(format!("inventory_item {}: {}", item.id, reason));
                }
                Err(error) => {
                    savepoint.rollback().await.map_err(|rollback_error| {
                        AppError::Database(format!(
                            "Failed to roll back savepoint: {rollback_error}"
                        ))
                    })?;
                    errors.push(format!(
                        "Failed to insert inventory_item '{}': {}",
                        item.name, error
                    ));
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's reference lock, so the current authority of the
        // whole batch must be re-decided after that wait. A failure here rolls back
        // the owning transaction instead of persisting a stale decision.
        let persisted: Vec<&NewInventoryItem> = items
            .iter()
            .filter(|item| inserted.contains(&item.id))
            .collect();
        for item in &persisted {
            Self::authorize_create_candidate(&mut transaction, item, authorize).await?;
        }
        let mut created = Vec::with_capacity(persisted.len());
        for item in &persisted {
            created.push(
                Self::stored_row(&mut transaction, authorize, item.id)
                    .await?
                    .ok_or_else(|| {
                        AppError::Database("Bulk-created inventory item disappeared".to_string())
                    })?,
            );
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!(
                "Failed to commit bulk inventory_item insert: {}",
                e
            ))
        })?;

        Ok(BulkInventoryItemResult { created, errors })
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        // Delete authority is decided on the requested identity inside the write
        // transaction, before the shared guard scans the graph.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                inventory_item_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove; a missing row keeps
        // the established idempotent 204 contract.
        if Self::lock_preimage(&mut transaction, id).await?.is_some() {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                "dcim_inventoryitem",
                id,
            )
            .await?;
        }
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                inventory_item_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
