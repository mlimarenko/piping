use serde_json::json;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Transaction};
use uuid::Uuid;

use super::super::super::list_query::{ListColumn, push_id_filter, push_string_in, push_uuid_in};
use super::super::repository::{
    VirtualMachineFilter, VirtualMachineListProjection, VirtualMachineRepository,
};
use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::custom_fields::domain::ApplicabilitySqlSubject;
use crate::errors::AppError;
use crate::inventory::application::{InventoryMutationAuthorizer, IpamService};
use crate::inventory::domain::{VirtualMachine, VirtualMachineListView};
use crate::shared::list_query::WhereState;
use crate::shared::list_query::{ListValueType, push_list_ordering};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

/// Facet columns of `virtualization_virtualmachine` (aliased `v`) for the
/// row-visibility predicate. VMs expose the same facets as devices.
const VM_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "v.id",
    object_type: "'virtualization.virtualmachine'",
    role_id: "v.role_id",
    site_id: "v.site_id",
    region_id: "(SELECT region_site.region_id FROM dcim_site region_site WHERE region_site.id = v.site_id)",
    tenant_id: "v.tenant_id",
    platform_id: "v.platform_id",
    cluster_id: "v.cluster_id",
    status: "v.status",
    inventory_attributes: None,
};

pub const VIRTUAL_MACHINE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "v.name", "name"),
    ListColumn::enum_filter("status", "v.status", "v.status", "status"),
    ListColumn::fk_filter(
        "cluster",
        "c.name",
        "cluster_id",
        "v.cluster_id",
        "Clusters",
        "inventory.resources.fields.cluster",
    ),
    ListColumn::fk_filter(
        "tenant",
        "t.name",
        "tenant_id",
        "v.tenant_id",
        "Tenants",
        "inventory.resources.fields.tenant",
    ),
    ListColumn::fk_filter(
        "role",
        "r.name",
        "role_id",
        "v.role_id",
        "Device Roles",
        "inventory.resources.fields.role",
    ),
    ListColumn::fk_filter(
        "site",
        "s.name",
        "site_id",
        "v.site_id",
        "Sites",
        "inventory.resources.fields.site",
    ),
    ListColumn::fk_filter(
        "platform",
        "p.name",
        "platform_id",
        "v.platform_id",
        "Platforms",
        "inventory.resources.fields.platform",
    ),
    ListColumn::fk_filter(
        "virtual_machine_type",
        "vt.name",
        "virtual_machine_type_id",
        "v.virtual_machine_type_id",
        "Virtual Machine Types",
        "inventory.resources.fields.virtualMachineType",
    ),
    ListColumn::sortable(
        "primary_ip",
        "COALESCE(v.primary_ip4_id::text, v.primary_ip6_id::text)",
        "inventory.resources.fields.primaryIp",
    ),
    ListColumn::sortable("vcpus", "v.vcpus", "inventory.resources.fields.vcpus")
        .with_value_type(ListValueType::Decimal),
    ListColumn::sortable("memory", "v.memory", "inventory.resources.fields.memory")
        .with_value_type(ListValueType::Integer),
    ListColumn::sortable("disk", "v.disk", "inventory.resources.fields.disk")
        .with_value_type(ListValueType::Integer),
];

fn push_virtual_machine_filters(
    builder: &mut QueryBuilder<Postgres>,
    filter: &VirtualMachineFilter,
    search: Option<&str>,
) {
    let mut where_state = WhereState::new();
    push_id_filter(builder, &mut where_state, "v.id", filter.ids.as_deref());
    push_uuid_in(
        builder,
        &mut where_state,
        "v.cluster_id",
        &filter.cluster_id,
    );
    push_uuid_in(builder, &mut where_state, "v.site_id", &filter.site_id);
    push_uuid_in(builder, &mut where_state, "v.tenant_id", &filter.tenant_id);
    push_uuid_in(builder, &mut where_state, "v.role_id", &filter.role_id);
    push_uuid_in(
        builder,
        &mut where_state,
        "v.platform_id",
        &filter.platform_id,
    );
    push_string_in(builder, &mut where_state, "v.status", &filter.status);
    push_uuid_in(
        builder,
        &mut where_state,
        "v.virtual_machine_type_id",
        &filter.virtual_machine_type_id,
    );
    if let Some(search_term) = search {
        where_state.and(builder);
        builder.push("v.name ILIKE ");
        builder.push_bind(search_term.to_owned());
    }
    if let Some(predicate) = filter.visibility.as_ref().filter(|p| !p.is_always()) {
        where_state.and(builder);
        push_visibility_expr(builder, predicate, &VM_VISIBILITY_COLUMNS);
    }
}

/// Canonical content-type token of a VirtualMachine.
const VM_OBJECT_TYPE: &str = "virtualization.virtualmachine";

#[derive(Clone, Copy)]
struct VirtualMachineReference {
    field: &'static str,
    table: &'static str,
    object_type: &'static str,
}

impl VirtualMachineReference {
    const SITE: Self = Self {
        field: "site_id",
        table: "dcim_site",
        object_type: "dcim.site",
    };
    const CLUSTER: Self = Self {
        field: "cluster_id",
        table: "virtualization_cluster",
        object_type: "virtualization.cluster",
    };
    const TENANT: Self = Self {
        field: "tenant_id",
        table: "tenancy_tenant",
        object_type: "tenancy.tenant",
    };
    const ROLE: Self = Self {
        field: "role_id",
        table: "dcim_devicerole",
        object_type: "dcim.devicerole",
    };
    const PLATFORM: Self = Self {
        field: "platform_id",
        table: "dcim_platform",
        object_type: "dcim.platform",
    };
    const VM_TYPE: Self = Self {
        field: "virtual_machine_type_id",
        table: "virtualization_virtualmachinetype",
        object_type: "virtualization.virtualmachinetype",
    };
}

/// Policy attributes of one locked `virtualization_virtualmachine` row, matching
/// the registry projection (`site_id`, `role_id`, `tenant_id`, `status`).
fn vm_policy_attributes(
    site_id: Option<Uuid>,
    role_id: Option<Uuid>,
    tenant_id: Option<Uuid>,
    status: &str,
) -> serde_json::Value {
    json!({
        "object_type": VM_OBJECT_TYPE,
        "site_id": site_id.map(|id| id.to_string()),
        "role_id": role_id.map(|id| id.to_string()),
        "tenant_id": tenant_id.map(|id| id.to_string()),
        "status": status,
    })
}

#[derive(sqlx::FromRow)]
struct VirtualMachineMutationPreimage {
    site_id: Option<Uuid>,
    cluster_id: Option<Uuid>,
    tenant_id: Option<Uuid>,
    role_id: Option<Uuid>,
    platform_id: Option<Uuid>,
    virtual_machine_type_id: Option<Uuid>,
    status: String,
}

async fn load_vm_preimage(
    transaction: &mut Transaction<'_, Postgres>,
    vm_id: Uuid,
) -> Result<Option<VirtualMachineMutationPreimage>, AppError> {
    sqlx::query_as::<_, VirtualMachineMutationPreimage>(
        "SELECT site_id, cluster_id, tenant_id, role_id, platform_id, \
         virtual_machine_type_id, status \
         FROM virtualization_virtualmachine WHERE id = $1 FOR UPDATE",
    )
    .bind(vm_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(crate::errors::classify_sqlx_error_owned)
}

async fn authorize_vm_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    reference: VirtualMachineReference,
    id: Uuid,
) -> Result<(), AppError> {
    let attributes = match reference.object_type {
        "dcim.site" => {
            let row: Option<(Option<Uuid>, String)> =
                sqlx::query_as("SELECT tenant_id, status FROM dcim_site WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut **transaction)
                    .await
                    .map_err(crate::errors::classify_sqlx_error_owned)?;
            let Some((tenant_id, status)) = row else {
                return Err(AppError::Validation(format!(
                    "{} reference does not exist",
                    reference.field
                )));
            };
            json!({
                "object_type": reference.object_type,
                "tenant_id": tenant_id.map(|value| value.to_string()),
                "status": status,
            })
        }
        "virtualization.cluster" => {
            let tenant_id: Option<Option<Uuid>> =
                sqlx::query_scalar("SELECT tenant_id FROM virtualization_cluster WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut **transaction)
                    .await
                    .map_err(crate::errors::classify_sqlx_error_owned)?;
            let Some(tenant_id) = tenant_id else {
                return Err(AppError::Validation(format!(
                    "{} reference does not exist",
                    reference.field
                )));
            };
            json!({
                "object_type": reference.object_type,
                "tenant_id": tenant_id.map(|value| value.to_string()),
            })
        }
        _ => {
            let mut query = QueryBuilder::<Postgres>::new("SELECT id FROM ");
            query
                .push(reference.table)
                .push(" WHERE id = ")
                .push_bind(id);
            let exists: Option<Uuid> = query
                .build_query_scalar()
                .fetch_optional(&mut **transaction)
                .await
                .map_err(crate::errors::classify_sqlx_error_owned)?;
            if exists.is_none() {
                return Err(AppError::Validation(format!(
                    "{} reference does not exist",
                    reference.field
                )));
            }
            json!({"object_type": reference.object_type})
        }
    };
    authorize
        .authorize(transaction.as_mut(), Action::Read, id, attributes)
        .await
}

async fn authorize_new_vm_references(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    vm: &VirtualMachine,
    previous: Option<&VirtualMachineMutationPreimage>,
) -> Result<(), AppError> {
    let create = previous.is_none();
    if let Some(id) = vm.site_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.site_id))
    {
        authorize_vm_reference(transaction, authorize, VirtualMachineReference::SITE, id).await?;
    }
    if let Some(id) = vm.cluster_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.cluster_id))
    {
        authorize_vm_reference(transaction, authorize, VirtualMachineReference::CLUSTER, id)
            .await?;
    }
    if let Some(id) = vm.tenant_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.tenant_id))
    {
        authorize_vm_reference(transaction, authorize, VirtualMachineReference::TENANT, id).await?;
    }
    if let Some(id) = vm.role_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.role_id))
    {
        authorize_vm_reference(transaction, authorize, VirtualMachineReference::ROLE, id).await?;
    }
    if let Some(id) = vm.platform_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.platform_id))
    {
        authorize_vm_reference(
            transaction,
            authorize,
            VirtualMachineReference::PLATFORM,
            id,
        )
        .await?;
    }
    if let Some(id) = vm.virtual_machine_type_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.virtual_machine_type_id))
    {
        authorize_vm_reference(transaction, authorize, VirtualMachineReference::VM_TYPE, id)
            .await?;
    }
    Ok(())
}

#[derive(Clone)]
pub struct SqlxVirtualMachineRepository {
    pool: PgPool,
}

impl SqlxVirtualMachineRepository {
    pub async fn collected_host_fields(
        &self,
        id: Uuid,
    ) -> Result<Vec<crate::inventory::domain::collected_presence::CollectedHostField>, AppError>
    {
        super::super::native::host_provenance::read(&self.pool, id, true).await
    }
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn selected_columns(projection: VirtualMachineListProjection) -> Vec<&'static str> {
        let mut columns = vec![
            "id",
            "external_id",
            "name",
            "cluster_id",
            "site_id",
            "tenant_id",
            "role_id",
            "platform_id",
            "virtual_machine_type_id",
            // NUMERIC does not decode into f64 — without this cast the read
            // fails (and used to silently decay to None under `.ok()`).
            "vcpus::float8 AS vcpus",
            "memory",
            "disk",
            "description",
            "comments",
            "config_template_id",
            "local_context_data",
            "tags",
            "custom_field_data",
            "piping_synced_at",
        ];
        if projection.include_status {
            columns.push("status");
        }
        if projection.include_primary_ip4_id {
            columns.push("primary_ip4_id");
        }
        if projection.include_primary_ip6_id {
            columns.push("primary_ip6_id");
        }
        columns
    }

    fn push_select_columns(
        builder: &mut QueryBuilder<Postgres>,
        projection: VirtualMachineListProjection,
    ) {
        builder.push("SELECT ");
        builder.push(Self::selected_columns(projection).join(", "));
        builder.push(" FROM virtualization_virtualmachine");
    }

    /// The projection every fixed-SELECT caller of `parse_vm_row` uses: all
    /// three optional columns present.
    const FULL_PROJECTION: VirtualMachineListProjection = VirtualMachineListProjection {
        include_status: true,
        include_primary_ip4_id: true,
        include_primary_ip6_id: true,
    };

    /// Parse a VM row against the projection that produced it — the same
    /// contract as `parse_device_row`: optional columns are skipped by
    /// construction when unselected, everything selected reads through `col`
    /// and fails with the column name instead of decaying to `None`.
    fn parse_vm_row(
        row: &PgRow,
        projection: VirtualMachineListProjection,
    ) -> Result<VirtualMachine, AppError> {
        Ok(VirtualMachine {
            id: col(row, "id")?,
            external_id: col(row, "external_id")?,
            name: col(row, "name")?,
            cluster_id: col(row, "cluster_id")?,
            site_id: col(row, "site_id")?,
            tenant_id: col(row, "tenant_id")?,
            role_id: col(row, "role_id")?,
            platform_id: col(row, "platform_id")?,
            virtual_machine_type_id: col(row, "virtual_machine_type_id")?,
            status: if projection.include_status {
                col(row, "status")?
            } else {
                None
            },
            primary_ip4_id: if projection.include_primary_ip4_id {
                col(row, "primary_ip4_id")?
            } else {
                None
            },
            primary_ip6_id: if projection.include_primary_ip6_id {
                col(row, "primary_ip6_id")?
            } else {
                None
            },
            vcpus: col(row, "vcpus")?,
            memory: col(row, "memory")?,
            disk: col(row, "disk")?,
            description: col(row, "description")?,
            comments: col(row, "comments")?,
            config_template_id: col(row, "config_template_id")?,
            local_context_data: col(row, "local_context_data")?,
            tags: col(row, "tags")?,
            custom_fields: col(row, "custom_field_data")?,
            piping_synced_at: col(row, "piping_synced_at")?,
            piping_connection_profile_ids: Vec::new(),
        })
    }
}

impl VirtualMachineRepository for SqlxVirtualMachineRepository {
    async fn get_by_id(&self, vm_id: Uuid) -> Result<Option<VirtualMachine>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT id, external_id, name, cluster_id, site_id, tenant_id, role_id, status,
                   primary_ip4_id, primary_ip6_id, platform_id, virtual_machine_type_id,
                   vcpus::float8 AS vcpus, memory, disk,
                   description, comments, config_template_id, local_context_data, tags,
                   custom_field_data, piping_synced_at
            FROM virtualization_virtualmachine
            WHERE id = $1
            "#,
        )
        .bind(vm_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to load virtual machine: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_vm_row(&row, Self::FULL_PROJECTION)?)),
            None => Ok(None),
        }
    }

    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<VirtualMachine>, AppError> {
        self.list_paginated_projected(
            VirtualMachineListProjection {
                include_status: true,
                include_primary_ip4_id: true,
                include_primary_ip6_id: true,
            },
            limit,
            offset,
        )
        .await
    }

    async fn list_paginated_projected(
        &self,
        projection: VirtualMachineListProjection,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<VirtualMachine>, AppError> {
        let resolved_limit = clamp_limit(limit);
        let resolved_offset = clamp_offset(offset);
        tracing::debug!(
            target: "piping_backend::contexts::inventory::infrastructure::persistence::repositories::virtualization::virtual_machine_repository",
            operation = "inventory.virtual_machines.list_paginated_projected",
            columns = %Self::selected_columns(projection).join(","),
            limit = resolved_limit,
            offset = resolved_offset,
            "Inventory virtual machine list projection prepared"
        );

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_select_columns(&mut builder, projection);
        builder.push(" ORDER BY name");
        builder.push(" LIMIT ");
        builder.push_bind(resolved_limit as i64);
        builder.push(" OFFSET ");
        builder.push_bind(resolved_offset as i64);

        let rows =
            builder.build().fetch_all(&self.pool).await.map_err(|e| {
                AppError::Database(format!("Failed to list virtual machines: {}", e))
            })?;

        rows.iter()
            .map(|row| Self::parse_vm_row(row, projection))
            .collect::<Result<Vec<VirtualMachine>, AppError>>()
    }

    async fn list_hydrated(
        &self,
        filter: VirtualMachineFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
    ) -> Result<(Vec<VirtualMachineListView>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new(
            r#"
            SELECT v.id, v.name, v.status,
                   v.site_id, s.name AS site_name,
                   v.cluster_id, c.name AS cluster_name,
                   v.tenant_id, t.name AS tenant_name,
                   v.role_id, r.name AS role_name,
                   v.platform_id, p.name AS platform_name,
                   v.virtual_machine_type_id, vt.name AS virtual_machine_type_name,
                   v.primary_ip4_id, v.primary_ip6_id,
                   v.vcpus::float8 AS vcpus, v.memory, v.disk,
                   COUNT(*) OVER() AS total_count
            FROM virtualization_virtualmachine v
            LEFT JOIN dcim_site s ON s.id = v.site_id
            LEFT JOIN virtualization_cluster c ON c.id = v.cluster_id
            LEFT JOIN tenancy_tenant t ON t.id = v.tenant_id
            LEFT JOIN dcim_devicerole r ON r.id = v.role_id
            LEFT JOIN dcim_platform p ON p.id = v.platform_id
            LEFT JOIN virtualization_virtualmachinetype vt ON vt.id = v.virtual_machine_type_id
            "#,
        );

        push_virtual_machine_filters(&mut builder, &filter, search);

        if let Some(ordering) = &filter.ordering {
            push_list_ordering(
                &mut builder,
                ordering,
                "v.custom_field_data",
                ApplicabilitySqlSubject::VirtualMachine,
                "v.id",
                &[],
                |builder| {
                    push_visibility_expr(
                        builder,
                        filter
                            .custom_field_visibility
                            .as_ref()
                            .unwrap_or(&VisibilityPredicate::Never),
                        &VM_VISIBILITY_COLUMNS,
                    );
                    Ok(())
                },
            )?;
        } else {
            builder.push(" ORDER BY v.name COLLATE public.natural_sort ASC NULLS LAST, v.id ASC");
        }
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!("Failed to list virtual machines hydrated: {}", e))
        })?;

        // `unwrap_or(0)` on the window count would report an empty first page
        // on a decode error instead of failing; read it like every other column.
        let total: i64 = match rows.first() {
            Some(row) => col(row, "total_count")?,
            None => {
                let mut count = QueryBuilder::<Postgres>::new(
                    "SELECT COUNT(*) FROM virtualization_virtualmachine v",
                );
                push_virtual_machine_filters(&mut count, &filter, search);
                count
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|e| {
                        AppError::Database(format!(
                            "Failed to count virtual machines hydrated: {e}"
                        ))
                    })?
            }
        };

        let items = rows
            .iter()
            .map(|row| {
                Ok(VirtualMachineListView {
                    id: col(row, "id")?,
                    name: col(row, "name")?,
                    status: col(row, "status")?,
                    site_id: col(row, "site_id")?,
                    site_name: col(row, "site_name")?,
                    cluster_id: col(row, "cluster_id")?,
                    cluster_name: col(row, "cluster_name")?,
                    tenant_id: col(row, "tenant_id")?,
                    tenant_name: col(row, "tenant_name")?,
                    role_id: col(row, "role_id")?,
                    role_name: col(row, "role_name")?,
                    platform_id: col(row, "platform_id")?,
                    platform_name: col(row, "platform_name")?,
                    virtual_machine_type_id: col(row, "virtual_machine_type_id")?,
                    virtual_machine_type_name: col(row, "virtual_machine_type_name")?,
                    primary_ip4_id: col(row, "primary_ip4_id")?,
                    primary_ip6_id: col(row, "primary_ip6_id")?,
                    vcpus: col(row, "vcpus")?,
                    memory: col(row, "memory")?,
                    disk: col(row, "disk")?,
                })
            })
            .collect::<Result<Vec<VirtualMachineListView>, AppError>>()?;

        Ok((items, total))
    }

    async fn create(
        &self,
        vm: &VirtualMachine,
        primary_ip: Option<&str>,
        ipam: &IpamService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<Uuid>, AppError> {
        self.create_with_secret_intents(vm, Vec::new(), primary_ip, ipam, authorize)
            .await
    }

    async fn update(
        &self,
        vm: &VirtualMachine,
        primary_ip: Option<&str>,
        ipam: &IpamService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<Uuid>, AppError> {
        self.update_with_secret_intents(vm, Vec::new(), primary_ip, ipam, authorize)
            .await
    }

    async fn delete(
        &self,
        vm_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        self.delete_authorized(vm_id, authorize).await
    }
}

impl SqlxVirtualMachineRepository {
    /// Start a VirtualMachine mutation transaction whose policy reads see
    /// authority committed after the caller's lock wait.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        super::super::extras::tag_repository::lock_tag_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// Delete one VirtualMachine after authorizing the locked existing row.
    /// Lock order matches the shared delete guard.
    async fn delete_authorized(
        &self,
        vm_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        let preimage = load_vm_preimage(&mut transaction, vm_id)
            .await?
            .ok_or_else(|| AppError::NotFound("Virtual machine not found".into()))?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                vm_id,
                vm_policy_attributes(
                    preimage.site_id,
                    preimage.role_id,
                    preimage.tenant_id,
                    &preimage.status,
                ),
            )
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "virtualization_virtualmachine",
            vm_id,
        )
        .await?;
        // The guard scans/locks cascade consumers after the first decision;
        // re-authorize the locked preimage immediately before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                vm_id,
                vm_policy_attributes(
                    preimage.site_id,
                    preimage.role_id,
                    preimage.tenant_id,
                    &preimage.status,
                ),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    pub async fn update_with_secret_intents(
        &self,
        vm: &VirtualMachine,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        primary_ip: Option<&str>,
        ipam: &IpamService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<Uuid>, AppError> {
        use crate::secrets::application::SecretFieldIntentService;
        use crate::secrets::infrastructure::SqlxSecretRepository;
        use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = self.begin_mutation().await?;
        lock_field_intent_batch(&mut tx, &inputs).await?;
        let preimage = load_vm_preimage(&mut tx, vm.id)
            .await?
            .ok_or_else(|| AppError::NotFound("Virtual machine not found".into()))?;
        // Reference authority may itself wait; take the host decision after it.
        authorize_new_vm_references(&mut tx, authorize, vm, Some(&preimage)).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                vm.id,
                vm_policy_attributes(
                    preimage.site_id,
                    preimage.role_id,
                    preimage.tenant_id,
                    &preimage.status,
                ),
            )
            .await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                vm.id,
                vm_policy_attributes(
                    vm.site_id,
                    vm.role_id,
                    vm.tenant_id,
                    vm.status.as_deref().unwrap_or("active"),
                ),
            )
            .await?;
        sqlx::query(
            r#"
            UPDATE virtualization_virtualmachine
            SET name = $2,
                cluster_id = $3,
                tenant_id = $4,
                role_id = $5,
                site_id = $6,
                status = $7,
                primary_ip4_id = $8,
                primary_ip6_id = $9,
                platform_id = $10,
                vcpus = $11,
                memory = $12,
                disk = $13,
                description = $14,
                comments = $15,
                config_template_id = $16,
                local_context_data = $17,
                tags = $18,
                custom_field_data = COALESCE($19, custom_field_data),
                external_id = COALESCE($20, external_id),
                piping_synced_at = COALESCE($21, piping_synced_at),
                virtual_machine_type_id = $22
            WHERE id = $1
            "#,
        )
        .bind(vm.id)
        .bind(&vm.name)
        .bind(vm.cluster_id)
        .bind(vm.tenant_id)
        .bind(vm.role_id)
        .bind(vm.site_id)
        .bind(vm.status.as_deref().unwrap_or("active"))
        .bind(vm.primary_ip4_id)
        .bind(vm.primary_ip6_id)
        .bind(vm.platform_id)
        .bind(vm.vcpus)
        .bind(vm.memory)
        .bind(vm.disk)
        .bind(vm.description.as_deref().unwrap_or(""))
        .bind(vm.comments.as_deref().unwrap_or(""))
        .bind(vm.config_template_id)
        .bind(vm.local_context_data.clone())
        .bind(&vm.tags)
        .bind(vm.custom_fields.clone())
        .bind(vm.external_id)
        .bind(vm.piping_synced_at)
        .bind(vm.virtual_machine_type_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update virtual machine: {}", e)))?;
        let primary_ip_receipt = ipam
            .set_primary_ip_for_vm_in_transaction(
                &mut tx,
                vm.id,
                vm.tenant_id,
                primary_ip,
                authorize,
            )
            .await?;
        SecretFieldIntentService::new(std::sync::Arc::new(SqlxSecretRepository::new(
            self.pool.clone(),
        )))
        .apply_intents_in_transaction(&mut tx, inputs)
        .await?;
        // The host write and any trigger/FK/row-lock wait can outlive the first
        // decision; re-derive current authority for both host legs and every
        // attached reference immediately before commit.
        {
            authorize
                .authorize(
                    tx.as_mut(),
                    Action::Update,
                    vm.id,
                    vm_policy_attributes(
                        preimage.site_id,
                        preimage.role_id,
                        preimage.tenant_id,
                        &preimage.status,
                    ),
                )
                .await?;
            authorize
                .authorize(
                    tx.as_mut(),
                    Action::Update,
                    vm.id,
                    vm_policy_attributes(
                        vm.site_id,
                        vm.role_id,
                        vm.tenant_id,
                        vm.status.as_deref().unwrap_or("active"),
                    ),
                )
                .await?;
            authorize_new_vm_references(&mut tx, authorize, vm, Some(&preimage)).await?;
        }
        primary_ip_receipt
            .authorize_created_rows_on(tx.as_mut(), authorize)
            .await?;
        tx.commit().await?;
        Ok(primary_ip_receipt.primary_ip_id())
    }

    pub async fn create_with_secret_intents(
        &self,
        vm: &VirtualMachine,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        primary_ip: Option<&str>,
        ipam: &IpamService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<Uuid>, AppError> {
        use crate::secrets::application::SecretFieldIntentService;
        use crate::secrets::infrastructure::SqlxSecretRepository;
        use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;

        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = self.begin_mutation().await?;
        lock_field_intent_batch(&mut tx, &inputs).await?;
        authorize_new_vm_references(&mut tx, authorize, vm, None).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                vm.id,
                vm_policy_attributes(
                    vm.site_id,
                    vm.role_id,
                    vm.tenant_id,
                    vm.status.as_deref().unwrap_or("active"),
                ),
            )
            .await?;
        sqlx::query(
            r#"
            INSERT INTO virtualization_virtualmachine (
                id, custom_field_data, name, status, comments, description,
                interface_count, virtual_disk_count, serial, start_on_boot,
                cluster_id, tenant_id, role_id, site_id, platform_id,
                primary_ip4_id, primary_ip6_id, vcpus, memory, disk,
                config_template_id, local_context_data, tags, external_id,
                piping_synced_at, virtual_machine_type_id
            )
            VALUES (
                $1, COALESCE($2, '{}'::jsonb), $3, $4, $5, $6,
                0, 0, '', 'false',
                $7, $8, $9, $10, $11, $12, $13,
                $14, $15, $16, $17, $18, $19, $20, $21, $22
            )
            "#,
        )
        .bind(vm.id)
        .bind(vm.custom_fields.clone())
        .bind(&vm.name)
        .bind(vm.status.as_deref().unwrap_or("active"))
        .bind(vm.comments.as_deref().unwrap_or(""))
        .bind(vm.description.as_deref().unwrap_or(""))
        .bind(vm.cluster_id)
        .bind(vm.tenant_id)
        .bind(vm.role_id)
        .bind(vm.site_id)
        .bind(vm.platform_id)
        .bind(vm.primary_ip4_id)
        .bind(vm.primary_ip6_id)
        .bind(vm.vcpus)
        .bind(vm.memory)
        .bind(vm.disk)
        .bind(vm.config_template_id)
        .bind(vm.local_context_data.clone())
        .bind(&vm.tags)
        .bind(vm.external_id)
        .bind(vm.piping_synced_at)
        .bind(vm.virtual_machine_type_id)
        .execute(&mut *tx)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
        let primary_ip_receipt = ipam
            .set_primary_ip_for_vm_in_transaction(
                &mut tx,
                vm.id,
                vm.tenant_id,
                primary_ip,
                authorize,
            )
            .await?;
        SecretFieldIntentService::new(std::sync::Arc::new(SqlxSecretRepository::new(
            self.pool.clone(),
        )))
        .apply_intents_in_transaction(&mut tx, inputs)
        .await?;
        // The host write and any trigger/FK/row-lock wait can outlive the first
        // decision; re-derive current authority for both host legs and every
        // attached reference immediately before commit.
        {
            authorize
                .authorize(
                    tx.as_mut(),
                    Action::Create,
                    vm.id,
                    vm_policy_attributes(
                        vm.site_id,
                        vm.role_id,
                        vm.tenant_id,
                        vm.status.as_deref().unwrap_or("active"),
                    ),
                )
                .await?;
            authorize_new_vm_references(&mut tx, authorize, vm, None).await?;
        }
        primary_ip_receipt
            .authorize_created_rows_on(tx.as_mut(), authorize)
            .await?;
        tx.commit().await?;
        Ok(primary_ip_receipt.primary_ip_id())
    }
}
