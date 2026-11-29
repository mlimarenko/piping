use serde_json::json;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::helpers::derive_slug;
use super::super::object_ref_resolver::object_ref_visibility_columns;
use super::super::repository::TenantGroupRepository;
use super::super::visibility_sql::push_visibility_expr;
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::TenantGroup;
use crate::inventory::domain::content_type;
use crate::shared::list_query::{ListColumn, SortSpec, WhereState, push_order_by, push_uuid_in};
use crate::shared::pagination::{clamp_limit, clamp_offset};

pub const TENANT_GROUP_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "external_id",
        "external_id",
        "inventory.tenantGroups.columns.externalId",
    ),
    ListColumn::sortable("name", "name", "inventory.tenantGroups.columns.name"),
    ListColumn::sortable("slug", "slug", "inventory.tenantGroups.columns.slug"),
    ListColumn::fk_filter(
        "parent_id",
        "parent_id",
        "parent_id",
        "parent_id",
        "tenantGroups",
        "inventory.tenantGroups.columns.parent",
    ),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.tenantGroups.columns.description",
    ),
    ListColumn::sortable("tags", "tags", "inventory.tenantGroups.columns.tags"),
    ListColumn::sortable(
        "piping_synced_at",
        "piping_synced_at",
        "inventory.tenantGroups.columns.syncedAt",
    ),
];

#[derive(Clone)]
pub struct SqlxTenantGroupRepository {
    pool: PgPool,
}

impl SqlxTenantGroupRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn push_scope(
        query: &mut QueryBuilder<Postgres>,
        visibility: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        let definition = content_type::by_token("tenancy.tenantgroup")
            .ok_or_else(|| AppError::Internal("Tenant group type is not registered".into()))?;
        push_visibility_expr(
            query,
            visibility,
            &object_ref_visibility_columns(definition),
        );
        Ok(())
    }

    pub async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<TenantGroup>, AppError> {
        let mut query =
            QueryBuilder::<Postgres>::new("SELECT t.* FROM tenancy_tenantgroup t WHERE t.id = ");
        query.push_bind(id).push(" AND ");
        Self::push_scope(&mut query, visibility)?;
        let row = query.build().fetch_optional(&self.pool).await?;
        row.as_ref().map(Self::parse_group_row).transpose()
    }

    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    async fn locked_parent(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<Uuid>, AppError> {
        sqlx::query_scalar("SELECT parent_id FROM tenancy_tenantgroup WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut **transaction)
            .await?
            .ok_or_else(|| AppError::NotFound("Tenant group not found".into()))
    }

    async fn authorize_parent(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        parent: Option<Uuid>,
    ) -> Result<(), AppError> {
        if let Some(id) = parent {
            let row: Option<Uuid> =
                sqlx::query_scalar("SELECT id FROM tenancy_tenantgroup WHERE id=$1 FOR SHARE")
                    .bind(id)
                    .fetch_optional(&mut **transaction)
                    .await?;
            if row.is_none() {
                return Err(AppError::Validation(
                    "Tenant group parent does not exist".into(),
                ));
            }
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Read,
                    id,
                    json!({"object_type": "tenancy.tenantgroup"}),
                )
                .await?;
        }
        Ok(())
    }

    fn parse_group_row(row: &PgRow) -> Result<TenantGroup, AppError> {
        Ok(TenantGroup {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read tenant group id: {}", e))
            })?,
            external_id: row.try_get::<Option<i64>, _>("external_id").map_err(|e| {
                AppError::Database(format!("Failed to read tenant group external_id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read tenant group name: {}", e))
            })?,
            slug: row.try_get("slug").ok(),
            parent_id: row.try_get("parent_id").map_err(|e| {
                AppError::Database(format!("Failed to read tenant group parent_id: {}", e))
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
                        "Failed to read tenant group piping_synced_at: {}",
                        e
                    ))
                })?,
        })
    }

    fn push_list_filters<'a>(
        builder: &mut QueryBuilder<Postgres>,
        search: Option<&'a str>,
        parent_id: &[Uuid],
        visibility: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        let mut where_state = WhereState::new();
        where_state.and(builder);
        Self::push_scope(builder, visibility)?;
        if let Some(search) = search {
            where_state.and(builder);
            builder.push("(");
            builder.push_bind(search);
            builder.push("::text IS NULL OR name ILIKE ");
            builder.push_bind(search);
            builder.push(")");
        }
        push_uuid_in(builder, &mut where_state, "parent_id", parent_id);
        Ok(())
    }
}

impl TenantGroupRepository for SqlxTenantGroupRepository {
    async fn get_by_id(&self, tenant_group_id: Uuid) -> Result<Option<TenantGroup>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT id, external_id, name, slug, parent_id, description, tags,
                   custom_field_data, piping_synced_at
            FROM tenancy_tenantgroup
            WHERE id = $1
            "#,
        )
        .bind(tenant_group_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to load tenant group: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_group_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
        parent_id: &[Uuid],
        sort: Option<SortSpec>,
        visibility: &VisibilityPredicate,
    ) -> Result<(Vec<TenantGroup>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::new(
            r#"
            SELECT id, external_id, name, slug, parent_id, description, tags,
                   custom_field_data, piping_synced_at
             FROM tenancy_tenantgroup t
            "#,
        );
        Self::push_list_filters(&mut builder, search, parent_id, visibility)?;
        let mut count = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM tenancy_tenantgroup t");
        Self::push_list_filters(&mut count, search, parent_id, visibility)?;
        let total: i64 = count.build_query_scalar().fetch_one(&self.pool).await?;
        push_order_by(&mut builder, TENANT_GROUP_COLUMNS, sort.as_ref(), "name");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list tenant groups: {}", e)))?;

        let items = rows
            .iter()
            .map(Self::parse_group_row)
            .collect::<Result<Vec<TenantGroup>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        tenant_group: &TenantGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let slug = tenant_group
            .slug
            .clone()
            .unwrap_or_else(|| derive_slug(&tenant_group.name));
        let mut tx = self.begin_mutation().await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                tenant_group.id,
                json!({"object_type": "tenancy.tenantgroup"}),
            )
            .await?;
        Self::authorize_parent(&mut tx, authorize, tenant_group.parent_id).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                tenant_group.id,
                json!({"object_type": "tenancy.tenantgroup"}),
            )
            .await?;
        sqlx::query(
            r#"
            INSERT INTO tenancy_tenantgroup (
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
            VALUES (
                $1, COALESCE($2, '{}'::jsonb), $3, $4, $5,
                1, 2, 1, 0, $6, '', $7, $8, $9
            )
            "#,
        )
        .bind(tenant_group.id)
        .bind(tenant_group.custom_fields.clone())
        .bind(&tenant_group.name)
        .bind(slug.as_str())
        .bind(tenant_group.description.as_deref().unwrap_or(""))
        .bind(tenant_group.parent_id)
        .bind(&tenant_group.tags)
        .bind(tenant_group.external_id)
        .bind(tenant_group.piping_synced_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create tenant group: {}", e)))?;
        Self::authorize_parent(&mut tx, authorize, tenant_group.parent_id).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                tenant_group.id,
                json!({"object_type": "tenancy.tenantgroup"}),
            )
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn update(
        &self,
        tenant_group: &TenantGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let slug = tenant_group
            .slug
            .clone()
            .unwrap_or_else(|| derive_slug(&tenant_group.name));
        let mut tx = self.begin_mutation().await?;
        let previous_parent = Self::locked_parent(&mut tx, tenant_group.id).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                tenant_group.id,
                json!({"object_type": "tenancy.tenantgroup"}),
            )
            .await?;
        if previous_parent != tenant_group.parent_id {
            Self::authorize_parent(&mut tx, authorize, tenant_group.parent_id).await?;
        }
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                tenant_group.id,
                json!({"object_type": "tenancy.tenantgroup"}),
            )
            .await?;
        sqlx::query(
            r#"
            -- TenantGroupPayload does not edit import/tagging-owned tags.
            UPDATE tenancy_tenantgroup
            SET name = $2,
                slug = $3,
                parent_id = $4,
                description = $5,
                custom_field_data = COALESCE($6, custom_field_data),
                external_id = COALESCE($7, external_id),
                piping_synced_at = COALESCE($8, piping_synced_at)
            WHERE id = $1
            "#,
        )
        .bind(tenant_group.id)
        .bind(&tenant_group.name)
        .bind(slug.as_str())
        .bind(tenant_group.parent_id)
        .bind(tenant_group.description.as_deref().unwrap_or(""))
        .bind(tenant_group.custom_fields.clone())
        .bind(tenant_group.external_id)
        .bind(tenant_group.piping_synced_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update tenant group: {}", e)))?;
        if previous_parent != tenant_group.parent_id {
            Self::authorize_parent(&mut tx, authorize, tenant_group.parent_id).await?;
        }
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                tenant_group.id,
                json!({"object_type": "tenancy.tenantgroup"}),
            )
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn delete(
        &self,
        tenant_group_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut tx = self.begin_mutation().await?;
        let _ = Self::locked_parent(&mut tx, tenant_group_id).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Delete,
                tenant_group_id,
                json!({"object_type": "tenancy.tenantgroup"}),
            )
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut tx,
            "tenancy_tenantgroup",
            tenant_group_id,
        )
        .await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Delete,
                tenant_group_id,
                json!({"object_type": "tenancy.tenantgroup"}),
            )
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
