use std::sync::Arc;

use serde_json::json;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::super::list_query::{ListColumn, SortSpec, push_order_by, push_uuid_in};
use super::super::repository::{RegionFilter, RegionRepository};
use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::Action;
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::{Region, RegionListView};
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::WhereState;
use crate::shared::pagination::{clamp_limit, clamp_offset};

pub const REGION_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "r.name", "inventory.regions.columns.name"),
    ListColumn::fk_filter(
        "parent",
        "p.name",
        "parent_id",
        "r.parent_id",
        "regions",
        "inventory.regions.columns.parent",
    ),
];

const REGION_OBJECT_TYPE: &str = "dcim.region";

const REGION_PARENT_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "p.id",
    object_type: "'dcim.region'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

const REGION_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "r.id",
    object_type: "'dcim.region'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn region_policy_attributes() -> serde_json::Value {
    json!({"object_type": REGION_OBJECT_TYPE})
}

async fn authorize_region_parent(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    parent_id: Uuid,
) -> Result<(), AppError> {
    let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM dcim_region WHERE id = $1")
        .bind(parent_id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
    if exists.is_none() {
        return Err(AppError::Validation(
            "parent_id reference does not exist".into(),
        ));
    }
    authorize
        .authorize(
            transaction.as_mut(),
            Action::Read,
            parent_id,
            region_policy_attributes(),
        )
        .await
}

fn push_region_filters(builder: &mut QueryBuilder<Postgres>, filter: &RegionFilter) {
    let mut where_state = WhereState::new();
    if let Some(visibility) = &filter.visibility {
        where_state.and(builder);
        push_visibility_expr(builder, visibility, &REGION_VISIBILITY_COLUMNS);
    }
    if let Some(search) = &filter.search {
        where_state.and(builder);
        builder.push("r.name ILIKE ");
        builder.push_bind(search.clone());
    }
    push_uuid_in(builder, &mut where_state, "r.parent_id", &filter.parent_id);
}

#[derive(sqlx::FromRow)]
struct RegionMutationPreimage {
    parent_id: Option<Uuid>,
}

async fn load_region_preimage(
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Option<RegionMutationPreimage>, AppError> {
    sqlx::query_as::<_, RegionMutationPreimage>(
        "SELECT parent_id FROM dcim_region WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(crate::errors::classify_sqlx_error_owned)
}

#[derive(Clone)]
pub struct SqlxRegionRepository {
    pool: PgPool,
}

impl SqlxRegionRepository {
    fn parse_region_list_view(row: &PgRow) -> Result<RegionListView, AppError> {
        Ok(RegionListView {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read region id: {}", e)))?,
            name: row
                .try_get("name")
                .map_err(|e| AppError::Database(format!("Failed to read region name: {}", e)))?,
            slug: row
                .try_get("slug")
                .map_err(|e| AppError::Database(format!("Failed to read region slug: {}", e)))?,
            parent_id: row.try_get("parent_id").ok(),
            parent_name: row.try_get("parent_name").ok(),
            description: row
                .try_get::<Option<String>, _>("description")
                .ok()
                .flatten(),
        })
    }

    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_region_row(row: &PgRow) -> Result<Region, AppError> {
        Ok(Region {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read region id: {}", e)))?,
            external_id: row.try_get::<Option<i64>, _>("external_id").map_err(|e| {
                AppError::Database(format!("Failed to read region external_id: {}", e))
            })?,
            name: row
                .try_get("name")
                .map_err(|e| AppError::Database(format!("Failed to read region name: {}", e)))?,
            slug: row
                .try_get("slug")
                .map_err(|e| AppError::Database(format!("Failed to read region slug: {}", e)))?,
            parent_id: row.try_get("parent_id").ok(),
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
                    AppError::Database(format!("Failed to read region piping_synced_at: {}", e))
                })?,
        })
    }
}

impl RegionRepository for SqlxRegionRepository {
    async fn get_by_id(&self, region_id: Uuid) -> Result<Option<Region>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT id, external_id, name, slug, parent_id, description, tags,
                   custom_field_data, piping_synced_at
            FROM dcim_region
            WHERE id = $1
            "#,
        )
        .bind(region_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to load region: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_region_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<Region>, AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let rows = sqlx::query(
            r#"
            SELECT id, external_id, name, slug, parent_id, description, tags,
                   custom_field_data, piping_synced_at
            FROM dcim_region
            ORDER BY name
            LIMIT $1 OFFSET $2
            "#,
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to list regions: {}", e)))?;

        rows.iter()
            .map(Self::parse_region_row)
            .collect::<Result<Vec<Region>, AppError>>()
    }

    async fn list_hydrated(
        &self,
        filter: RegionFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<RegionListView>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new(
            r#"
            SELECT r.id, r.name, r.slug, r.parent_id, r.description,
                   p.name AS parent_name,
                   COUNT(*) OVER() AS total_count
            FROM dcim_region r
            LEFT JOIN dcim_region p ON p.id = r.parent_id
            "#,
        );
        if let Some(visibility) = &filter.visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, visibility, &REGION_PARENT_VISIBILITY_COLUMNS);
        }
        push_region_filters(&mut builder, &filter);
        push_order_by(
            &mut builder,
            REGION_COLUMNS,
            filter.sort.as_ref(),
            "r.name ASC, r.id",
        );
        if filter.sort.is_some() {
            builder.push(", r.id");
        }
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows =
            builder.build().fetch_all(&self.pool).await.map_err(|e| {
                AppError::Database(format!("Failed to list regions hydrated: {}", e))
            })?;

        let total: i64 = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read region total_count: {}", e))
            })?,
            None if offset > 0 => {
                let mut count = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_region r");
                push_region_filters(&mut count, &filter);
                count.build_query_scalar().fetch_one(&self.pool).await?
            }
            None => 0,
        };

        let items = rows
            .iter()
            .map(Self::parse_region_list_view)
            .collect::<Result<Vec<RegionListView>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        region: &Region,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        self.create_with_secret_intents(region, Vec::new(), authorize)
            .await
    }

    async fn update(
        &self,
        region: &Region,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        self.update_with_secret_intents(region, Vec::new(), authorize)
            .await
    }

    async fn delete(
        &self,
        region_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        self.delete_authorized(region_id, authorize).await
    }
}

impl SqlxRegionRepository {
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        super::super::extras::tag_repository::lock_tag_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    async fn delete_authorized(
        &self,
        region_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        let Some(_preimage) = load_region_preimage(&mut transaction, region_id).await? else {
            return Err(AppError::NotFound("Region not found".into()));
        };
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                region_id,
                region_policy_attributes(),
            )
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_region",
            region_id,
        )
        .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                region_id,
                region_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    pub async fn update_with_secret_intents(
        &self,
        region: &Region,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = self.begin_mutation().await?;
        lock_field_intent_batch(&mut tx, &inputs).await?;
        let preimage = load_region_preimage(&mut tx, region.id)
            .await?
            .ok_or_else(|| AppError::NotFound("Region not found".into()))?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                region.id,
                region_policy_attributes(),
            )
            .await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                region.id,
                region_policy_attributes(),
            )
            .await?;
        if region.parent_id != preimage.parent_id
            && let Some(parent_id) = region.parent_id
        {
            authorize_region_parent(&mut tx, authorize, parent_id).await?;
        }
        sqlx::query(
            r#"
            UPDATE dcim_region
            SET name = $2,
                slug = $3,
                parent_id = $4,
                description = $5,
                tags = $6,
                custom_field_data = COALESCE($7, custom_field_data),
                external_id = COALESCE($8, external_id),
                piping_synced_at = COALESCE($9, piping_synced_at)
            WHERE id = $1
            "#,
        )
        .bind(region.id)
        .bind(&region.name)
        .bind(&region.slug)
        .bind(region.parent_id)
        .bind(region.description.as_deref().unwrap_or(""))
        .bind(&region.tags)
        .bind(region.custom_fields.clone())
        .bind(region.external_id)
        .bind(region.piping_synced_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update region: {}", e)))?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut tx, inputs)
            .await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                region.id,
                region_policy_attributes(),
            )
            .await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                region.id,
                region_policy_attributes(),
            )
            .await?;
        if region.parent_id != preimage.parent_id
            && let Some(parent_id) = region.parent_id
        {
            authorize_region_parent(&mut tx, authorize, parent_id).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn create_with_secret_intents(
        &self,
        region: &Region,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = self.begin_mutation().await?;
        lock_field_intent_batch(&mut tx, &inputs).await?;
        if let Some(parent_id) = region.parent_id {
            authorize_region_parent(&mut tx, authorize, parent_id).await?;
        }
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                region.id,
                region_policy_attributes(),
            )
            .await?;
        sqlx::query(
            r#"
            INSERT INTO dcim_region (
                id,
                custom_field_data,
                name,
                slug,
                description,
                lft,
                rght,
                tree_id,
                level,
                parent_id,
                comments,
                tags,
                external_id,
                piping_synced_at
            )
            VALUES ($1, COALESCE($2, '{}'::jsonb), $3, $4, $5, 0, 0, 0, 0, $6, '', $7, $8, $9)
            "#,
        )
        .bind(region.id)
        .bind(region.custom_fields.clone())
        .bind(&region.name)
        .bind(&region.slug)
        .bind(region.description.as_deref().unwrap_or(""))
        .bind(region.parent_id)
        .bind(&region.tags)
        .bind(region.external_id)
        .bind(region.piping_synced_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create region: {}", e)))?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut tx, inputs)
            .await?;
        if let Some(parent_id) = region.parent_id {
            authorize_region_parent(&mut tx, authorize, parent_id).await?;
        }
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                region.id,
                region_policy_attributes(),
            )
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
