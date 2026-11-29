use std::net::IpAddr;
use std::str::FromStr;

use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::{
    VisibilityColumns, push_visibility_expr,
};
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_string_in, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// Canonical assignment validity is separate from primary-management ownership:
/// a primary IP with a dangling interface assignment is not a valid binding.
pub(crate) async fn address_assignment_valid(
    connection: &mut sqlx::PgConnection,
    id: Uuid,
) -> Result<bool, AppError> {
    sqlx::query_scalar("SELECT (ip.assigned_object_id IS NULL AND ip.assigned_object_type_id IS NULL) OR (ct.app_label = 'dcim' AND ct.model = 'interface' AND EXISTS (SELECT 1 FROM dcim_interface WHERE id = ip.assigned_object_id)) OR (ct.app_label = 'virtualization' AND ct.model = 'vminterface' AND EXISTS (SELECT 1 FROM virtualization_vminterface WHERE id = ip.assigned_object_id)) FROM ipam_ipaddress ip LEFT JOIN inventory_content_type ct ON ct.id = ip.assigned_object_type_id WHERE ip.id = $1")
        .bind(id).fetch_optional(connection).await.map_err(crate::errors::classify_sqlx_error_owned).map(|value: Option<Option<bool>>| value.flatten().unwrap_or(false))
}
/// Resolve typed inventory ownership, not equality of address strings.
pub(crate) async fn address_host_owners(
    connection: &mut sqlx::PgConnection,
    id: Uuid,
) -> Result<
    std::collections::BTreeSet<crate::inventory::domain::native::dataflow::DataflowEndpoint>,
    AppError,
> {
    use crate::inventory::domain::native::dataflow::{DataflowEndpoint, EndpointType};
    let rows: Vec<(String, Uuid)> = sqlx::query_as("SELECT 'dcim.device' AS object_type, id AS object_id FROM dcim_device WHERE primary_ip4_id = $1 OR primary_ip6_id = $1 UNION SELECT 'virtualization.virtualmachine', id FROM virtualization_virtualmachine WHERE primary_ip4_id = $1 OR primary_ip6_id = $1 UNION SELECT 'dcim.device', i.device_id FROM ipam_ipaddress ip JOIN inventory_content_type ct ON ct.id = ip.assigned_object_type_id JOIN dcim_interface i ON i.id = ip.assigned_object_id WHERE ip.id = $1 AND ct.app_label = 'dcim' AND ct.model = 'interface' UNION SELECT 'virtualization.virtualmachine', i.virtual_machine_id FROM ipam_ipaddress ip JOIN inventory_content_type ct ON ct.id = ip.assigned_object_type_id JOIN virtualization_vminterface i ON i.id = ip.assigned_object_id WHERE ip.id = $1 AND ct.app_label = 'virtualization' AND ct.model = 'vminterface' ORDER BY object_type, object_id")
        .bind(id).fetch_all(connection).await.map_err(crate::errors::classify_sqlx_error_owned)?;
    rows.into_iter()
        .map(|(object_type, object_id)| {
            Ok(DataflowEndpoint {
                object_type: EndpointType::parse(&object_type)?,
                object_id,
            })
        })
        .collect()
}

pub const IP_ADDRESS_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "address",
        "ip.address",
        "inventory.ipAddresses.columns.address",
    ),
    ListColumn::enum_filter(
        "status",
        "ip.status",
        "status",
        "inventory.ipAddresses.columns.status",
    ),
    ListColumn::enum_filter(
        "role",
        "ip.role",
        "role",
        "inventory.ipAddresses.columns.role",
    ),
    ListColumn::sortable(
        "dns_name",
        "ip.dns_name",
        "inventory.ipAddresses.columns.dnsName",
    ),
    ListColumn::sortable(
        "description",
        "ip.description",
        "inventory.ipAddresses.columns.description",
    ),
    ListColumn::fk_filter(
        "assigned_object_id",
        "ip.assigned_object_id",
        "assigned_object_id",
        "ip.assigned_object_id",
        "interfaces",
        "inventory.ipAddresses.columns.interface",
    ),
    ListColumn::fk_filter(
        "assigned_object_type_id",
        "ip.assigned_object_type_id",
        "assigned_object_type_id",
        "assigned_object_type_id",
        "contentTypes",
        "inventory.ipAddresses.columns.assignedObjectType",
    ),
    ListColumn::fk_filter(
        "tenant_id",
        "ip.tenant_id",
        "tenant_id",
        "tenant_id",
        "tenants",
        "inventory.ipAddresses.columns.tenant",
    ),
    ListColumn::fk_filter(
        "vrf_id",
        "ip.vrf_id",
        "vrf_id",
        "vrf_id",
        "vrfs",
        "inventory.ipAddresses.columns.vrf",
    ),
];

/// Render the IP address row predicate against the `ip` alias. Site, region,
/// role, platform and cluster are not facets of this projection, so a policy
/// constraint naming one folds to "no row" rather than comparing an absent column.
fn ip_address_visibility_columns() -> VisibilityColumns {
    VisibilityColumns {
        inventory_attributes: None,
        id: "ip.id",
        object_type: "'ipam.ipaddress'",
        role_id: "NULL::text",
        site_id: "NULL::text",
        region_id: "NULL::text",
        tenant_id: "ip.tenant_id",
        platform_id: "NULL::text",
        cluster_id: "NULL::text",
        status: "ip.status",
    }
}

/// Canonical view of an `ipam_ipaddress` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct IpAddressRecord {
    pub id: Uuid,
    /// CIDR form (`address::text`), e.g. `10.10.10.250/24`.
    pub address: String,
    pub status: String,
    pub role: Option<String>,
    pub dns_name: String,
    pub description: String,
    pub assigned_object_id: Option<Uuid>,
    pub assigned_object_type_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub vrf_id: Option<Uuid>,
    pub interface_name: Option<String>,
    pub tenant_name: Option<String>,
    pub vrf_name: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct IpAddressListFilter {
    pub search: Option<String>,
    pub parent_prefix: Option<String>,
    pub device_id: Option<Uuid>,
    pub virtual_machine_id: Option<Uuid>,
    pub status: Vec<String>,
    pub role: Vec<String>,
    pub assigned_object_id: Vec<Uuid>,
    pub assigned_object_type_id: Vec<Uuid>,
    pub tenant_id: Vec<Uuid>,
    pub vrf_id: Vec<Uuid>,
    /// Row predicate applied by both the page query and the empty-page count
    /// fallback, before pagination, so a total never counts invisible rows.
    pub visibility: Option<VisibilityPredicate>,
}

#[derive(Debug, Clone)]
pub struct NewIpAddress {
    pub id: Uuid,
    /// CIDR form after normalization (always contains `/`).
    pub address: String,
    pub status: String,
    pub assigned_object: Option<crate::inventory::domain::object_ref::ObjectRefInput>,
    pub dns_name: Option<String>,
    pub description: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub vrf_id: Option<Uuid>,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateIpAddress {
    /// Handler snapshot `(content_type_id, object_id)`. Both NULL means detached;
    /// this is an atomic compare precondition, never an optional authorization bypass.
    pub expected_assigned_object: (Option<Uuid>, Option<Uuid>),
    pub address: Option<String>,
    pub status: Option<String>,
    pub assigned_object: Option<Option<crate::inventory::domain::object_ref::ObjectRefInput>>,
    pub dns_name: Option<String>,
    pub description: Option<String>,
    pub tenant_id: Option<Option<Uuid>>,
    pub vrf_id: Option<Option<Uuid>>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait IpAddressRepository: Send + Sync {
    async fn get_by_id(&self, id: Uuid) -> Result<Option<IpAddressRecord>, AppError>;

    /// When a parent id is provided, results are joined through the concrete
    /// interface table for that parent (`dcim_interface` or
    /// `virtualization_vminterface`) and filtered by the parent FK.
    async fn list(
        &self,
        filter: IpAddressListFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<IpAddressRecord>, i64), AppError>;

    async fn create(
        &self,
        new_ip: &NewIpAddress,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<IpAddressRecord, AppError>;

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateIpAddress,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<IpAddressRecord>, AppError>;

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxIpAddressRepository {
    pool: PgPool,
}

#[derive(Debug, Clone, Copy, Default)]
struct ResolvedIpAssignment {
    object_id: Option<Uuid>,
    content_type_id: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
struct IpMutationPreimage {
    address: String,
    dns_name: String,
    description: String,
    tenant_id: Option<Uuid>,
    status: String,
    vrf_id: Option<Uuid>,
    assigned_object_type_id: Option<Uuid>,
    assigned_object_id: Option<Uuid>,
}

const IP_OBJECT_TYPE: &str = "ipam.ipaddress";

fn ip_policy_attributes(tenant_id: Option<Uuid>, status: &str) -> Value {
    json!({
        "object_type": IP_OBJECT_TYPE,
        "tenant_id": tenant_id.map(|id| id.to_string()),
        "status": status,
    })
}

async fn lock_ip_preimage(
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Option<IpMutationPreimage>, AppError> {
    sqlx::query_as::<_, IpMutationPreimage>(
        "SELECT address::text AS address, dns_name, description, tenant_id, status, vrf_id, \
         assigned_object_type_id, assigned_object_id \
         FROM ipam_ipaddress WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(crate::errors::classify_sqlx_error_owned)
}

async fn load_ip_record_on(
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<Option<IpAddressRecord>, AppError> {
    let row = sqlx::query(
        r#"
        SELECT ip.id,
               ip.address::text AS address,
               ip.status,
               ip.role,
               ip.dns_name,
               ip.description,
               ip.assigned_object_id,
               ip.assigned_object_type_id,
               ip.tenant_id,
               ip.vrf_id,
               COALESCE(iface.name, viface.name) AS interface_name,
               t.name AS tenant_name,
               v.name AS vrf_name
        FROM ipam_ipaddress ip
        LEFT JOIN dcim_interface iface ON iface.id = ip.assigned_object_id
        LEFT JOIN virtualization_vminterface viface ON viface.id = ip.assigned_object_id
        LEFT JOIN tenancy_tenant t ON t.id = ip.tenant_id
        LEFT JOIN ipam_vrf v ON v.id = ip.vrf_id
        WHERE ip.id = $1
        "#,
    )
    .bind(id)
    .fetch_optional(&mut *connection)
    .await
    .map_err(|e| AppError::Database(format!("Failed to load IP address: {}", e)))?;
    row.map(|row| SqlxIpAddressRepository::parse_row(&row))
        .transpose()
}

/// Authorize the current persisted assignment target for `action`.
async fn authorize_ip_target(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    action: Action,
    type_id: Uuid,
    object_id: Uuid,
) -> Result<(), AppError> {
    use crate::inventory::domain::content_type::{IP_ASSIGNED_OBJECT_TYPES, by_token, token};
    let def: Option<(String, String)> =
        sqlx::query_as("SELECT app_label, model FROM inventory_content_type WHERE id = $1")
            .bind(type_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(crate::errors::classify_sqlx_error_owned)?;
    let Some((app_label, model)) = def else {
        return Err(AppError::Validation(
            "Unsupported IP assignment type".into(),
        ));
    };
    let object_type = token(&app_label, &model);
    if !IP_ASSIGNED_OBJECT_TYPES.contains(&object_type.as_str()) {
        return Err(AppError::Validation(
            "Unsupported IP assignment type".into(),
        ));
    }
    let def = by_token(&object_type)
        .ok_or_else(|| AppError::Validation("Unknown IP assignment type".into()))?;
    let attributes = if object_type == "ipam.fhrpgroup" {
        let protocol: Option<String> =
            sqlx::query_scalar("SELECT protocol FROM ipam_fhrpgroup WHERE id = $1 FOR SHARE")
                .bind(object_id)
                .fetch_optional(&mut **transaction)
                .await
                .map_err(crate::errors::classify_sqlx_error_owned)?;
        let Some(protocol) = protocol else {
            return Err(AppError::Validation(
                "IP assignment target does not exist".into(),
            ));
        };
        json!({"object_type": object_type, "protocol": protocol})
    } else {
        let mut query = QueryBuilder::<Postgres>::new("SELECT id FROM ");
        query
            .push(def.table)
            .push(" WHERE id = ")
            .push_bind(object_id)
            .push(" FOR SHARE");
        let exists: Option<Uuid> = query
            .build_query_scalar()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(crate::errors::classify_sqlx_error_owned)?;
        if exists.is_none() {
            return Err(AppError::Validation(
                "IP assignment target does not exist".into(),
            ));
        }
        json!({"object_type": object_type})
    };
    authorize
        .authorize(transaction.as_mut(), action, object_id, attributes)
        .await
}

/// Authorize a newly attached tenant/VRF reference by its persisted row.
async fn authorize_ip_ref_read(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    object_type: &'static str,
    id: Uuid,
) -> Result<(), AppError> {
    use crate::inventory::domain::content_type::by_token;
    let def = by_token(object_type)
        .ok_or_else(|| AppError::Validation("Unknown IP reference type".into()))?;
    let mut query = QueryBuilder::<Postgres>::new("SELECT id FROM ");
    query.push(def.table).push(" WHERE id = ").push_bind(id);
    let exists: Option<Uuid> = query
        .build_query_scalar()
        .fetch_optional(&mut **transaction)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
    if exists.is_none() {
        return Err(AppError::Validation("IP reference does not exist".into()));
    }
    authorize
        .authorize(
            transaction.as_mut(),
            Action::Read,
            id,
            json!({"object_type": object_type}),
        )
        .await
}

impl SqlxIpAddressRepository {
    async fn begin_ip_write(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(crate::errors::classify_sqlx_error_owned)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *transaction)
            .await?;
        super::super::write_transaction::initialize(&mut transaction).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// Create an IP address with object-level authorization inside the write
    /// transaction.
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn apply_nullable_uuid_update(
        change: Option<Option<Uuid>>,
        current: Option<Uuid>,
    ) -> Option<Uuid> {
        change.unwrap_or(current)
    }

    fn parse_row(row: &PgRow) -> Result<IpAddressRecord, AppError> {
        Ok(IpAddressRecord {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read IP id: {}", e)))?,
            address: row
                .try_get("address")
                .map_err(|e| AppError::Database(format!("Failed to read IP address: {}", e)))?,
            status: row
                .try_get("status")
                .map_err(|e| AppError::Database(format!("Failed to read IP status: {}", e)))?,
            role: row
                .try_get::<Option<String>, _>("role")
                .map_err(|e| AppError::Database(format!("Failed to read ipaddress role: {}", e)))?,
            dns_name: row
                .try_get("dns_name")
                .map_err(|e| AppError::Database(format!("Failed to read IP dns_name: {}", e)))?,
            description: row
                .try_get("description")
                .map_err(|e| AppError::Database(format!("Failed to read IP description: {}", e)))?,
            assigned_object_id: row
                .try_get::<Option<Uuid>, _>("assigned_object_id")
                .map_err(|e| {
                    AppError::Database(format!(
                        "Failed to read ipaddress assigned_object_id: {}",
                        e
                    ))
                })?,
            assigned_object_type_id: row
                .try_get::<Option<Uuid>, _>("assigned_object_type_id")
                .map_err(|e| {
                    AppError::Database(format!(
                        "Failed to read ipaddress assigned_object_type_id: {}",
                        e
                    ))
                })?,
            tenant_id: row.try_get::<Option<Uuid>, _>("tenant_id").map_err(|e| {
                AppError::Database(format!("Failed to read ipaddress tenant_id: {}", e))
            })?,
            vrf_id: row.try_get::<Option<Uuid>, _>("vrf_id").map_err(|e| {
                AppError::Database(format!("Failed to read ipaddress vrf_id: {}", e))
            })?,
            interface_name: row
                .try_get::<Option<String>, _>("interface_name")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read ipaddress interface_name: {}", e))
                })?,
            tenant_name: row
                .try_get::<Option<String>, _>("tenant_name")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read ipaddress tenant_name: {}", e))
                })?,
            vrf_name: row.try_get::<Option<String>, _>("vrf_name").map_err(|e| {
                AppError::Database(format!("Failed to read ipaddress vrf_name: {}", e))
            })?,
        })
    }

    async fn resolve_assignment(
        connection: &mut sqlx::PgConnection,
        target: Option<&crate::inventory::domain::object_ref::ObjectRefInput>,
    ) -> Result<ResolvedIpAssignment, AppError> {
        use crate::inventory::domain::content_type::{IP_ASSIGNED_OBJECT_TYPES, by_token};
        let Some(target) = target else {
            return Ok(ResolvedIpAssignment::default());
        };
        if !IP_ASSIGNED_OBJECT_TYPES.contains(&target.object_type.as_str()) {
            return Err(AppError::Validation(
                "Unsupported IP assignment type".into(),
            ));
        }
        let def = by_token(&target.object_type)
            .ok_or_else(|| AppError::Validation("Unknown IP assignment type".into()))?;
        let type_id: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM inventory_content_type WHERE app_label = $1 AND model = $2",
        )
        .bind(def.app_label)
        .bind(def.model)
        .fetch_optional(&mut *connection)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
        let type_id = type_id
            .ok_or_else(|| AppError::Validation("IP assignment type is not seeded".into()))?;
        // Identifiers come exclusively from the closed-world content-type registry.
        let mut query = QueryBuilder::<Postgres>::new("SELECT id FROM ");
        query
            .push(def.table)
            .push(" WHERE id = ")
            .push_bind(target.object_id)
            .push(" FOR SHARE");
        let exists: Option<Uuid> = query
            .build_query_scalar()
            .fetch_optional(connection)
            .await
            .map_err(crate::errors::classify_sqlx_error_owned)?;
        if exists.is_none() {
            return Err(AppError::Validation(
                "IP assignment target does not exist".into(),
            ));
        }
        Ok(ResolvedIpAssignment {
            object_id: Some(target.object_id),
            content_type_id: Some(type_id),
        })
    }

    fn push_list_filters(builder: &mut QueryBuilder<Postgres>, filter: &IpAddressListFilter) {
        let has_filter = filter.search.is_some()
            || filter.parent_prefix.is_some()
            || filter.device_id.is_some()
            || filter.virtual_machine_id.is_some()
            || !filter.status.is_empty()
            || !filter.role.is_empty()
            || !filter.assigned_object_id.is_empty()
            || !filter.assigned_object_type_id.is_empty()
            || !filter.tenant_id.is_empty()
            || !filter.vrf_id.is_empty()
            || filter.visibility.is_some();
        if !has_filter {
            return;
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();

        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &ip_address_visibility_columns());
        }

        if let Some(search) = filter.search.clone() {
            where_state.and(builder);
            builder.push("(");
            builder.push("ip.address::text ILIKE ");
            builder.push_bind(search.clone());
            builder.push(" OR COALESCE(ip.dns_name, '') ILIKE ");
            builder.push_bind(search.clone());
            builder.push(" OR COALESCE(ip.description, '') ILIKE ");
            builder.push_bind(search.clone());
            builder.push(" OR COALESCE(iface.name, viface.name, '') ILIKE ");
            builder.push_bind(search.clone());
            builder.push(" OR COALESCE(t.name, '') ILIKE ");
            builder.push_bind(search.clone());
            builder.push(" OR COALESCE(v.name, '') ILIKE ");
            builder.push_bind(search);
            builder.push(")");
        }
        if let Some(parent_prefix) = filter.parent_prefix.clone() {
            where_state.and(builder);
            builder.push("ip.address <<= ");
            builder.push_bind(parent_prefix);
            builder.push("::cidr");
        }
        if let Some(device_id) = filter.device_id {
            where_state.and(builder);
            builder.push("iface.device_id = ");
            builder.push_bind(device_id);
        }
        if let Some(virtual_machine_id) = filter.virtual_machine_id {
            where_state.and(builder);
            builder.push("viface.virtual_machine_id = ");
            builder.push_bind(virtual_machine_id);
        }
        push_string_in(builder, &mut where_state, "ip.status", &filter.status);
        push_string_in(builder, &mut where_state, "ip.role", &filter.role);
        push_uuid_in(
            builder,
            &mut where_state,
            "ip.assigned_object_id",
            &filter.assigned_object_id,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            "ip.assigned_object_type_id",
            &filter.assigned_object_type_id,
        );
        push_uuid_in(builder, &mut where_state, "ip.tenant_id", &filter.tenant_id);
        push_uuid_in(builder, &mut where_state, "ip.vrf_id", &filter.vrf_id);
    }

    async fn count_list(&self, filter: &IpAddressListFilter) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(
            r#"
            SELECT COUNT(*)
            FROM ipam_ipaddress ip
            LEFT JOIN dcim_interface iface ON iface.id = ip.assigned_object_id
            LEFT JOIN virtualization_vminterface viface ON viface.id = ip.assigned_object_id
            LEFT JOIN tenancy_tenant t ON t.id = ip.tenant_id
            LEFT JOIN ipam_vrf v ON v.id = ip.vrf_id
            "#,
        );
        Self::push_list_filters(&mut builder, filter);
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count IP addresses: {}", e)))
    }
}

impl IpAddressRepository for SqlxIpAddressRepository {
    async fn get_by_id(&self, id: Uuid) -> Result<Option<IpAddressRecord>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT ip.id,
                   ip.address::text AS address,
                   ip.status,
                   ip.role,
                   ip.dns_name,
                   ip.description,
                   ip.assigned_object_id,
                   ip.assigned_object_type_id,
                   ip.tenant_id,
                   ip.vrf_id,
                   COALESCE(iface.name, viface.name) AS interface_name,
                   t.name AS tenant_name,
                   v.name AS vrf_name
            FROM ipam_ipaddress ip
            LEFT JOIN dcim_interface iface ON iface.id = ip.assigned_object_id
            LEFT JOIN virtualization_vminterface viface ON viface.id = ip.assigned_object_id
            LEFT JOIN tenancy_tenant t ON t.id = ip.tenant_id
            LEFT JOIN ipam_vrf v ON v.id = ip.vrf_id
            WHERE ip.id = $1
            "#,
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to load IP address: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list(
        &self,
        filter: IpAddressListFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<IpAddressRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::new(
            r#"
            SELECT ip.id,
                   ip.address::text AS address,
                   ip.status,
                   ip.role,
                   ip.dns_name,
                   ip.description,
                   ip.assigned_object_id,
                   ip.assigned_object_type_id,
                   ip.tenant_id,
                   ip.vrf_id,
                   COALESCE(iface.name, viface.name) AS interface_name,
                   t.name AS tenant_name,
                   v.name AS vrf_name,
                   COUNT(*) OVER() AS total_count
            FROM ipam_ipaddress ip
            LEFT JOIN dcim_interface iface ON iface.id = ip.assigned_object_id
            LEFT JOIN virtualization_vminterface viface ON viface.id = ip.assigned_object_id
            LEFT JOIN tenancy_tenant t ON t.id = ip.tenant_id
            LEFT JOIN ipam_vrf v ON v.id = ip.vrf_id
            "#,
        );
        Self::push_list_filters(&mut builder, &filter);
        push_order_by(
            &mut builder,
            IP_ADDRESS_COLUMNS,
            sort.as_ref(),
            "ip.address",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list IP addresses: {}", e)))?;

        let total = rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| {
                AppError::Database(format!("Failed to read IP address total_count: {}", e))
            })?
            .unwrap_or(0);
        let total = if rows.is_empty() {
            self.count_list(&filter).await?
        } else {
            total
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_ip: &NewIpAddress,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<IpAddressRecord, AppError> {
        let mut transaction = self.begin_ip_write().await?;
        let assignment =
            Self::resolve_assignment(&mut transaction, new_ip.assigned_object.as_ref()).await?;
        if let (Some(content_type_id), Some(object_id)) =
            (assignment.content_type_id, assignment.object_id)
        {
            authorize_ip_target(
                &mut transaction,
                authorize,
                Action::Update,
                content_type_id,
                object_id,
            )
            .await?;
        }
        if let Some(tenant_id) = new_ip.tenant_id {
            authorize_ip_ref_read(&mut transaction, authorize, "tenancy.tenant", tenant_id).await?;
        }
        if let Some(vrf_id) = new_ip.vrf_id {
            authorize_ip_ref_read(&mut transaction, authorize, "ipam.vrf", vrf_id).await?;
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_ip.id,
                ip_policy_attributes(new_ip.tenant_id, &new_ip.status),
            )
            .await?;

        let dns_name = new_ip.dns_name.clone().unwrap_or_default();
        let description = new_ip.description.clone().unwrap_or_default();
        sqlx::query(
            r#"
            INSERT INTO ipam_ipaddress (
                id,
                custom_field_data,
                address,
                status,
                dns_name,
                description,
                assigned_object_id,
                assigned_object_type_id,
                tenant_id,
                vrf_id,
                comments
            )
            VALUES ($1, '{}'::jsonb, $2::inet, $3, $4, $5, $6, $7, $8, $9, '')
            "#,
        )
        .bind(new_ip.id)
        .bind(&new_ip.address)
        .bind(&new_ip.status)
        .bind(&dns_name)
        .bind(&description)
        .bind(assignment.object_id)
        .bind(assignment.content_type_id)
        .bind(new_ip.tenant_id)
        .bind(new_ip.vrf_id)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create IP address: {}", e)))?;

        let record = load_ip_record_on(&mut transaction, new_ip.id)
            .await?
            .ok_or_else(|| AppError::Internal("Created IP address not found".into()))?;
        // The INSERT and reload can wait on triggers/FKs; re-derive every
        // decision before commit.
        if let (Some(content_type_id), Some(object_id)) =
            (assignment.content_type_id, assignment.object_id)
        {
            authorize_ip_target(
                &mut transaction,
                authorize,
                Action::Update,
                content_type_id,
                object_id,
            )
            .await?;
        }
        if let Some(tenant_id) = new_ip.tenant_id {
            authorize_ip_ref_read(&mut transaction, authorize, "tenancy.tenant", tenant_id).await?;
        }
        if let Some(vrf_id) = new_ip.vrf_id {
            authorize_ip_ref_read(&mut transaction, authorize, "ipam.vrf", vrf_id).await?;
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_ip.id,
                ip_policy_attributes(new_ip.tenant_id, &new_ip.status),
            )
            .await?;

        transaction.commit().await?;
        Ok(record)
    }

    /// Update an IP address after locking the fresh row and authorizing the
    /// persisted and effective object/association decisions.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateIpAddress,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<IpAddressRecord>, AppError> {
        let mut transaction = self.begin_ip_write().await?;
        let Some(preimage) = lock_ip_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        if (
            preimage.assigned_object_type_id,
            preimage.assigned_object_id,
        ) != changes.expected_assigned_object
        {
            return Err(AppError::Conflict(
                "IP assignment changed since authorization; retry the request".into(),
            ));
        }

        let effective_assignment = match &changes.assigned_object {
            Some(Some(target)) => Self::resolve_assignment(&mut transaction, Some(target)).await?,
            Some(None) => ResolvedIpAssignment::default(),
            None => ResolvedIpAssignment {
                object_id: preimage.assigned_object_id,
                content_type_id: preimage.assigned_object_type_id,
            },
        };
        let effective_tenant =
            Self::apply_nullable_uuid_update(changes.tenant_id, preimage.tenant_id);
        let effective_vrf = Self::apply_nullable_uuid_update(changes.vrf_id, preimage.vrf_id);
        let effective_status = changes
            .status
            .clone()
            .unwrap_or_else(|| preimage.status.clone());

        if let (Some(content_type_id), Some(object_id)) = (
            preimage.assigned_object_type_id,
            preimage.assigned_object_id,
        ) {
            authorize_ip_target(
                &mut transaction,
                authorize,
                Action::Update,
                content_type_id,
                object_id,
            )
            .await?;
        }
        if let (Some(content_type_id), Some(object_id)) = (
            effective_assignment.content_type_id,
            effective_assignment.object_id,
        ) {
            authorize_ip_target(
                &mut transaction,
                authorize,
                Action::Update,
                content_type_id,
                object_id,
            )
            .await?;
        }
        if effective_tenant != preimage.tenant_id
            && let Some(tenant_id) = effective_tenant
        {
            authorize_ip_ref_read(&mut transaction, authorize, "tenancy.tenant", tenant_id).await?;
        }
        if effective_vrf != preimage.vrf_id
            && let Some(vrf_id) = effective_vrf
        {
            authorize_ip_ref_read(&mut transaction, authorize, "ipam.vrf", vrf_id).await?;
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                ip_policy_attributes(preimage.tenant_id, &preimage.status),
            )
            .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                ip_policy_attributes(effective_tenant, &effective_status),
            )
            .await?;

        let effective_address = changes
            .address
            .clone()
            .unwrap_or_else(|| preimage.address.clone());
        let effective_dns = changes
            .dns_name
            .clone()
            .unwrap_or_else(|| preimage.dns_name.clone());
        let effective_description = changes
            .description
            .clone()
            .unwrap_or_else(|| preimage.description.clone());

        let result = sqlx::query(
            r#"
            UPDATE ipam_ipaddress
            SET address = $2::inet,
                status = $3,
                dns_name = $4,
                description = $5,
                assigned_object_id = $6,
                assigned_object_type_id = $7,
                tenant_id = $8,
                vrf_id = $9
            WHERE id = $1
                AND assigned_object_type_id IS NOT DISTINCT FROM $10::uuid
                AND assigned_object_id IS NOT DISTINCT FROM $11::uuid
            "#,
        )
        .bind(id)
        .bind(&effective_address)
        .bind(&effective_status)
        .bind(&effective_dns)
        .bind(&effective_description)
        .bind(effective_assignment.object_id)
        .bind(effective_assignment.content_type_id)
        .bind(effective_tenant)
        .bind(effective_vrf)
        .bind(changes.expected_assigned_object.0)
        .bind(changes.expected_assigned_object.1)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update IP address: {}", e)))?;
        if result.rows_affected() != 1 {
            return Err(AppError::Conflict(
                "IP assignment changed since authorization; retry the request".into(),
            ));
        }

        let record = load_ip_record_on(&mut transaction, id).await?;
        // Final current-authority pass after the UPDATE and reload waits.
        if let (Some(content_type_id), Some(object_id)) = (
            preimage.assigned_object_type_id,
            preimage.assigned_object_id,
        ) {
            authorize_ip_target(
                &mut transaction,
                authorize,
                Action::Update,
                content_type_id,
                object_id,
            )
            .await?;
        }
        if let (Some(content_type_id), Some(object_id)) = (
            effective_assignment.content_type_id,
            effective_assignment.object_id,
        ) {
            authorize_ip_target(
                &mut transaction,
                authorize,
                Action::Update,
                content_type_id,
                object_id,
            )
            .await?;
        }
        if effective_tenant != preimage.tenant_id
            && let Some(tenant_id) = effective_tenant
        {
            authorize_ip_ref_read(&mut transaction, authorize, "tenancy.tenant", tenant_id).await?;
        }
        if effective_vrf != preimage.vrf_id
            && let Some(vrf_id) = effective_vrf
        {
            authorize_ip_ref_read(&mut transaction, authorize, "ipam.vrf", vrf_id).await?;
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                ip_policy_attributes(preimage.tenant_id, &preimage.status),
            )
            .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                ip_policy_attributes(effective_tenant, &effective_status),
            )
            .await?;

        transaction.commit().await?;
        Ok(record)
    }

    /// Delete an IP address after authorizing the locked row, with a late
    /// recheck after the guarded delete's cascade waits.
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_ip_write().await?;
        let Some(preimage) = lock_ip_preimage(&mut transaction, id).await? else {
            return Err(AppError::NotFound("IP address not found".into()));
        };
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                ip_policy_attributes(preimage.tenant_id, &preimage.status),
            )
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "ipam_ipaddress",
            id,
        )
        .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                ip_policy_attributes(preimage.tenant_id, &preimage.status),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

/// Ensure the input contains a CIDR prefix. Bare addresses get `/32` for
/// IPv4 and `/128` for IPv6 (canonical host form used throughout NetBox).
pub fn normalize_cidr(input: &str) -> Result<String, AppError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(AppError::Validation("address is required".to_string()));
    }

    if let Some((ip_str, prefix)) = trimmed.split_once('/') {
        let ip = IpAddr::from_str(ip_str.trim())
            .map_err(|e| AppError::Validation(format!("Invalid IP address: {}", e)))?;
        let prefix = prefix.trim();
        if prefix.is_empty() {
            return Err(AppError::Validation("CIDR prefix is required".to_string()));
        }
        let prefix_length = prefix
            .parse::<u8>()
            .map_err(|e| AppError::Validation(format!("Invalid CIDR prefix: {}", e)))?;
        let max_prefix_length = if ip.is_ipv4() { 32 } else { 128 };
        if prefix_length > max_prefix_length {
            return Err(AppError::Validation(format!(
                "Invalid CIDR prefix: expected 0..={} for IPv{}",
                max_prefix_length,
                if ip.is_ipv4() { 4 } else { 6 }
            )));
        }
        return Ok(format!("{}/{}", ip, prefix_length));
    }

    let ip = IpAddr::from_str(trimmed)
        .map_err(|e| AppError::Validation(format!("Invalid IP address: {}", e)))?;
    let prefix = if ip.is_ipv4() { 32 } else { 128 };
    Ok(format!("{}/{}", ip, prefix))
}

#[cfg(test)]
mod tests {
    use super::{SqlxIpAddressRepository, normalize_cidr};
    use uuid::Uuid;

    #[test]
    fn nullable_uuid_update_preserves_current_when_field_is_omitted() {
        let current = Some(Uuid::now_v7());
        assert_eq!(
            SqlxIpAddressRepository::apply_nullable_uuid_update(None, current),
            current
        );
    }

    #[test]
    fn nullable_uuid_update_clears_current_when_null_is_explicit() {
        let current = Some(Uuid::now_v7());
        assert_eq!(
            SqlxIpAddressRepository::apply_nullable_uuid_update(Some(None), current),
            None
        );
    }

    #[test]
    fn nullable_uuid_update_overrides_current_when_new_value_is_present() {
        let current = Some(Uuid::now_v7());
        let replacement = Uuid::now_v7();
        assert_eq!(
            SqlxIpAddressRepository::apply_nullable_uuid_update(Some(Some(replacement)), current),
            Some(replacement)
        );
    }

    #[test]
    fn normalize_cidr_rejects_prefix_lengths_outside_ip_family() {
        assert!(normalize_cidr("10.0.0.0/33").is_err());
        assert!(normalize_cidr("2001:db8::/129").is_err());
    }

    #[test]
    fn normalize_cidr_keeps_valid_network_prefixes() {
        assert_eq!(normalize_cidr("10.0.0.0/24").unwrap(), "10.0.0.0/24");
        assert_eq!(normalize_cidr("2001:db8::/64").unwrap(), "2001:db8::/64");
    }
}
