//! Bulk resource repository — canonical SQL surface for cross-table bulk
//! operations on inventory resources (delete / set status / assign FK columns).
//!
//! The repo owns the table-and-column whitelist because routing from
//! `entity_type` to a physical table is a SQL concern; validation of unknown
//! entity_types is surfaced via `AppError::Validation`.

use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use crate::access_control::domain::Action;
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type::{self, ContentTypeDef};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkColumn {
    Status,
    TenantId,
    RoleId,
    SiteId,
    ClusterId,
    DeviceTypeId,
}

impl BulkColumn {
    fn attribute_key(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::TenantId => "tenant_id",
            Self::RoleId => "role_id",
            Self::SiteId => "site_id",
            Self::ClusterId => "cluster_id",
            Self::DeviceTypeId => "device_type_id",
        }
    }

    fn reference_type(self) -> Option<&'static str> {
        match self {
            Self::Status => None,
            Self::TenantId => Some("tenancy.tenant"),
            Self::RoleId => Some("dcim.devicerole"),
            Self::SiteId => Some("dcim.site"),
            Self::ClusterId => Some("virtualization.cluster"),
            Self::DeviceTypeId => Some("dcim.devicetype"),
        }
    }

    fn op_label(self) -> &'static str {
        match self {
            BulkColumn::Status => "set_status",
            BulkColumn::TenantId => "assign_tenant",
            BulkColumn::RoleId => "set_role",
            BulkColumn::SiteId => "set_site",
            BulkColumn::ClusterId => "set_cluster",
            BulkColumn::DeviceTypeId => "set_device_type",
        }
    }
}

pub trait BulkResourceRepository: Send + Sync {
    fn delete_by_id<'a>(
        &'a self,
        entity_type: &'a str,
        id: Uuid,
        authorizer: &'a mut dyn InventoryMutationAuthorizer,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), AppError>> + Send + 'a>>;

    fn update_text_column<'a>(
        &'a self,
        entity_type: &'a str,
        column: BulkColumn,
        id: Uuid,
        value: Option<&'a str>,
        authorizer: &'a mut dyn InventoryMutationAuthorizer,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), AppError>> + Send + 'a>>;

    fn update_uuid_column<'a>(
        &'a self,
        entity_type: &'a str,
        column: BulkColumn,
        id: Uuid,
        value: Option<Uuid>,
        authorizer: &'a mut dyn InventoryMutationAuthorizer,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), AppError>> + Send + 'a>>;
}

#[derive(Clone)]
pub struct SqlxBulkResourceRepository {
    pool: PgPool,
}

struct LockedBulkObject {
    attributes: Value,
    previous_value: Value,
}

impl SqlxBulkResourceRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn table_for_delete(entity_type: &str) -> Result<&'static str, AppError> {
        match entity_type {
            "owners" => Ok("users_owner"),
            "owner_groups" => Ok("users_ownergroup"),
            "tenant_groups" => Ok("tenancy_tenantgroup"),
            "tenants" => Ok("tenancy_tenant"),
            "regions" => Ok("dcim_region"),
            "site_groups" => Ok("dcim_sitegroup"),
            "wireless_lan_groups" => Ok("wireless_wirelesslangroup"),
            "wireless_lans" => Ok("wireless_wirelesslan"),
            "wireless_links" => Ok("wireless_wirelesslink"),
            "sites" => Ok("dcim_site"),
            "cluster_types" => Ok("virtualization_clustertype"),
            "cluster_groups" => Ok("virtualization_clustergroup"),
            "clusters" => Ok("virtualization_cluster"),
            "manufacturers" => Ok("dcim_manufacturer"),
            "device_types" => Ok("dcim_devicetype"),
            "device_roles" => Ok("dcim_devicerole"),
            "devices" => Ok("dcim_device"),
            "virtual_machines" => Ok("virtualization_virtualmachine"),
            other => Err(AppError::Validation(format!(
                "Delete is not supported for entity_type: {other}"
            ))),
        }
    }

    fn statement_for_column(
        entity_type: &str,
        column: BulkColumn,
    ) -> Result<&'static str, AppError> {
        let statement = match (entity_type, column) {
            ("sites", BulkColumn::Status) => "UPDATE dcim_site SET status = $2 WHERE id = $1",
            ("devices", BulkColumn::Status) => "UPDATE dcim_device SET status = $2 WHERE id = $1",
            ("virtual_machines", BulkColumn::Status) => {
                "UPDATE virtualization_virtualmachine SET status = $2 WHERE id = $1"
            }

            ("sites", BulkColumn::TenantId) => "UPDATE dcim_site SET tenant_id = $2 WHERE id = $1",
            ("devices", BulkColumn::TenantId) => {
                "UPDATE dcim_device SET tenant_id = $2 WHERE id = $1"
            }
            ("virtual_machines", BulkColumn::TenantId) => {
                "UPDATE virtualization_virtualmachine SET tenant_id = $2 WHERE id = $1"
            }

            ("devices", BulkColumn::RoleId) => "UPDATE dcim_device SET role_id = $2 WHERE id = $1",
            ("virtual_machines", BulkColumn::RoleId) => {
                "UPDATE virtualization_virtualmachine SET role_id = $2 WHERE id = $1"
            }

            ("devices", BulkColumn::SiteId) => "UPDATE dcim_device SET site_id = $2 WHERE id = $1",
            ("virtual_machines", BulkColumn::SiteId) => {
                "UPDATE virtualization_virtualmachine SET site_id = $2 WHERE id = $1"
            }

            ("virtual_machines", BulkColumn::ClusterId) => {
                "UPDATE virtualization_virtualmachine SET cluster_id = $2 WHERE id = $1"
            }
            ("devices", BulkColumn::DeviceTypeId) => {
                "UPDATE dcim_device SET device_type_id = $2 WHERE id = $1"
            }

            (other, col) => {
                return Err(AppError::Validation(format!(
                    "{} is not supported for entity_type: {}",
                    col.op_label(),
                    other
                )));
            }
        };
        Ok(statement)
    }

    async fn begin_mutation(&self) -> Result<sqlx::Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::write_transaction::begin(&self.pool).await?;
        // Bulk FK changes and deletes can touch hardware parents. Acquire the
        // same graph/catalog locks as native writers before any object row.
        super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    fn definition_for_table(table: &str) -> Result<&'static ContentTypeDef, AppError> {
        content_type::CONTENT_TYPES
            .iter()
            .find(|definition| definition.table == table)
            .ok_or_else(|| AppError::Internal("Bulk inventory type is not registered".into()))
    }

    async fn locked_object(
        connection: &mut sqlx::PgConnection,
        definition: &ContentTypeDef,
        id: Uuid,
        column: Option<BulkColumn>,
        reference: bool,
    ) -> Result<LockedBulkObject, AppError> {
        let token = definition.token();
        let keys = content_type::inventory_type_attribute_keys(&token).unwrap_or_default();
        let mut query = QueryBuilder::<Postgres>::new("SELECT jsonb_build_object('object_type', ");
        query.push_bind(token).push("::text");
        for key in keys {
            query
                .push(", ")
                .push_bind((*key).to_owned())
                .push("::text, t.")
                .push(*key);
        }
        query.push(") AS attributes, ");
        match column {
            Some(column) => {
                query
                    .push("to_jsonb(t.")
                    .push(column.attribute_key())
                    .push(")");
            }
            None => {
                query.push("NULL::jsonb");
            }
        }
        query
            .push(" AS previous_value FROM ")
            .push(definition.table)
            .push(" t WHERE t.id = ")
            .push_bind(id)
            .push(if reference {
                " FOR SHARE"
            } else {
                " FOR UPDATE"
            });
        let row = query
            .build()
            .fetch_optional(connection)
            .await?
            .ok_or_else(|| AppError::NotFound("Resource not found".into()))?;
        Ok(LockedBulkObject {
            attributes: row.try_get("attributes")?,
            previous_value: row
                .try_get::<Option<Value>, _>("previous_value")?
                .unwrap_or(Value::Null),
        })
    }

    fn postimage(attributes: &Value, column: BulkColumn, value: Value) -> Value {
        let mut attributes = attributes.clone();
        if let Some(projected) = attributes.as_object_mut() {
            if projected.contains_key(column.attribute_key()) {
                projected.insert(column.attribute_key().into(), value);
            }
        }
        attributes
    }
}

impl BulkResourceRepository for SqlxBulkResourceRepository {
    fn delete_by_id<'a>(
        &'a self,
        entity_type: &'a str,
        id: Uuid,
        authorizer: &'a mut dyn InventoryMutationAuthorizer,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), AppError>> + Send + 'a>> {
        Box::pin(async move {
            let table = Self::table_for_delete(entity_type)?;
            let definition = Self::definition_for_table(table)?;
            let mut transaction = self.begin_mutation().await?;
            let object = Self::locked_object(&mut transaction, definition, id, None, false).await?;
            authorizer
                .authorize(
                    &mut transaction,
                    Action::Delete,
                    id,
                    object.attributes.clone(),
                )
                .await?;
            let affected = super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                table,
                id,
            )
            .await?;
            if affected == 0 {
                return Err(AppError::NotFound("Resource not found".to_string()));
            }
            // Cascade/secret locks can wait after the first decision. A revoke
            // during that wait must roll back the deletion and its consumers.
            authorizer
                .authorize(&mut transaction, Action::Delete, id, object.attributes)
                .await?;
            transaction.commit().await?;
            Ok(())
        })
    }

    fn update_text_column<'a>(
        &'a self,
        entity_type: &'a str,
        column: BulkColumn,
        id: Uuid,
        value: Option<&'a str>,
        authorizer: &'a mut dyn InventoryMutationAuthorizer,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), AppError>> + Send + 'a>> {
        Box::pin(async move {
            let statement = Self::statement_for_column(entity_type, column)?;
            let op = column.op_label();
            let definition = Self::definition_for_table(Self::table_for_delete(entity_type)?)?;
            let mut transaction = self.begin_mutation().await?;
            let object =
                Self::locked_object(&mut transaction, definition, id, Some(column), false).await?;
            authorizer
                .authorize(
                    &mut transaction,
                    Action::Update,
                    id,
                    object.attributes.clone(),
                )
                .await?;
            let postimage = Self::postimage(
                &object.attributes,
                column,
                value.map(|value| json!(value)).unwrap_or(Value::Null),
            );
            authorizer
                .authorize(&mut transaction, Action::Update, id, postimage.clone())
                .await?;
            let result = sqlx::query(statement)
                .bind(id)
                .bind(value)
                .execute(&mut *transaction)
                .await
                .map_err(|error| AppError::Database(format!("Failed to execute {op}: {error}")))?;
            if result.rows_affected() == 0 {
                return Err(AppError::NotFound("Resource not found".to_string()));
            }
            authorizer
                .authorize(&mut transaction, Action::Update, id, postimage)
                .await?;
            transaction.commit().await?;
            Ok(())
        })
    }

    fn update_uuid_column<'a>(
        &'a self,
        entity_type: &'a str,
        column: BulkColumn,
        id: Uuid,
        value: Option<Uuid>,
        authorizer: &'a mut dyn InventoryMutationAuthorizer,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), AppError>> + Send + 'a>> {
        Box::pin(async move {
            let statement = Self::statement_for_column(entity_type, column)?;
            let op = column.op_label();
            let definition = Self::definition_for_table(Self::table_for_delete(entity_type)?)?;
            let mut transaction = self.begin_mutation().await?;
            let object =
                Self::locked_object(&mut transaction, definition, id, Some(column), false).await?;
            authorizer
                .authorize(
                    &mut transaction,
                    Action::Update,
                    id,
                    object.attributes.clone(),
                )
                .await?;
            let next_value = value.map(|value| json!(value)).unwrap_or(Value::Null);
            let mut reference = None;
            if next_value != object.previous_value {
                if let (Some(token), Some(reference_id)) = (column.reference_type(), value) {
                    let target = content_type::by_token(token).ok_or_else(|| {
                        AppError::Internal("Bulk reference type is not registered".into())
                    })?;
                    let locked =
                        Self::locked_object(&mut transaction, target, reference_id, None, true)
                            .await?;
                    authorizer
                        .authorize(
                            &mut transaction,
                            Action::Read,
                            reference_id,
                            locked.attributes.clone(),
                        )
                        .await?;
                    reference = Some((reference_id, locked.attributes));
                }
            }
            let postimage = Self::postimage(&object.attributes, column, next_value);
            authorizer
                .authorize(&mut transaction, Action::Update, id, postimage.clone())
                .await?;
            let result = sqlx::query(statement)
                .bind(id)
                .bind(value)
                .execute(&mut *transaction)
                .await
                .map_err(|error| AppError::Database(format!("Failed to execute {op}: {error}")))?;
            if result.rows_affected() == 0 {
                return Err(AppError::NotFound("Resource not found".to_string()));
            }
            if let Some((reference_id, attributes)) = reference {
                authorizer
                    .authorize(&mut transaction, Action::Read, reference_id, attributes)
                    .await?;
            }
            authorizer
                .authorize(&mut transaction, Action::Update, id, postimage)
                .await?;
            transaction.commit().await?;
            Ok(())
        })
    }
}
