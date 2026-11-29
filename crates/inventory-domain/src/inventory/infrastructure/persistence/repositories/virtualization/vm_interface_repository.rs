//! VMInterface repository — typed read scope and transaction-bound writers.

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
use crate::inventory::domain::content_type;
use crate::inventory::domain::native::dataflow::{DataflowEndpoint, EndpointType};
use crate::shared::list_query::{
    FilterKind, ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_string_in,
    push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a VM-interface row.
const VM_INTERFACE_CONTENT_TYPE: &str = "virtualization.vminterface";

/// The VM whose `name` the row label hydrates. A VM is also a connection target,
/// so its label decision is the typed Inventory predicate ANDed with the
/// `Read × CONNECTION_TARGET` ceiling the host lists compile.
const VM_INTERFACE_VM_CONTENT_TYPE: &str = "virtualization.virtualmachine";

const VM_INTERFACE_VLAN_TRANSLATION_POLICY_CONTENT_TYPE: &str = "ipam.vlantranslationpolicy";

/// The row predicate of `virtualization.vminterface`. The class is a registered
/// coarse public type with no declared attribute keys, so only the identity and
/// the discriminator are representable; a stored constraint naming another facet
/// is unrepresentable here and compiles to "no row", never to an invented column.
const VM_INTERFACE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "iface.id",
    object_type: "'virtualization.vminterface'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

/// The VM label projection: the persisted VM `Read × Inventory` predicate ANDed
/// with `Read × CONNECTION_TARGET`, evaluated against the real columns.
const VM_INTERFACE_VM_LABEL_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "vm.id",
    object_type: "'virtualization.virtualmachine'",
    role_id: "vm.role_id",
    site_id: "vm.site_id",
    region_id: "(SELECT region_site.region_id FROM dcim_site region_site WHERE region_site.id = vm.site_id)",
    tenant_id: "vm.tenant_id",
    platform_id: "vm.platform_id",
    cluster_id: "vm.cluster_id",
    status: "vm.status",
    inventory_attributes: None,
};

fn vm_interface_policy_attributes() -> Value {
    json!({"object_type": VM_INTERFACE_CONTENT_TYPE})
}

pub const VM_INTERFACE_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "virtual_machine_id",
        "iface.virtual_machine_id",
        "virtual_machine_id",
        "iface.virtual_machine_id",
        "virtualMachines",
        "inventory.vmInterfaces.columns.virtualMachine",
    ),
    ListColumn::sortable("name", "iface.name", "inventory.vmInterfaces.columns.name"),
    ListColumn::enum_filter(
        "enabled",
        "iface.enabled",
        "iface.enabled::text",
        "inventory.vmInterfaces.columns.enabled",
    ),
    ListColumn::sortable("mtu", "iface.mtu", "inventory.vmInterfaces.columns.mtu"),
    ListColumn::enum_filter(
        "mode",
        "iface.mode",
        "iface.mode",
        "inventory.vmInterfaces.columns.mode",
    ),
    ListColumn::sortable(
        "description",
        "iface.description",
        "inventory.vmInterfaces.columns.description",
    ),
];

/// Minimal representation of a `virtualization_vminterface` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct VmInterfaceRecord {
    pub collected_presence: Option<crate::inventory::domain::collected_presence::CollectedPresence>,
    pub vlan_translation_policy_id: Option<Uuid>,
    pub id: Uuid,
    pub virtual_machine_id: Uuid,
    pub virtual_machine_name: Option<String>,
    pub name: String,
    pub enabled: bool,
    pub mtu: Option<i32>,
    pub mode: Option<String>,
    pub description: Option<String>,
}

/// Input for creating a new `virtualization_vminterface` row.
#[derive(Debug, Clone)]
pub struct NewVmInterface {
    pub vlan_translation_policy_id: Option<Uuid>,
    pub id: Uuid,
    pub virtual_machine_id: Uuid,
    pub name: String,
    pub enabled: Option<bool>,
    pub mtu: Option<i32>,
    pub mode: Option<String>,
    pub description: Option<String>,
}

/// Fields that may be updated on an existing `virtualization_vminterface` row.
#[derive(Debug, Clone)]
pub struct UpdateVmInterface {
    pub vlan_translation_policy_id: Option<Option<Uuid>>,
    pub name: Option<String>,
    pub enabled: Option<bool>,
    pub mtu: Option<i32>,
    pub mode: Option<String>,
    pub description: Option<String>,
}

/// Multi-value filters for listing `virtualization_vminterface` rows.
#[derive(Debug, Clone, Default)]
pub struct VmInterfaceListFilter {
    pub search: Option<String>,
    pub virtual_machine_id: Vec<Uuid>,
    pub enabled: Vec<String>,
    pub mode: Vec<String>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row.
    pub visibility: Option<VisibilityPredicate>,
    /// The VM label scope of this page: VM `Read × Inventory` ANDed with the
    /// `Read × CONNECTION_TARGET` ceiling. `None` admits every label; a `Never`
    /// withholds every label while leaving the row and `virtual_machine_id`.
    pub vm_label: Option<VisibilityPredicate>,
}

impl VmInterfaceListFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some()
            || self.search.is_some()
            || !self.virtual_machine_id.is_empty()
            || !self.enabled.is_empty()
            || !self.mode.is_empty()
    }
}

/// Result of a bulk-create operation.
#[derive(Debug, Clone)]
pub struct BulkVmInterfaceResult {
    pub created: Vec<VmInterfaceRecord>,
    pub errors: Vec<String>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait VmInterfaceRepository: Send + Sync {
    /// The raw persisted row, without a policy decision. This is internal
    /// persistence for association resolution (an association target is decided
    /// by its own enforcement site); it is not a public read path. The public
    /// detail read is [`Self::get_visible_by_id`].
    async fn get_by_id(&self, id: Uuid) -> Result<Option<VmInterfaceRecord>, AppError>;
    /// The one public detail read: the caller's typed Inventory row predicate
    /// decides the row and the VM label is decided under its own scope.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
        vm_label: Option<&VisibilityPredicate>,
    ) -> Result<Option<VmInterfaceRecord>, AppError>;
    async fn list(
        &self,
        filter: VmInterfaceListFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<VmInterfaceRecord>, i64), AppError>;
    async fn create(
        &self,
        new_iface: &NewVmInterface,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VmInterfaceRecord, AppError>;
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateVmInterface,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VmInterfaceRecord>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewVmInterface],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkVmInterfaceResult, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// Columns of one VM-interface row. The VM label is projected by its own
/// predicate so a VM the caller may not read contributes `NULL` while the
/// structural `virtual_machine_id` and the interface row itself stay visible.
const VM_INTERFACE_SELECT_HEAD: &str = r#"
            SELECT CASE WHEN presence.field_key IS NULL THEN NULL ELSE jsonb_build_object('state', CASE WHEN presence.absent THEN 'absent' ELSE 'present' END, 'source_kind', presence.source_kind, 'source_id', presence.source_id, 'observed_at', presence.observed_at) END AS collected_presence, iface.vlan_translation_policy_id, iface.id,
                   iface.virtual_machine_id,
                   CASE WHEN "#;

const VM_INTERFACE_SELECT_MIDDLE: &str = r#"
                   THEN vm.name END AS virtual_machine_name,
                   iface.name,
                   iface.enabled,
                   iface.mtu,
                   iface.mode,
                   iface.description
            "#;

const VM_INTERFACE_SELECT_FROM: &str = r#"
            FROM virtualization_vminterface iface
            LEFT JOIN virtualization_virtualmachine vm ON vm.id = iface.virtual_machine_id
            LEFT JOIN inventory_collected_field presence ON presence.inventory_kind = 'virtual_machine' AND presence.inventory_id = iface.virtual_machine_id AND presence.field_key = 'interface.' || iface.id::text || '.presence'
            "#;

/// Authorize one persisted reference row for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator.
async fn authorize_vm_interface_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &'static str,
    field: &str,
    id: Uuid,
) -> Result<Value, AppError> {
    let definition = content_type::by_token(token).ok_or_else(|| {
        AppError::Internal(format!("unregistered vm-interface reference {token}"))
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
        .await?;
    Ok(row)
}

/// Authorize a newly attached VM: its persisted Inventory row and, because a VM
/// is a connection target, the canonical typed host ceiling.
async fn authorize_vm_interface_vm(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    virtual_machine_id: Uuid,
) -> Result<(), AppError> {
    authorize_vm_interface_reference(
        transaction,
        authorize,
        VM_INTERFACE_VM_CONTENT_TYPE,
        "virtual_machine_id",
        virtual_machine_id,
    )
    .await?;
    authorize
        .authorize_connection_target(
            transaction.as_mut(),
            Action::Read,
            DataflowEndpoint {
                object_type: EndpointType::VirtualMachine,
                object_id: virtual_machine_id,
            },
        )
        .await
}

/// The CURRENT VM label of one stored interface on the writer's own connection,
/// after the final replay. Only a refusal or an absent row withholds the label;
/// every other failure propagates. The structural `virtual_machine_id` and an
/// otherwise allowed mutation survive.
async fn stored_vm_interface_label(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    virtual_machine_id: Uuid,
) -> Result<Option<String>, AppError> {
    let Some(row) = current_reference_read(
        transaction.as_mut(),
        authorize,
        VM_INTERFACE_VM_CONTENT_TYPE,
        virtual_machine_id,
    )
    .await?
    else {
        return Ok(None);
    };
    match authorize
        .authorize_connection_target(
            transaction.as_mut(),
            Action::Read,
            DataflowEndpoint {
                object_type: EndpointType::VirtualMachine,
                object_id: virtual_machine_id,
            },
        )
        .await
    {
        Ok(()) => {}
        Err(AppError::Forbidden(_)) => return Ok(None),
        Err(error) => return Err(error),
    }
    Ok(row["name"].as_str().map(str::to_owned))
}

#[derive(Clone)]
pub struct SqlxVmInterfaceRepository {
    pool: PgPool,
}

impl SqlxVmInterfaceRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED and the shared
    /// membership → hardware-graph → field-catalog lock order every native
    /// Inventory writer takes.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// The one row projection. The VM label is the only value a second scope
    /// decides: a hidden VM yields `NULL` while `virtual_machine_id` and the row
    /// stay.
    fn push_projection(
        builder: &mut QueryBuilder<Postgres>,
        vm_label: Option<&VisibilityPredicate>,
        with_total: bool,
    ) {
        builder.push(VM_INTERFACE_SELECT_HEAD);
        match vm_label {
            Some(predicate) => push_visibility_expr(
                builder,
                predicate,
                &VM_INTERFACE_VM_LABEL_VISIBILITY_COLUMNS,
            ),
            None => {
                builder.push("TRUE");
            }
        }
        builder.push(VM_INTERFACE_SELECT_MIDDLE);
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count\n            ");
        }
        builder.push(VM_INTERFACE_SELECT_FROM);
    }

    /// Load one row under the caller's scopes. `visibility` is the typed Inventory
    /// row predicate; `vm_label` is the VM label scope.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
        vm_label: Option<&VisibilityPredicate>,
    ) -> Result<Option<VmInterfaceRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, vm_label, false);
        builder.push(" WHERE iface.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &VM_INTERFACE_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load vm_interface: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for which references the request actually changes.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<VmInterfaceRecord>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT CASE WHEN presence.field_key IS NULL THEN NULL ELSE jsonb_build_object('state', CASE WHEN presence.absent THEN 'absent' ELSE 'present' END, 'source_kind', presence.source_kind, 'source_id', presence.source_id, 'observed_at', presence.observed_at) END AS collected_presence,
                   iface.vlan_translation_policy_id,
                   iface.id,
                   iface.virtual_machine_id,
                   NULL::text AS virtual_machine_name,
                   iface.name,
                   iface.enabled,
                   iface.mtu,
                   iface.mode,
                   iface.description
            FROM virtualization_vminterface iface
            LEFT JOIN inventory_collected_field presence ON presence.inventory_kind = 'virtual_machine' AND presence.inventory_id = iface.virtual_machine_id AND presence.field_key = 'interface.' || iface.id::text || '.presence'
            WHERE iface.id = $1
            FOR UPDATE OF iface
            "#,
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock vm_interface: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction: the stored row
    /// plus the CURRENT VM label decision. No preflight scope is restated and no
    /// row predicate is claimed — the mutation decision is the writer's authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VmInterfaceRecord>, AppError> {
        let Some(mut record) = Self::load(transaction.as_mut(), id, None, None).await? else {
            return Ok(None);
        };
        record.virtual_machine_name =
            stored_vm_interface_label(transaction, authorize, record.virtual_machine_id).await?;
        Ok(Some(record))
    }

    /// The one insert owner shared by the single and bulk writers.
    async fn insert_row(
        connection: &mut PgConnection,
        new_iface: &NewVmInterface,
    ) -> Result<(), AppError> {
        let enabled = new_iface.enabled.unwrap_or(true);
        let description = new_iface.description.clone().unwrap_or_default();
        sqlx::query(
            r#"
            INSERT INTO virtualization_vminterface (
                id,
                custom_field_data,
                virtual_machine_id,
                name,
                _name,
                enabled,
                mtu,
                mode,
                description,
                tags, vlan_translation_policy_id
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $3, $4, $5, $6, $7, '{}', $8)
            "#,
        )
        .bind(new_iface.id)
        .bind(new_iface.virtual_machine_id)
        .bind(&new_iface.name)
        .bind(enabled)
        .bind(new_iface.mtu)
        .bind(new_iface.mode.as_deref())
        .bind(&description)
        .bind(new_iface.vlan_translation_policy_id)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create vm_interface: {}", e)))?;
        Ok(())
    }

    /// The candidate decision of one create: the object identity, every newly
    /// attached reference and the typed host ceiling. The single writer and each
    /// bulk savepoint call it before the insert, and the bulk batch replays it for
    /// every inserted candidate immediately before the owning commit.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        new_iface: &NewVmInterface,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes every reference, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_iface.id,
                vm_interface_policy_attributes(),
            )
            .await?;
        // A create has no preimage: every reference is newly attached.
        authorize_vm_interface_vm(transaction, authorize, new_iface.virtual_machine_id).await?;
        if let Some(policy_id) = new_iface.vlan_translation_policy_id {
            authorize_vm_interface_reference(
                transaction,
                authorize,
                VM_INTERFACE_VLAN_TRANSLATION_POLICY_CONTENT_TYPE,
                "vlan_translation_policy_id",
                policy_id,
            )
            .await?;
        }
        Ok(())
    }

    /// One create unit: candidate decision, the insert, the replay and the stored
    /// echo. The single writer wraps it in its own transaction; the bulk writer
    /// wraps each item in a savepoint of the batch transaction.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        new_iface: &NewVmInterface,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VmInterfaceRecord, AppError> {
        Self::authorize_create_candidate(transaction, new_iface, authorize).await?;

        Self::insert_row(transaction.as_mut(), new_iface).await?;

        // The insert and its FK waits can outlive the first decisions; replay the
        // stored identity and every attached reference before the savepoint is
        // released.
        Self::authorize_create_candidate(transaction, new_iface, authorize).await?;

        Self::stored_row(transaction, new_iface.id, authorize)
            .await?
            .ok_or_else(|| AppError::Database("Created vm interface disappeared".to_string()))
    }

    fn parse_row(row: &PgRow) -> Result<VmInterfaceRecord, AppError> {
        Ok(VmInterfaceRecord {
            collected_presence: crate::shared::row::col::<
                Option<
                    sqlx::types::Json<
                        crate::inventory::domain::collected_presence::CollectedPresence,
                    >,
                >,
            >(row, "collected_presence")?
            .map(|value| value.0),
            vlan_translation_policy_id: crate::shared::row::col(row, "vlan_translation_policy_id")?,
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read vm_interface id: {}", e))
            })?,
            virtual_machine_id: row.try_get("virtual_machine_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read vm_interface virtual_machine_id: {}",
                    e
                ))
            })?,
            virtual_machine_name: row
                .try_get::<Option<String>, _>("virtual_machine_name")
                .ok()
                .flatten(),
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read vm_interface name: {}", e))
            })?,
            enabled: row.try_get("enabled").map_err(|e| {
                AppError::Database(format!("Failed to read vm_interface enabled: {}", e))
            })?,
            mtu: row.try_get::<Option<i32>, _>("mtu").map_err(|e| {
                AppError::Database(format!("Failed to read vminterface mtu: {}", e))
            })?,
            mode: row.try_get::<Option<String>, _>("mode").map_err(|e| {
                AppError::Database(format!("Failed to read vminterface mode: {}", e))
            })?,
            description: row
                .try_get::<Option<String>, _>("description")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read vminterface description: {}", e))
                })?,
        })
    }

    fn filter_sql(param: &str, kind: FilterKind) -> Option<&'static str> {
        VM_INTERFACE_COLUMNS.iter().find_map(|column| {
            let filter = column.filter?;
            (filter.param == param && filter.kind == kind).then_some(filter.sql)
        })
    }

    fn push_list_filters(builder: &mut QueryBuilder<Postgres>, filter: &VmInterfaceListFilter) {
        if !filter.has_row_filter() {
            return;
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &VM_INTERFACE_VISIBILITY_COLUMNS);
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &["iface.name", "iface.mode", "iface.description"],
            filter.search.as_deref(),
        );

        if let Some(sql) = Self::filter_sql("virtual_machine_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.virtual_machine_id);
        }
        if let Some(sql) = Self::filter_sql("enabled", FilterKind::String) {
            push_string_in(builder, &mut where_state, sql, &filter.enabled);
        }
        if let Some(sql) = Self::filter_sql("mode", FilterKind::String) {
            push_string_in(builder, &mut where_state, sql, &filter.mode);
        }
    }

    async fn count_filtered(&self, filter: &VmInterfaceListFilter) -> Result<i64, AppError> {
        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM virtualization_vminterface iface");
        Self::push_list_filters(&mut builder, filter);
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count vm_interfaces: {}", e)))
    }
}

impl VmInterfaceRepository for SqlxVmInterfaceRepository {
    async fn get_by_id(&self, id: Uuid) -> Result<Option<VmInterfaceRecord>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(&mut connection, id, None, None).await
    }

    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
        vm_label: Option<&VisibilityPredicate>,
    ) -> Result<Option<VmInterfaceRecord>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(
            &mut connection,
            id,
            (!visibility.is_always()).then_some(visibility),
            vm_label,
        )
        .await
    }

    async fn list(
        &self,
        filter: VmInterfaceListFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<VmInterfaceRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, filter.vm_label.as_ref(), true);
        Self::push_list_filters(&mut builder, &filter);
        push_order_by(
            &mut builder,
            VM_INTERFACE_COLUMNS,
            sort.as_ref(),
            "iface.name",
        );
        builder.push(", iface.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list vm_interfaces: {}", e)))?;

        let total = rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| {
                AppError::Database(format!("Failed to read vm_interface total_count: {}", e))
            })?;
        let total = match total {
            Some(total) => total,
            None => self.count_filtered(&filter).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_iface: &NewVmInterface,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VmInterfaceRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record = Self::create_in_transaction(&mut transaction, new_iface, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateVmInterface,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VmInterfaceRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row before any
        // stored-state-dependent guard. Update needs its own action only.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                vm_interface_policy_attributes(),
            )
            .await?;

        let stored_policy = existing.vlan_translation_policy_id;
        let effective_policy = changes.vlan_translation_policy_id.unwrap_or(stored_policy);
        // Only a reference the payload actually attaches is newly attached; an
        // unchanged reference keeps its row and needs no new read right, and an
        // explicit clear needs none either. The update payload has no host field.
        if effective_policy != stored_policy
            && let Some(policy_id) = effective_policy
        {
            authorize_vm_interface_reference(
                &mut transaction,
                authorize,
                VM_INTERFACE_VLAN_TRANSLATION_POLICY_CONTENT_TYPE,
                "vlan_translation_policy_id",
                policy_id,
            )
            .await?;
        }

        let name = changes.name.clone().unwrap_or(existing.name);
        let enabled = changes.enabled.unwrap_or(existing.enabled);
        let mtu = if changes.mtu.is_some() {
            changes.mtu
        } else {
            existing.mtu
        };
        let mode = if changes.mode.is_some() {
            changes.mode.clone()
        } else {
            existing.mode
        };
        let description = if changes.description.is_some() {
            changes.description.clone()
        } else {
            existing.description
        };

        sqlx::query(
            r#"
            UPDATE virtualization_vminterface
            SET name = $2, _name = $2, enabled = $3, mtu = $4, mode = $5, description = $6,
                vlan_translation_policy_id = $7
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(enabled)
        .bind(mtu)
        .bind(mode.as_deref())
        .bind(description.as_deref())
        .bind(effective_policy)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update vm_interface: {}", e)))?;

        // Replay immediately before commit; the write may have waited on a row
        // lock or the referenced policy.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                vm_interface_policy_attributes(),
            )
            .await?;
        if effective_policy != stored_policy
            && let Some(policy_id) = effective_policy
        {
            authorize_vm_interface_reference(
                &mut transaction,
                authorize,
                VM_INTERFACE_VLAN_TRANSLATION_POLICY_CONTENT_TYPE,
                "vlan_translation_policy_id",
                policy_id,
            )
            .await?;
        }

        let record = Self::stored_row(&mut transaction, id, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn bulk_create(
        &self,
        items: &[NewVmInterface],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkVmInterfaceResult, AppError> {
        let mut created = Vec::new();
        let mut errors = Vec::new();

        // One batch transaction and one graph lock, with one savepoint per item:
        // a refused or failed item rolls back alone while the others still
        // commit. Per-item replay only proves authority at that item's own
        // insertion; the final authority of the whole batch is re-decided below,
        // immediately before this transaction's commit.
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
                    created.push(record);
                }
                Err(error) => {
                    savepoint.rollback().await.map_err(|rollback_error| {
                        AppError::Database(format!(
                            "Failed to roll back savepoint: {rollback_error}"
                        ))
                    })?;
                    errors.push(format!(
                        "Failed to insert vm_interface '{}': {}",
                        item.name, error
                    ));
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's reference lock, so the current authority of the
        // whole batch must be re-decided after that wait. A failure here rolls back
        // the owning transaction instead of persisting a stale decision.
        let persisted: Vec<&NewVmInterface> = items
            .iter()
            .filter(|item| created.iter().any(|record| record.id == item.id))
            .collect();
        for item in &persisted {
            Self::authorize_create_candidate(&mut transaction, item, authorize).await?;
        }
        // The echoes are rebuilt on the same connection after that replay, so no
        // label rendered before the wait is returned as current.
        let mut echoes = Vec::with_capacity(persisted.len());
        for item in &persisted {
            echoes.push(
                Self::stored_row(&mut transaction, item.id, authorize)
                    .await?
                    .ok_or_else(|| {
                        AppError::Database("Bulk-created vm interface disappeared".to_string())
                    })?,
            );
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk vm_interface insert: {}", e))
        })?;

        Ok(BulkVmInterfaceResult {
            created: echoes,
            errors,
        })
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
                vm_interface_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove; a missing row keeps
        // the established idempotent 204 contract.
        if Self::lock_preimage(&mut transaction, id).await?.is_some() {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                "virtualization_vminterface",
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
                vm_interface_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
