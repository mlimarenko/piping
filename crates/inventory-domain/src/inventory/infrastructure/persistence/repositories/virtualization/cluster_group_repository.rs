use std::sync::Arc;

use serde_json::json;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use super::super::repository::ClusterGroupRepository;
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::ClusterGroup;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::{ListColumn, SortSpec, push_order_by};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// Canonical content-type token of a cluster group row.
pub const CLUSTER_GROUP_CONTENT_TYPE: &str = "virtualization.clustergroup";

/// The filtered candidate set of one cluster-type read. The caller's typed row
/// predicate participates, so the page, its total and an empty page all describe
/// the same visible set.
fn push_list_filters(
    builder: &mut QueryBuilder<Postgres>,
    search: Option<&str>,
    visibility: Option<&VisibilityPredicate>,
) -> Result<(), AppError> {
    builder.push(" WHERE (");
    builder.push_bind(search);
    builder.push("::text IS NULL OR t.name ILIKE ");
    builder.push_bind(search);
    builder.push(")");
    if let Some(predicate) = visibility {
        let definition = content_type::by_token(CLUSTER_GROUP_CONTENT_TYPE).ok_or_else(|| {
            AppError::Internal("Cluster group content type is not registered".into())
        })?;
        builder.push(" AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
    }
    Ok(())
}

pub const CLUSTER_GROUP_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "external_id",
        "external_id",
        "inventory.clusterGroups.columns.externalId",
    ),
    ListColumn::sortable("name", "name", "inventory.clusterGroups.columns.name"),
    ListColumn::sortable("slug", "slug", "inventory.clusterGroups.columns.slug"),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.clusterGroups.columns.description",
    ),
    ListColumn::sortable("tags", "tags", "inventory.clusterGroups.columns.tags"),
    ListColumn::sortable(
        "piping_synced_at",
        "piping_synced_at",
        "inventory.clusterGroups.columns.syncedAt",
    ),
];

#[derive(Clone)]
pub struct SqlxClusterGroupRepository {
    pool: PgPool,
}

impl SqlxClusterGroupRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_cluster_group_row(row: &PgRow) -> Result<ClusterGroup, AppError> {
        Ok(ClusterGroup {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read cluster group id: {}", e))
            })?,
            external_id: row.try_get::<Option<i64>, _>("external_id").map_err(|e| {
                AppError::Database(format!("Failed to read cluster group external_id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read cluster group name: {}", e))
            })?,
            slug: row.try_get("slug").map_err(|e| {
                AppError::Database(format!("Failed to read cluster group slug: {}", e))
            })?,
            description: row
                .try_get::<Option<String>, _>("description")
                .ok()
                .flatten(),
            tags: row.try_get::<Vec<String>, _>("tags").unwrap_or_default(),
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
            piping_synced_at: row
                .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("piping_synced_at")
                .map_err(|e| {
                    AppError::Database(format!(
                        "Failed to read cluster group piping_synced_at: {}",
                        e
                    ))
                })?,
        })
    }
}

impl ClusterGroupRepository for SqlxClusterGroupRepository {
    async fn get_by_id(
        &self,
        cluster_group_id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ClusterGroup>, AppError> {
        let definition = content_type::by_token(CLUSTER_GROUP_CONTENT_TYPE).ok_or_else(|| {
            AppError::Internal("Cluster group content type is not registered".into())
        })?;
        let mut builder = QueryBuilder::<Postgres>::new(
            "SELECT t.id, t.external_id, t.name, t.slug, t.description, t.tags, \
             t.custom_field_data, t.piping_synced_at FROM virtualization_clustergroup t WHERE t.id = ",
        );
        builder.push_bind(cluster_group_id);
        if let Some(predicate) = visibility {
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
            .map_err(|e| AppError::Database(format!("Failed to load cluster group: {}", e)))?;
        match row {
            Some(row) => Ok(Some(Self::parse_cluster_group_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
        sort: Option<SortSpec>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<ClusterGroup>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new(
            "SELECT t.id, t.external_id, t.name, t.slug, t.description, t.tags, \
             t.custom_field_data, t.piping_synced_at, COUNT(*) OVER() AS total_count \
             FROM virtualization_clustergroup t",
        );
        push_list_filters(&mut builder, search, visibility)?;
        push_order_by(&mut builder, CLUSTER_GROUP_COLUMNS, sort.as_ref(), "t.name");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list cluster groups: {}", e)))?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read cluster group total_count: {}", e))
            })?,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count_builder = QueryBuilder::<Postgres>::new(
                    "SELECT COUNT(*) FROM virtualization_clustergroup t",
                );
                push_list_filters(&mut count_builder, search, visibility)?;
                count_builder
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|e| {
                        AppError::Database(format!("Failed to count cluster groups: {}", e))
                    })?
            }
        };
        let items = rows
            .iter()
            .map(Self::parse_cluster_group_row)
            .collect::<Result<Vec<ClusterGroup>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        cluster_group: &ClusterGroup,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ClusterGroup, AppError> {
        self.create_with_secret_intents(cluster_group, inputs, authorize)
            .await
    }

    async fn update(
        &self,
        cluster_group: &ClusterGroup,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ClusterGroup, AppError> {
        self.update_with_secret_intents(cluster_group, inputs, authorize)
            .await
    }

    async fn delete(
        &self,
        cluster_group_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        let original = Self::locked_type(&mut transaction, cluster_group_id).await?;
        let projection = Self::projection(&original);
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                cluster_group_id,
                projection.clone(),
            )
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "virtualization_clustergroup",
            cluster_group_id,
        )
        .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                cluster_group_id,
                projection,
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

impl SqlxClusterGroupRepository {
    /// The one canonical cluster-type write transaction.
    async fn begin_mutation(&self) -> Result<sqlx::Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    async fn locked_type(
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<ClusterGroup, AppError> {
        let row = sqlx::query(
            "SELECT t.id, t.external_id, t.name, t.slug, t.description, t.tags, \
             t.custom_field_data, t.piping_synced_at FROM virtualization_clustergroup t \
             WHERE t.id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock cluster group: {}", e)))?
        .ok_or_else(|| AppError::NotFound("Cluster group not found".to_string()))?;
        Self::parse_cluster_group_row(&row)
    }

    async fn stored_type(
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<ClusterGroup, AppError> {
        let row = sqlx::query(
            "SELECT t.id, t.external_id, t.name, t.slug, t.description, t.tags, \
             t.custom_field_data, t.piping_synced_at FROM virtualization_clustergroup t \
             WHERE t.id = $1",
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to reload cluster group: {}", e)))?
        .ok_or_else(|| AppError::NotFound("Cluster group not found".to_string()))?;
        Self::parse_cluster_group_row(&row)
    }

    /// The exact policy projection: the canonical type only (this content type
    /// declares no additional attribute keys).
    fn projection(_cluster_group: &ClusterGroup) -> serde_json::Value {
        json!({"object_type": CLUSTER_GROUP_CONTENT_TYPE})
    }

    pub async fn update_with_secret_intents(
        &self,
        cluster_group: &ClusterGroup,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ClusterGroup, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = self.begin_mutation().await?;
        lock_field_intent_batch(&mut tx, &inputs).await?;
        let original = Self::locked_type(&mut tx, cluster_group.id).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                cluster_group.id,
                Self::projection(&original),
            )
            .await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                cluster_group.id,
                Self::projection(cluster_group),
            )
            .await?;
        sqlx::query(
            r#"
            -- The cluster-type payload does not edit tags, and external/piping
            -- metadata belongs to the import owner: an omitted field must never
            -- reset a stored value.
            UPDATE virtualization_clustergroup
            SET name = $2,
                slug = $3,
                description = $4,
                custom_field_data = COALESCE($5, custom_field_data),
                external_id = COALESCE($6, external_id),
                piping_synced_at = COALESCE($7, piping_synced_at)
            WHERE id = $1
            "#,
        )
        .bind(cluster_group.id)
        .bind(&cluster_group.name)
        .bind(&cluster_group.slug)
        .bind(cluster_group.description.as_deref().unwrap_or(""))
        .bind(cluster_group.custom_fields.clone())
        .bind(cluster_group.external_id)
        .bind(cluster_group.piping_synced_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update cluster group: {}", e)))?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut tx, inputs)
            .await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                cluster_group.id,
                Self::projection(cluster_group),
            )
            .await?;
        let stored = Self::stored_type(&mut tx, cluster_group.id).await?;
        tx.commit().await?;
        Ok(stored)
    }

    pub async fn create_with_secret_intents(
        &self,
        cluster_group: &ClusterGroup,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ClusterGroup, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = self.begin_mutation().await?;
        lock_field_intent_batch(&mut tx, &inputs).await?;
        let projection = Self::projection(cluster_group);
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                cluster_group.id,
                projection.clone(),
            )
            .await?;
        sqlx::query(
            r#"
            INSERT INTO virtualization_clustergroup (
                id, custom_field_data, name, slug, description, comments, tags,
                external_id, piping_synced_at
            )
            VALUES ($1, COALESCE($2, '{}'::jsonb), $3, $4, $5, '', $6, $7, $8)
            "#,
        )
        .bind(cluster_group.id)
        .bind(cluster_group.custom_fields.clone())
        .bind(&cluster_group.name)
        .bind(&cluster_group.slug)
        .bind(cluster_group.description.as_deref().unwrap_or(""))
        .bind(&cluster_group.tags)
        .bind(cluster_group.external_id)
        .bind(cluster_group.piping_synced_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create cluster group: {}", e)))?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut tx, inputs)
            .await?;
        authorize
            .authorize(tx.as_mut(), Action::Create, cluster_group.id, projection)
            .await?;
        let stored = Self::stored_type(&mut tx, cluster_group.id).await?;
        tx.commit().await?;
        Ok(stored)
    }
}
