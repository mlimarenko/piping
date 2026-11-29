use serde_json::json;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::repository::{SiteGroupFilter, SiteGroupRepository};
use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::Action;
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::SiteGroup;
use crate::shared::list_query::{ListColumn, SortSpec, WhereState, push_order_by, push_uuid_in};
use crate::shared::pagination::{clamp_limit, clamp_offset};

pub const SITE_GROUP_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "external_id",
        "external_id",
        "inventory.siteGroups.columns.externalId",
    ),
    ListColumn::sortable("name", "name", "inventory.siteGroups.columns.name"),
    ListColumn::sortable("slug", "slug", "inventory.siteGroups.columns.slug"),
    ListColumn::fk_filter(
        "parent_id",
        "parent_id",
        "parent_id",
        "parent_id",
        "siteGroups",
        "inventory.siteGroups.columns.parent",
    ),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.siteGroups.columns.description",
    ),
    ListColumn::sortable("tags", "tags", "inventory.siteGroups.columns.tags"),
    ListColumn::sortable(
        "piping_synced_at",
        "piping_synced_at",
        "inventory.siteGroups.columns.syncedAt",
    ),
];

const SITE_GROUP_OBJECT_TYPE: &str = "dcim.sitegroup";

const SITE_GROUP_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "g.id",
    object_type: "'dcim.sitegroup'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn site_group_policy_attributes() -> serde_json::Value {
    json!({"object_type": SITE_GROUP_OBJECT_TYPE})
}

async fn authorize_site_group_parent(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    parent_id: Uuid,
) -> Result<(), AppError> {
    let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM dcim_sitegroup WHERE id=$1")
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
            site_group_policy_attributes(),
        )
        .await
}

#[derive(sqlx::FromRow)]
struct SiteGroupMutationPreimage {
    parent_id: Option<Uuid>,
}

async fn load_site_group_preimage(
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Option<SiteGroupMutationPreimage>, AppError> {
    sqlx::query_as::<_, SiteGroupMutationPreimage>(
        "SELECT parent_id FROM dcim_sitegroup WHERE id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(crate::errors::classify_sqlx_error_owned)
}

#[derive(Clone)]
pub struct SqlxSiteGroupRepository {
    pool: PgPool,
}

impl SqlxSiteGroupRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_site_group_row(row: &PgRow) -> Result<SiteGroup, AppError> {
        Ok(SiteGroup {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read site group id: {}", e)))?,
            external_id: row.try_get::<Option<i64>, _>("external_id").map_err(|e| {
                AppError::Database(format!("Failed to read site group external_id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read site group name: {}", e))
            })?,
            slug: row.try_get("slug").map_err(|e| {
                AppError::Database(format!("Failed to read site group slug: {}", e))
            })?,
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
                    AppError::Database(format!("Failed to read site group piping_synced_at: {}", e))
                })?,
        })
    }

    fn push_list_filters(builder: &mut QueryBuilder<Postgres>, filter: &SiteGroupFilter) {
        let mut where_state = WhereState::new();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &SITE_GROUP_VISIBILITY_COLUMNS);
        }
        if let Some(search) = &filter.search {
            where_state.and(builder);
            builder.push("g.name ILIKE ");
            builder.push_bind(search.clone());
        }
        push_uuid_in(builder, &mut where_state, "g.parent_id", &filter.parent_id);
    }
}

impl SiteGroupRepository for SqlxSiteGroupRepository {
    async fn get_by_id(&self, group_id: Uuid) -> Result<Option<SiteGroup>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT id, external_id, name, slug, parent_id, description, tags,
                   custom_field_data, piping_synced_at
            FROM dcim_sitegroup
            WHERE id = $1
            "#,
        )
        .bind(group_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to load site group: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_site_group_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_paginated(
        &self,
        filter: SiteGroupFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<SiteGroup>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new(
            r#"
            SELECT g.id, g.external_id, g.name, g.slug, g.parent_id, g.description, g.tags,
                   g.custom_field_data, g.piping_synced_at,
                   COUNT(*) OVER() AS total_count
            FROM dcim_sitegroup g
            "#,
        );
        Self::push_list_filters(&mut builder, &filter);
        push_order_by(
            &mut builder,
            SITE_GROUP_COLUMNS,
            filter.sort.as_ref(),
            "g.name",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list site groups: {}", e)))?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read site group total_count: {}", e))
            })?,
            None if offset > 0 => {
                let mut count =
                    QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_sitegroup g");
                Self::push_list_filters(&mut count, &filter);
                count.build_query_scalar().fetch_one(&self.pool).await?
            }
            None => 0_i64,
        };
        let items = rows
            .iter()
            .map(Self::parse_site_group_row)
            .collect::<Result<Vec<SiteGroup>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        group: &SiteGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut tx = self.begin_mutation().await?;
        if let Some(parent_id) = group.parent_id {
            authorize_site_group_parent(&mut tx, authorize, parent_id).await?;
        }
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                group.id,
                site_group_policy_attributes(),
            )
            .await?;
        sqlx::query(
            r#"
            INSERT INTO dcim_sitegroup (
                id, custom_field_data, name, slug, description, lft, rght, tree_id,
                level, parent_id, comments, tags, external_id, piping_synced_at
            )
            VALUES ($1, COALESCE($2, '{}'::jsonb), $3, $4, $5, 0, 0, 0, 0, $6, '', $7, $8, $9)
            "#,
        )
        .bind(group.id)
        .bind(group.custom_fields.clone())
        .bind(&group.name)
        .bind(&group.slug)
        .bind(group.description.as_deref().unwrap_or(""))
        .bind(group.parent_id)
        .bind(&group.tags)
        .bind(group.external_id)
        .bind(group.piping_synced_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create site group: {}", e)))?;
        if let Some(parent_id) = group.parent_id {
            authorize_site_group_parent(&mut tx, authorize, parent_id).await?;
        }
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                group.id,
                site_group_policy_attributes(),
            )
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn update(
        &self,
        group: &SiteGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<SiteGroup, AppError> {
        let mut tx = self.begin_mutation().await?;
        let preimage = load_site_group_preimage(&mut tx, group.id)
            .await?
            .ok_or_else(|| AppError::NotFound("Site group not found".into()))?;
        let parent_changed = group.parent_id != preimage.parent_id;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                group.id,
                site_group_policy_attributes(),
            )
            .await?;
        if parent_changed && let Some(parent_id) = group.parent_id {
            authorize_site_group_parent(&mut tx, authorize, parent_id).await?;
            authorize
                .authorize(
                    tx.as_mut(),
                    Action::Update,
                    group.id,
                    site_group_policy_attributes(),
                )
                .await?;
        }
        sqlx::query(
            r#"
            UPDATE dcim_sitegroup
            SET name=$2, slug=$3, description=$4, parent_id=$5
            WHERE id=$1
            "#,
        )
        .bind(group.id)
        .bind(&group.name)
        .bind(&group.slug)
        .bind(group.description.as_deref().unwrap_or(""))
        .bind(group.parent_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update site group: {}", e)))?;
        let stored = sqlx::query("SELECT * FROM dcim_sitegroup WHERE id=$1")
            .bind(group.id)
            .fetch_one(&mut *tx)
            .await?;
        let stored = Self::parse_site_group_row(&stored)?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                group.id,
                site_group_policy_attributes(),
            )
            .await?;
        if parent_changed && let Some(parent_id) = group.parent_id {
            authorize_site_group_parent(&mut tx, authorize, parent_id).await?;
            authorize
                .authorize(
                    tx.as_mut(),
                    Action::Update,
                    group.id,
                    site_group_policy_attributes(),
                )
                .await?;
        }
        tx.commit().await?;
        Ok(stored)
    }

    async fn delete(
        &self,
        group_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        self.delete_authorized(group_id, authorize).await
    }
}

impl SqlxSiteGroupRepository {
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    async fn delete_authorized(
        &self,
        group_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        if load_site_group_preimage(&mut transaction, group_id)
            .await?
            .is_none()
        {
            return Err(AppError::NotFound("Site group not found".into()));
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                group_id,
                site_group_policy_attributes(),
            )
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_sitegroup",
            group_id,
        )
        .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                group_id,
                site_group_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
