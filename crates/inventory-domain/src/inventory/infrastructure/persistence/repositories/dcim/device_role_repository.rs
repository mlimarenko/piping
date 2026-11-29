use std::sync::Arc;

use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::helpers::derive_slug;
use super::super::repository::{DeviceRoleChanges, DeviceRoleRepository};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::custom_fields::application::custom_field_value_service::stored_custom_fields_match_base;
use crate::custom_fields::domain::ApplicabilitySqlSubject;
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::DeviceRole;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::{
    ListColumn, ListOrdering, ListValueType, WhereState, push_list_ordering, push_string_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// Canonical content-type token of a device role row.
pub const DEVICE_ROLE_CONTENT_TYPE: &str = "dcim.devicerole";

pub const DEVICE_ROLE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "external_id",
        "external_id",
        "inventory.resources.fields.externalId",
    )
    .with_value_type(ListValueType::Integer),
    ListColumn::sortable("name", "name", "name"),
    ListColumn::sortable("slug", "slug", "inventory.resources.fields.slug"),
    ListColumn::sortable("color", "color", "inventory.resources.fields.color"),
    ListColumn::enum_filter(
        "vm_role",
        "vm_role",
        "vm_role::text",
        "inventory.resources.fields.vmRole",
    )
    .with_value_type(ListValueType::Boolean),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.resources.fields.description",
    ),
    ListColumn::sortable(
        "piping_synced_at",
        "piping_synced_at",
        "inventory.resources.fields.pipingSyncedAt",
    )
    .with_value_type(ListValueType::Datetime),
];

/// The full row projection shared by the locked preimage and the stored result.
const ROW_PROJECTION: &str = "SELECT t.id, t.external_id, t.name, t.slug, t.color, t.vm_role, \
     t.description, t.config_template_id, t.tags, t.custom_field_data, t.piping_synced_at \
     FROM dcim_devicerole t";

#[derive(Clone)]
pub struct SqlxDeviceRoleRepository {
    pool: PgPool,
}

impl SqlxDeviceRoleRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Batch read for a caller that applies its own per-row scopes afterwards
    /// (connection-target role labels). Not a request read: the REST route uses
    /// [`DeviceRoleRepository::get_by_id`] with the caller's predicate.
    pub async fn get_by_ids(&self, ids: &[Uuid]) -> Result<Vec<DeviceRole>, AppError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = QueryBuilder::<Postgres>::new(ROW_PROJECTION);
        query.push(" WHERE t.id = ANY(").push_bind(ids).push(")");
        let rows = query.build().fetch_all(&self.pool).await?;
        rows.iter().map(Self::parse_role_row).collect()
    }

    fn parse_role_row(row: &PgRow) -> Result<DeviceRole, AppError> {
        Ok(DeviceRole {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read device role id: {}", e)))?,
            external_id: row.try_get::<Option<i64>, _>("external_id").map_err(|e| {
                AppError::Database(format!("Failed to read device role external_id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read device role name: {}", e))
            })?,
            slug: row.try_get("slug").ok(),
            color: row.try_get("color").ok(),
            vm_role: row.try_get("vm_role").ok(),
            description: row.try_get("description").ok(),
            config_template_id: row.try_get("config_template_id").ok(),
            tags: row.try_get::<Vec<String>, _>("tags").unwrap_or_default(),
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
            piping_synced_at: row
                .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("piping_synced_at")
                .map_err(|e| {
                    AppError::Database(format!(
                        "Failed to read device role piping_synced_at: {}",
                        e
                    ))
                })?,
        })
    }

    /// The filtered candidate set of one device-role read. The caller's typed row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    fn push_list_filters<'a>(
        builder: &mut QueryBuilder<Postgres>,
        search: Option<&'a str>,
        vm_role: &[String],
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let mut where_state = WhereState::new();
        if let Some(search) = search {
            where_state.and(builder);
            builder.push("(");
            builder.push_bind(search);
            builder.push("::text IS NULL OR t.name ILIKE ");
            builder.push_bind(search);
            builder.push(")");
        }
        push_string_in(builder, &mut where_state, "t.vm_role::text", vm_role);
        if let Some(predicate) = visibility {
            let definition = content_type::by_token(DEVICE_ROLE_CONTENT_TYPE).ok_or_else(|| {
                AppError::Internal("Device role content type is not registered".into())
            })?;
            where_state.and(builder);
            push_visibility_expr(
                builder,
                predicate,
                &object_ref_visibility_columns(definition),
            );
        }
        Ok(())
    }

    /// The one canonical device-role write transaction. Isolation and the shared
    /// membership/graph/field-catalog locks match every other native Inventory
    /// writer, so the request decides against authority that is current when its
    /// row and intent locks are granted.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    async fn locked_original(
        transaction: &mut Transaction<'_, Postgres>,
        role_id: Uuid,
    ) -> Result<DeviceRole, AppError> {
        let mut query = QueryBuilder::<Postgres>::new(ROW_PROJECTION);
        query
            .push(" WHERE t.id = ")
            .push_bind(role_id)
            .push(" FOR UPDATE");
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock device role: {}", e)))?
            .ok_or_else(|| AppError::NotFound("Device role not found".to_string()))?;
        Self::parse_role_row(&row)
    }

    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        role_id: Uuid,
    ) -> Result<DeviceRole, AppError> {
        let mut query = QueryBuilder::<Postgres>::new(ROW_PROJECTION);
        query.push(" WHERE t.id = ").push_bind(role_id);
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to reload device role: {}", e)))?
            .ok_or_else(|| AppError::NotFound("Device role not found".to_string()))?;
        Self::parse_role_row(&row)
    }

    /// The exact policy projection: `dcim.devicerole` is a registered coarse
    /// public type, so its closed projection is the `object_type` discriminator
    /// and the registry declares no additional attribute keys.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": DEVICE_ROLE_CONTENT_TYPE })
    }

    pub async fn create_with_secret_intents(
        &self,
        role: &DeviceRole,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<DeviceRole, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                role.id,
                Self::projection(),
            )
            .await?;
        let slug = role.slug.clone().unwrap_or_else(|| derive_slug(&role.name));
        sqlx::query(
            r#"
            INSERT INTO dcim_devicerole (
                id,
                custom_field_data,
                name,
                slug,
                color,
                vm_role,
                description,
                config_template_id,
                level,
                lft,
                rght,
                tree_id,
                comments,
                tags,
                external_id,
                piping_synced_at
            )
            VALUES (
                $1, COALESCE($2, '{}'::jsonb), $3, $4, $5, $6, $7, $8,
                0, 0, 0, 0, '', $9, $10, $11
            )
            "#,
        )
        .bind(role.id)
        .bind(role.custom_fields.clone())
        .bind(&role.name)
        .bind(slug.as_str())
        .bind(role.color.as_deref().unwrap_or("ffffff"))
        .bind(role.vm_role.unwrap_or(false))
        .bind(role.description.as_deref().unwrap_or(""))
        .bind(role.config_template_id)
        .bind(&role.tags)
        .bind(role.external_id)
        .bind(role.piping_synced_at)
        .execute(&mut *transaction)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        // Replay after the SQL and before the commit: authority committed while
        // this request waited must be observed, and a refusal rolls the row back.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                role.id,
                Self::projection(),
            )
            .await?;
        let stored = Self::stored_row(&mut transaction, role.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    pub async fn update_with_secret_intents(
        &self,
        role_id: Uuid,
        changes: &DeviceRoleChanges,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<DeviceRole, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        let original = Self::locked_original(&mut transaction, role_id).await?;
        let candidate = changes.apply_to(&original);
        // The locked stored row and the effective row decide through the same
        // closed projection: `dcim.devicerole` is coarse, so the projection is
        // the `object_type` discriminator and no attribute can differ between
        // the two rows.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                role_id,
                Self::projection(),
            )
            .await?;
        // Authority is decided on the locked row; only then may a stale
        // custom-field merge be refused. The base and the locked map must name
        // the same stored value, otherwise a concurrent writer's value — or its
        // secret reference — would be overwritten below.
        if changes.custom_fields.is_some() {
            let base = changes.custom_fields_base.as_ref().ok_or_else(|| {
                AppError::Internal(
                    "Device role custom-field write requires the validated base".into(),
                )
            })?;
            if !stored_custom_fields_match_base(original.custom_fields.as_ref(), base) {
                return Err(AppError::Conflict(
                    "Device role custom fields changed since they were validated; retry the update"
                        .to_string(),
                ));
            }
        }
        let slug = candidate
            .slug
            .clone()
            .unwrap_or_else(|| derive_slug(&candidate.name));
        // The payload edits only its own columns. Tags, the config template and
        // the import metadata belong to other owners and are never reset here.
        let result = sqlx::query(
            r#"
            UPDATE dcim_devicerole
            SET name = $2,
                slug = $3,
                color = $4,
                vm_role = $5,
                description = $6,
                custom_field_data = COALESCE($7, custom_field_data)
            WHERE id = $1
            "#,
        )
        .bind(role_id)
        .bind(&candidate.name)
        .bind(slug.as_str())
        .bind(candidate.color.as_deref().unwrap_or("ffffff"))
        .bind(candidate.vm_role.unwrap_or(false))
        .bind(candidate.description.as_deref().unwrap_or(""))
        .bind(candidate.custom_fields.clone())
        .execute(&mut *transaction)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Device role not found".to_string()));
        }
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                role_id,
                Self::projection(),
            )
            .await?;
        let stored = Self::stored_row(&mut transaction, role_id).await?;
        transaction.commit().await?;
        Ok(stored)
    }
}

impl DeviceRoleRepository for SqlxDeviceRoleRepository {
    async fn get_by_id(
        &self,
        role_id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<DeviceRole>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(ROW_PROJECTION);
        builder.push(" WHERE t.id = ").push_bind(role_id);
        if let Some(predicate) = visibility {
            let definition = content_type::by_token(DEVICE_ROLE_CONTENT_TYPE).ok_or_else(|| {
                AppError::Internal("Device role content type is not registered".into())
            })?;
            builder.push(" AND ");
            push_visibility_expr(
                &mut builder,
                predicate,
                &object_ref_visibility_columns(definition),
            );
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load device role: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_role_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
        vm_role: &[String],
        ordering: Option<ListOrdering>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<DeviceRole>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::new(concat!(
            "SELECT t.id, t.external_id, t.name, t.slug, t.color, t.vm_role, t.description, \
             t.config_template_id, t.tags, t.custom_field_data, t.piping_synced_at, \
             COUNT(*) OVER() AS total_count FROM dcim_devicerole t"
        ));
        Self::push_list_filters(&mut builder, search, vm_role, visibility)?;
        if let Some(ordering) = &ordering {
            push_list_ordering(
                &mut builder,
                ordering,
                "t.custom_field_data",
                ApplicabilitySqlSubject::Other,
                "t.id",
                &[],
                |builder| {
                    builder.push("TRUE");
                    Ok(())
                },
            )?;
        } else {
            builder.push(" ORDER BY t.name COLLATE public.natural_sort ASC NULLS LAST, t.id ASC");
        }
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list device roles: {}", e)))?;

        let total: i64 = match rows.first() {
            Some(row) => row.try_get("total_count")?,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count = QueryBuilder::new("SELECT COUNT(*) FROM dcim_devicerole t");
                Self::push_list_filters(&mut count, search, vm_role, visibility)?;
                count.build_query_scalar().fetch_one(&self.pool).await?
            }
        };

        let items = rows
            .iter()
            .map(Self::parse_role_row)
            .collect::<Result<Vec<DeviceRole>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        role: &DeviceRole,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<DeviceRole, AppError> {
        self.create_with_secret_intents(role, inputs, authorize)
            .await
    }

    async fn update(
        &self,
        role_id: Uuid,
        changes: &DeviceRoleChanges,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<DeviceRole, AppError> {
        self.update_with_secret_intents(role_id, changes, inputs, authorize)
            .await
    }

    async fn delete(
        &self,
        role_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<DeviceRole, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let original = Self::locked_original(&mut transaction, role_id).await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                role_id,
                Self::projection(),
            )
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_devicerole",
            role_id,
        )
        .await?;
        // The guard scans and locks consumers after the first decision;
        // re-authorize the locked original immediately before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                role_id,
                Self::projection(),
            )
            .await?;
        transaction.commit().await?;
        Ok(original)
    }
}
