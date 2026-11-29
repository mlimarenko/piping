use std::net::IpAddr;
use std::str::FromStr;

use serde_json::{Value, json};
use sqlx::{PgConnection, Postgres, Row, Transaction};
use uuid::Uuid;

use crate::access_control::domain::Action;
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::content_type_lookup::lookup_content_type_id_tx;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IpFamily {
    V4,
    V6,
}

#[derive(Clone)]
pub struct IpamService;

/// Result of the in-transaction primary-IP step.
///
/// Carries the assigned primary IP id plus the exact inventory rows this step
/// created (management interface and/or IP address). The host writer
/// revalidates those CREATE decisions on the same connection after every later
/// wait, right before commit, because interface/IP CREATE can be revoked while
/// the rows already exist in the uncommitted transaction.
#[derive(Debug, Clone, Default)]
pub(crate) struct PrimaryIpMutationReceipt {
    primary_ip_id: Option<Uuid>,
    created: Vec<CreatedInventoryRow>,
}

#[derive(Debug, Clone)]
struct CreatedInventoryRow {
    id: Uuid,
    attributes: Value,
}

impl PrimaryIpMutationReceipt {
    #[must_use]
    pub(crate) fn primary_ip_id(&self) -> Option<Uuid> {
        self.primary_ip_id
    }

    fn record_created(&mut self, id: Uuid, attributes: Value) {
        self.created.push(CreatedInventoryRow { id, attributes });
    }

    /// Re-authorize every row this step created, using current authority on the
    /// writer's locked connection.
    pub(crate) async fn authorize_created_rows_on(
        &self,
        connection: &mut PgConnection,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        for created in &self.created {
            authorize
                .authorize(
                    &mut *connection,
                    Action::Create,
                    created.id,
                    created.attributes.clone(),
                )
                .await?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PrimaryIpHostKind {
    Device,
    VirtualMachine,
}

impl IpamService {
    /// Bind an IP already assigned to a persisted interface as its host's primary
    /// pointer. The existing host is Update-authorized on the caller's locked
    /// connection; a host created in the same run may explicitly skip that Update
    /// because its CREATE already authorized the row.
    pub(crate) async fn bind_existing_assigned_primary_on_transaction(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        host_kind: PrimaryIpHostKind,
        interface_id: Uuid,
        ip_id: Uuid,
        address: &str,
        authorize: &mut dyn InventoryMutationAuthorizer,
        require_host_update: bool,
    ) -> Result<Option<Value>, AppError> {
        let (interface_token, owner_column, host_table) = match host_kind {
            PrimaryIpHostKind::Device => ("dcim.interface", "device_id", "dcim_device"),
            PrimaryIpHostKind::VirtualMachine => (
                "virtualization.vminterface",
                "virtual_machine_id",
                "virtualization_virtualmachine",
            ),
        };
        let content_type_id: Uuid = sqlx::query_scalar(
            "SELECT id FROM inventory_content_type WHERE app_label=$1 AND model=$2",
        )
        .bind(interface_token.split('.').next().unwrap_or_default())
        .bind(interface_token.split('.').nth(1).unwrap_or_default())
        .fetch_one(&mut **transaction)
        .await?;
        let ip_target: Option<(Option<Uuid>, Option<Uuid>, String)> = sqlx::query_as(
            "SELECT assigned_object_id, assigned_object_type_id, address::text FROM ipam_ipaddress WHERE id=$1",
        )
        .bind(ip_id)
        .fetch_optional(&mut **transaction)
        .await?;
        let Some((Some(assigned_id), Some(assigned_type), persisted_address)) = ip_target else {
            return Err(AppError::Validation(
                "IP address is not assigned to the interface".into(),
            ));
        };
        if assigned_id != interface_id || assigned_type != content_type_id {
            return Err(AppError::Validation(
                "IP address is not assigned to the interface".into(),
            ));
        }
        if persisted_address.contains(':') != address.contains(':') {
            return Err(AppError::Validation(
                "IP address family does not match the assignment".into(),
            ));
        }
        let query = format!(
            "SELECT {owner_column} FROM {} WHERE id=$1",
            interface_token_table(host_kind)
        );
        let owner: Option<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(query))
            .bind(interface_id)
            .fetch_optional(&mut **transaction)
            .await?;
        let Some(host_id) = owner else {
            return Err(AppError::Validation(
                "IP assignment interface owner does not exist".into(),
            ));
        };
        let preimage = load_host_primary_attributes(transaction, host_kind, host_id).await?;
        if require_host_update {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Update,
                    host_id,
                    preimage.clone(),
                )
                .await?;
        }
        let column = if persisted_address.contains(':') {
            "primary_ip6_id"
        } else {
            "primary_ip4_id"
        };
        let sql = format!("UPDATE {host_table} SET {column}=$2 WHERE id=$1");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(host_id)
            .bind(ip_id)
            .execute(&mut **transaction)
            .await?;
        if require_host_update {
            let postimage = load_host_primary_attributes(transaction, host_kind, host_id).await?;
            authorize
                .authorize(transaction.as_mut(), Action::Update, host_id, postimage)
                .await?;
            Ok(Some(preimage))
        } else {
            Ok(None)
        }
    }
}

fn interface_token_table(kind: PrimaryIpHostKind) -> &'static str {
    match kind {
        PrimaryIpHostKind::Device => "dcim_interface",
        PrimaryIpHostKind::VirtualMachine => "virtualization_vminterface",
    }
}

async fn load_host_primary_attributes(
    transaction: &mut Transaction<'_, Postgres>,
    kind: PrimaryIpHostKind,
    host_id: Uuid,
) -> Result<Value, AppError> {
    match kind {
        PrimaryIpHostKind::Device => {
            let (site_id, role_id, tenant_id, status): (Uuid, Uuid, Option<Uuid>, String) =
                sqlx::query_as(
                    "SELECT site_id, role_id, tenant_id, status FROM dcim_device WHERE id=$1",
                )
                .bind(host_id)
                .fetch_one(&mut **transaction)
                .await?;
            Ok(json!({
                "object_type": "dcim.device",
                "site_id": site_id.to_string(),
                "role_id": role_id.to_string(),
                "tenant_id": tenant_id.map(|id| id.to_string()),
                "status": status,
            }))
        }
        PrimaryIpHostKind::VirtualMachine => {
            let (site_id, role_id, tenant_id, status): (
                Option<Uuid>,
                Option<Uuid>,
                Option<Uuid>,
                String,
            ) = sqlx::query_as(
                "SELECT site_id, role_id, tenant_id, status FROM virtualization_virtualmachine WHERE id=$1",
            )
            .bind(host_id)
            .fetch_one(&mut **transaction)
            .await?;
            Ok(json!({
                "object_type": "virtualization.virtualmachine",
                "site_id": site_id.map(|id| id.to_string()),
                "role_id": role_id.map(|id| id.to_string()),
                "tenant_id": tenant_id.map(|id| id.to_string()),
                "status": status,
            }))
        }
    }
}

impl IpamService {
    /// Assign or clear the device's primary IP inside the host writer's own
    /// transaction.
    ///
    /// The host row must already be written in this transaction: the management
    /// interface and IP rows are bound to it and any refusal rolls the whole host
    /// mutation back. Authorization is object-level for every created or
    /// mutated row, so host CREATE/UPDATE never implies IP or interface
    /// authority.
    pub(crate) async fn set_primary_ip_for_device_in_transaction(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        device_id: Uuid,
        tenant_id: Option<Uuid>,
        address: Option<&str>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<PrimaryIpMutationReceipt, AppError> {
        let Some((normalized, family)) = normalize_ip_address(address) else {
            clear_device_primary_ips_in_transaction(transaction, device_id).await?;
            return Ok(PrimaryIpMutationReceipt::default());
        };

        let mut receipt = PrimaryIpMutationReceipt::default();
        let (interface_id, interface_created) =
            ensure_device_interface_in_transaction(transaction, device_id, authorize).await?;
        if interface_created {
            receipt.record_created(interface_id, json!({"object_type": "dcim.interface"}));
        }
        let content_type_id = lookup_content_type(transaction, "dcim", "interface").await?;
        let (ip_id, ip_created) = ensure_ip_address_in_transaction(
            transaction,
            &normalized,
            tenant_id,
            content_type_id,
            interface_id,
            authorize,
        )
        .await?;
        if ip_created {
            receipt.record_created(ip_id, ip_policy_attributes(tenant_id, "active"));
        }

        match family {
            IpFamily::V4 => {
                sqlx::query("UPDATE dcim_device SET primary_ip4_id = $2 WHERE id = $1")
                    .bind(device_id)
                    .bind(ip_id)
                    .execute(&mut **transaction)
                    .await
                    .map_err(|e| {
                        AppError::Database(format!("Failed to update device IP: {}", e))
                    })?;
            }
            IpFamily::V6 => {
                sqlx::query("UPDATE dcim_device SET primary_ip6_id = $2 WHERE id = $1")
                    .bind(device_id)
                    .bind(ip_id)
                    .execute(&mut **transaction)
                    .await
                    .map_err(|e| {
                        AppError::Database(format!("Failed to update device IP: {}", e))
                    })?;
            }
        }

        receipt.primary_ip_id = Some(ip_id);
        Ok(receipt)
    }

    /// Virtual-machine counterpart of
    /// [`Self::set_primary_ip_for_device_in_transaction`].
    pub(crate) async fn set_primary_ip_for_vm_in_transaction(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        vm_id: Uuid,
        tenant_id: Option<Uuid>,
        address: Option<&str>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<PrimaryIpMutationReceipt, AppError> {
        let Some((normalized, family)) = normalize_ip_address(address) else {
            clear_vm_primary_ips_in_transaction(transaction, vm_id).await?;
            return Ok(PrimaryIpMutationReceipt::default());
        };

        let mut receipt = PrimaryIpMutationReceipt::default();
        let (interface_id, interface_created) =
            ensure_vm_interface_in_transaction(transaction, vm_id, authorize).await?;
        if interface_created {
            receipt.record_created(
                interface_id,
                json!({"object_type": "virtualization.vminterface"}),
            );
        }
        let content_type_id =
            lookup_content_type(transaction, "virtualization", "vminterface").await?;
        let (ip_id, ip_created) = ensure_ip_address_in_transaction(
            transaction,
            &normalized,
            tenant_id,
            content_type_id,
            interface_id,
            authorize,
        )
        .await?;
        if ip_created {
            receipt.record_created(ip_id, ip_policy_attributes(tenant_id, "active"));
        }

        match family {
            IpFamily::V4 => {
                sqlx::query(
                    "UPDATE virtualization_virtualmachine SET primary_ip4_id = $2 WHERE id = $1",
                )
                .bind(vm_id)
                .bind(ip_id)
                .execute(&mut **transaction)
                .await
                .map_err(|e| AppError::Database(format!("Failed to update VM IP: {}", e)))?;
            }
            IpFamily::V6 => {
                sqlx::query(
                    "UPDATE virtualization_virtualmachine SET primary_ip6_id = $2 WHERE id = $1",
                )
                .bind(vm_id)
                .bind(ip_id)
                .execute(&mut **transaction)
                .await
                .map_err(|e| AppError::Database(format!("Failed to update VM IP: {}", e)))?;
            }
        }

        receipt.primary_ip_id = Some(ip_id);
        Ok(receipt)
    }
}

/// The `ipam.ipaddress` policy projection: the registry-declared keys plus the
/// canonical discriminator. Never a full row JSON, which carries custom-field
/// data.
fn ip_policy_attributes(tenant_id: Option<Uuid>, status: &str) -> Value {
    json!({
        "object_type": "ipam.ipaddress",
        "tenant_id": tenant_id.map(|id| id.to_string()),
        "status": status,
    })
}

async fn clear_device_primary_ips_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    device_id: Uuid,
) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE dcim_device SET primary_ip4_id = NULL, primary_ip6_id = NULL WHERE id = $1",
    )
    .bind(device_id)
    .execute(&mut **transaction)
    .await
    .map_err(|e| AppError::Database(format!("Failed to clear device IPs: {}", e)))?;
    Ok(())
}

async fn clear_vm_primary_ips_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    vm_id: Uuid,
) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE virtualization_virtualmachine SET primary_ip4_id = NULL, primary_ip6_id = NULL WHERE id = $1",
    )
    .bind(vm_id)
    .execute(&mut **transaction)
    .await
    .map_err(|e| AppError::Database(format!("Failed to clear VM IPs: {}", e)))?;
    Ok(())
}

fn normalize_ip_address(address: Option<&str>) -> Option<(String, IpFamily)> {
    let address = address?.trim();
    if address.is_empty() {
        return None;
    }

    if let Some((ip_str, prefix)) = address.split_once('/') {
        let ip = IpAddr::from_str(ip_str).ok()?;
        let family = if ip.is_ipv4() {
            IpFamily::V4
        } else {
            IpFamily::V6
        };
        return Some((format!("{}/{}", ip, prefix), family));
    }

    let ip = IpAddr::from_str(address).ok()?;
    let family = if ip.is_ipv4() {
        IpFamily::V4
    } else {
        IpFamily::V6
    };
    let prefix = if ip.is_ipv4() { 32 } else { 128 };
    Some((format!("{}/{}", ip, prefix), family))
}

pub fn display_ip_address(address: &str) -> String {
    address.split('/').next().unwrap_or(address).to_string()
}

/// Resolve a content type by `(app_label, model)`. Pure SELECT against the
/// registry-seeded `inventory_content_type` table — zero-legacy, no write-time
/// INSERT. The only callers below use `dcim.interface` / `virtualization.vminterface`,
/// both seeded by the `seed_content_types` migration, so this always resolves.
async fn lookup_content_type(
    tx: &mut Transaction<'_, Postgres>,
    app_label: &str,
    model: &str,
) -> Result<Uuid, AppError> {
    lookup_content_type_id_tx(tx, app_label, model)
        .await?
        .ok_or_else(|| {
            AppError::Validation(format!(
                "Unknown content type {:?}: not a seeded inventory content type",
                content_type::token(app_label, model)
            ))
        })
}

async fn ensure_device_interface_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    device_id: Uuid,
    authorize: &mut dyn InventoryMutationAuthorizer,
) -> Result<(Uuid, bool), AppError> {
    if let Some(row) =
        sqlx::query("SELECT id FROM dcim_interface WHERE device_id = $1 ORDER BY name LIMIT 1")
            .bind(device_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load device interface: {}", e)))?
    {
        return row
            .try_get("id")
            .map(|id| (id, false))
            .map_err(|e| AppError::Database(format!("Failed to read interface id: {}", e)));
    }

    let id = Uuid::now_v7();
    authorize
        .authorize(
            transaction.as_mut(),
            Action::Create,
            id,
            json!({"object_type": "dcim.interface"}),
        )
        .await?;
    let name = "mgmt0";
    sqlx::query(
        r#"
        INSERT INTO dcim_interface (
            id,
            custom_field_data,
            name,
            label,
            description,
            mark_connected,
            enabled,
            _name,
            type,
            mgmt_only,
            device_id
        )
        VALUES ($1, '{}'::jsonb, $2, $2, '', false, true, $2, 'virtual', true, $3)
        "#,
    )
    .bind(id)
    .bind(name)
    .bind(device_id)
    .execute(&mut **transaction)
    .await
    .map_err(|e| AppError::Database(format!("Failed to insert device interface: {}", e)))?;
    Ok((id, true))
}

async fn ensure_vm_interface_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    vm_id: Uuid,
    authorize: &mut dyn InventoryMutationAuthorizer,
) -> Result<(Uuid, bool), AppError> {
    if let Some(row) = sqlx::query(
        "SELECT id FROM virtualization_vminterface WHERE virtual_machine_id = $1 ORDER BY name LIMIT 1",
    )
    .bind(vm_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(|e| AppError::Database(format!("Failed to load VM interface: {}", e)))?
    {
        return row
            .try_get("id")
            .map(|id| (id, false))
            .map_err(|e| AppError::Database(format!("Failed to read VM interface id: {}", e)));
    }

    let id = Uuid::now_v7();
    authorize
        .authorize(
            transaction.as_mut(),
            Action::Create,
            id,
            json!({"object_type": "virtualization.vminterface"}),
        )
        .await?;
    let name = "mgmt0";
    sqlx::query(
        r#"
        INSERT INTO virtualization_vminterface (
            id,
            custom_field_data,
            enabled,
            name,
            _name,
            description,
            virtual_machine_id
        )
        VALUES ($1, '{}'::jsonb, true, $2, $2, '', $3)
        "#,
    )
    .bind(id)
    .bind(name)
    .bind(vm_id)
    .execute(&mut **transaction)
    .await
    .map_err(|e| AppError::Database(format!("Failed to insert VM interface: {}", e)))?;
    Ok((id, true))
}

/// Bind an IP address to the host interface inside the host transaction.
///
/// This preserves the accepted PIP367/PIP637 assignment semantics: an address
/// row already assigned to this exact object is reused without mutation; any
/// other row stays with its owner and a new row is created. New rows require
/// canonical CREATE authority. The canonical IP mutation API, not this helper,
/// owns address reassignment.
async fn ensure_ip_address_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    address: &str,
    tenant_id: Option<Uuid>,
    assigned_object_type_id: Uuid,
    assigned_object_id: Uuid,
    authorize: &mut dyn InventoryMutationAuthorizer,
) -> Result<(Uuid, bool), AppError> {
    // Prior PIP367/PIP637 primary-IP semantics: only an address already assigned
    // to this exact object is reused. A row assigned to another object is never
    // detached or reassigned here; the canonical IP mutation API owns that.
    let existing: Option<(Uuid, Option<Uuid>, String)> = sqlx::query_as(
        r#"
        SELECT id, tenant_id, status
        FROM ipam_ipaddress
        WHERE address = $1::inet
          AND assigned_object_type_id = $2
          AND assigned_object_id = $3
        LIMIT 1
        "#,
    )
    .bind(address)
    .bind(assigned_object_type_id)
    .bind(assigned_object_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(|e| AppError::Database(format!("Failed to load IP address: {}", e)))?;
    if let Some((id, _tenant_id, _status)) = existing {
        return Ok((id, false));
    }

    let id = Uuid::now_v7();
    authorize
        .authorize(
            transaction.as_mut(),
            Action::Create,
            id,
            ip_policy_attributes(tenant_id, "active"),
        )
        .await?;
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
            comments
        )
        VALUES ($1, '{}'::jsonb, $2::inet, 'active', '', '', $3, $4, $5, '')
        "#,
    )
    .bind(id)
    .bind(address)
    .bind(assigned_object_id)
    .bind(assigned_object_type_id)
    .bind(tenant_id)
    .execute(&mut **transaction)
    .await
    .map_err(|e| AppError::Database(format!("Failed to insert IP address: {}", e)))?;
    Ok((id, true))
}
