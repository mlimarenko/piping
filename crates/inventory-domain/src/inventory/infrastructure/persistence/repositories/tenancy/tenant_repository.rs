use std::sync::Arc;

use serde_json::json;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::super::list_query::{ListColumn, SortSpec, push_order_by, push_uuid_in};
use super::super::helpers::derive_slug;
use super::super::object_ref_resolver::object_ref_visibility_columns;
use super::super::repository::{TenantReadScope, TenantRepository};
use super::super::visibility_sql::push_visibility_expr;
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::inventory::domain::{Tenant, TenantListView};
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::WhereState;
use crate::shared::pagination::{clamp_limit, clamp_offset};

pub const TENANT_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "t.name", "inventory.tenants.columns.name"),
    ListColumn::fk_filter(
        "tenant_group",
        "tg.name",
        "group_id",
        "t.group_id",
        "tenantGroups",
        "inventory.tenants.columns.tenantGroup",
    ),
];

#[derive(Clone)]
pub struct SqlxTenantRepository {
    pool: PgPool,
}

impl SqlxTenantRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn push_predicate(
        query: &mut QueryBuilder<Postgres>,
        token: &str,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        let definition = content_type::by_token(token)
            .ok_or_else(|| AppError::Internal("Tenant projection type is not registered".into()))?;
        push_visibility_expr(query, predicate, &object_ref_visibility_columns(definition));
        Ok(())
    }

    pub async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<Tenant>, AppError> {
        let mut query =
            QueryBuilder::<Postgres>::new("SELECT t.* FROM tenancy_tenant t WHERE t.id = ");
        query.push_bind(id).push(" AND ");
        Self::push_predicate(&mut query, "tenancy.tenant", visibility)?;
        let row = query.build().fetch_optional(&self.pool).await?;
        row.as_ref().map(Self::parse_tenant_row).transpose()
    }

    fn push_hydrated_filter(
        query: &mut QueryBuilder<Postgres>,
        search: Option<&str>,
        group_ids: &[Uuid],
        scope: &TenantReadScope,
    ) -> Result<(), AppError> {
        query.push(" FROM tenancy_tenant t LEFT JOIN tenancy_tenantgroup tg ON tg.id = t.group_id AND EXISTS (SELECT 1 FROM tenancy_tenantgroup t WHERE t.id = tg.id AND ");
        Self::push_predicate(query, "tenancy.tenantgroup", &scope.groups)?;
        query.push(") WHERE ");
        Self::push_predicate(query, "tenancy.tenant", &scope.rows)?;
        if let Some(search) = search {
            query
                .push(" AND t.name ILIKE ")
                .push_bind(search.to_owned());
        }
        let mut state = WhereState::after_where();
        push_uuid_in(query, &mut state, "t.group_id", group_ids);
        Ok(())
    }

    fn parse_tenant_row(row: &PgRow) -> Result<Tenant, AppError> {
        Ok(Tenant {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read tenant id: {}", e)))?,
            external_id: row.try_get::<Option<i64>, _>("external_id").map_err(|e| {
                AppError::Database(format!("Failed to read tenant external_id: {}", e))
            })?,
            name: row
                .try_get("name")
                .map_err(|e| AppError::Database(format!("Failed to read tenant name: {}", e)))?,
            slug: row.try_get("slug").ok(),
            group_id: row.try_get("group_id").map_err(|e| {
                AppError::Database(format!("Failed to read tenant group_id: {}", e))
            })?,
            description: row
                .try_get::<Option<String>, _>("description")
                .ok()
                .flatten(),
            comments: row.try_get::<Option<String>, _>("comments").ok().flatten(),
            tags: row.try_get::<Vec<String>, _>("tags").unwrap_or_default(),
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
            piping_synced_at: row
                .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("piping_synced_at")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read tenant piping_synced_at: {}", e))
                })?,
        })
    }
}

impl TenantRepository for SqlxTenantRepository {
    async fn get_by_id(&self, tenant_id: Uuid) -> Result<Option<Tenant>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT id, external_id, name, slug, group_id, description, comments, tags,
                   custom_field_data, piping_synced_at
            FROM tenancy_tenant
            WHERE id = $1
            "#,
        )
        .bind(tenant_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to load tenant: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_tenant_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<Tenant>, AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let rows = sqlx::query(
            r#"
            SELECT id, external_id, name, slug, group_id, description, comments, tags,
                   custom_field_data, piping_synced_at
            FROM tenancy_tenant
            ORDER BY name
            LIMIT $1 OFFSET $2
            "#,
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to list tenants: {}", e)))?;

        rows.iter()
            .map(Self::parse_tenant_row)
            .collect::<Result<Vec<Tenant>, AppError>>()
    }

    async fn list_hydrated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
        group_id: &[Uuid],
        sort: Option<SortSpec>,
        scope: &TenantReadScope,
    ) -> Result<(Vec<TenantListView>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new(
            r#"
            SELECT t.id, t.name, t.slug, t.group_id, t.description,
                   tg.name AS group_name
            "#,
        );

        Self::push_hydrated_filter(&mut builder, search, group_id, scope)?;
        let mut count = QueryBuilder::<Postgres>::new("SELECT COUNT(*)");
        Self::push_hydrated_filter(&mut count, search, group_id, scope)?;
        let total: i64 = count.build_query_scalar().fetch_one(&self.pool).await?;

        push_order_by(
            &mut builder,
            TENANT_COLUMNS,
            sort.as_ref(),
            "t.name ASC, t.id",
        );
        if sort.is_some() {
            builder.push(", t.id");
        }
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows =
            builder.build().fetch_all(&self.pool).await.map_err(|e| {
                AppError::Database(format!("Failed to list tenants hydrated: {}", e))
            })?;

        let items = rows
            .iter()
            .map(|row| {
                Ok(TenantListView {
                    id: row.try_get("id").map_err(|e| {
                        AppError::Database(format!("Failed to read tenant id: {}", e))
                    })?,
                    name: row.try_get("name").map_err(|e| {
                        AppError::Database(format!("Failed to read tenant name: {}", e))
                    })?,
                    slug: row.try_get("slug").ok(),
                    group_id: row.try_get("group_id").ok(),
                    group_name: row.try_get("group_name").ok(),
                    description: row
                        .try_get::<Option<String>, _>("description")
                        .ok()
                        .flatten(),
                })
            })
            .collect::<Result<Vec<TenantListView>, AppError>>()?;

        Ok((items, total))
    }

    async fn create(
        &self,
        tenant: &Tenant,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        self.create_with_secret_intents(tenant, Vec::new(), authorize)
            .await
    }

    async fn update(
        &self,
        tenant: &Tenant,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        self.update_with_secret_intents(tenant, Vec::new(), authorize)
            .await
    }

    async fn delete(
        &self,
        tenant_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        let _ = Self::locked_group(&mut transaction, tenant_id).await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                tenant_id,
                json!({"object_type": "tenancy.tenant"}),
            )
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "tenancy_tenant",
            tenant_id,
        )
        .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                tenant_id,
                json!({"object_type": "tenancy.tenant"}),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

impl SqlxTenantRepository {
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        super::super::extras::tag_repository::lock_tag_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    async fn locked_group(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<Uuid>, AppError> {
        sqlx::query_scalar("SELECT group_id FROM tenancy_tenant WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut **transaction)
            .await?
            .ok_or_else(|| AppError::NotFound("Tenant not found".into()))
    }

    async fn authorize_group(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        group_id: Option<Uuid>,
    ) -> Result<(), AppError> {
        if let Some(id) = group_id {
            let exists: Option<Uuid> =
                sqlx::query_scalar("SELECT id FROM tenancy_tenantgroup WHERE id = $1 FOR SHARE")
                    .bind(id)
                    .fetch_optional(&mut **transaction)
                    .await?;
            if exists.is_none() {
                return Err(AppError::Validation("Tenant group does not exist".into()));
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

    pub async fn update_with_secret_intents(
        &self,
        tenant: &Tenant,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = self.begin_mutation().await?;
        lock_field_intent_batch(&mut tx, &inputs).await?;
        let previous_group = Self::locked_group(&mut tx, tenant.id).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                tenant.id,
                json!({"object_type": "tenancy.tenant"}),
            )
            .await?;
        if previous_group != tenant.group_id {
            Self::authorize_group(&mut tx, authorize, tenant.group_id).await?;
        }
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                tenant.id,
                json!({"object_type": "tenancy.tenant"}),
            )
            .await?;
        let slug = tenant
            .slug
            .clone()
            .unwrap_or_else(|| derive_slug(&tenant.name));
        sqlx::query(
            r#"
            -- TenantPayload does not edit import/tagging-owned tags.
            UPDATE tenancy_tenant
            SET name = $2,
                slug = $3,
                group_id = $4,
                description = $5,
                comments = $6,
                custom_field_data = COALESCE($7, custom_field_data),
                external_id = COALESCE($8, external_id),
                piping_synced_at = COALESCE($9, piping_synced_at)
            WHERE id = $1
            "#,
        )
        .bind(tenant.id)
        .bind(&tenant.name)
        .bind(slug.as_str())
        .bind(tenant.group_id)
        .bind(tenant.description.as_deref().unwrap_or(""))
        .bind(tenant.comments.as_deref().unwrap_or(""))
        .bind(tenant.custom_fields.clone())
        .bind(tenant.external_id)
        .bind(tenant.piping_synced_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update tenant: {}", e)))?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut tx, inputs)
            .await?;
        if previous_group != tenant.group_id {
            Self::authorize_group(&mut tx, authorize, tenant.group_id).await?;
        }
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                tenant.id,
                json!({"object_type": "tenancy.tenant"}),
            )
            .await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn create_with_secret_intents(
        &self,
        tenant: &Tenant,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = self.begin_mutation().await?;
        lock_field_intent_batch(&mut tx, &inputs).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                tenant.id,
                json!({"object_type": "tenancy.tenant"}),
            )
            .await?;
        Self::authorize_group(&mut tx, authorize, tenant.group_id).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                tenant.id,
                json!({"object_type": "tenancy.tenant"}),
            )
            .await?;
        let slug = tenant
            .slug
            .clone()
            .unwrap_or_else(|| derive_slug(&tenant.name));
        sqlx::query(
            r#"
            INSERT INTO tenancy_tenant (
                id, custom_field_data, name, slug, description, comments,
                group_id, tags, external_id, piping_synced_at
            )
            VALUES ($1, COALESCE($2, '{}'::jsonb), $3, $4, $5, $6, $7, $8, $9, $10)
            "#,
        )
        .bind(tenant.id)
        .bind(tenant.custom_fields.clone())
        .bind(&tenant.name)
        .bind(slug.as_str())
        .bind(tenant.description.as_deref().unwrap_or(""))
        .bind(tenant.comments.as_deref().unwrap_or(""))
        .bind(tenant.group_id)
        .bind(&tenant.tags)
        .bind(tenant.external_id)
        .bind(tenant.piping_synced_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create tenant: {}", e)))?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut tx, inputs)
            .await?;
        Self::authorize_group(&mut tx, authorize, tenant.group_id).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                tenant.id,
                json!({"object_type": "tenancy.tenant"}),
            )
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
