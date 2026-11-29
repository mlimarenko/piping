use std::sync::Arc;

use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use super::super::repository::ClusterFilter;
use super::super::repository::ClusterRepository;
use crate::access_control::domain::Action;
use crate::access_control::domain::VisibilityPredicate;
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::inventory::domain::{Cluster, ClusterListView};
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::{
    push_visibility_and, push_visibility_expr,
};
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::{
    ListColumn, WhereState, push_custom_field_filters, push_id_filter, push_order_by,
    push_string_in, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use serde_json::json;

#[derive(Clone)]
pub struct SqlxClusterRepository {
    pool: PgPool,
}

/// Canonical content-type token of a cluster row.
pub const CLUSTER_CONTENT_TYPE: &str = "virtualization.cluster";

pub const CLUSTER_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "t.name", "inventory.clusters.columns.name"),
    ListColumn::enum_filter(
        "status",
        "t.status",
        "t.status",
        "inventory.clusters.columns.status",
    ),
    ListColumn::fk_filter(
        "cluster_type",
        "ct.name",
        "cluster_type_id",
        "t.type_id",
        "Cluster Types",
        "inventory.clusters.columns.clusterType",
    ),
    ListColumn::fk_filter(
        "cluster_group",
        "cg.name",
        "cluster_group_id",
        "t.group_id",
        "Cluster Groups",
        "inventory.clusters.columns.clusterGroup",
    ),
    ListColumn::fk_filter(
        "site",
        "s.name",
        "site_id",
        "t._site_id",
        "Sites",
        "inventory.clusters.columns.site",
    ),
    ListColumn::fk_filter(
        "tenant",
        "tn.name",
        "tenant_id",
        "t.tenant_id",
        "Tenants",
        "inventory.clusters.columns.tenant",
    ),
    ListColumn::sortable(
        "description",
        "t.description",
        "inventory.clusters.columns.description",
    ),
    ListColumn::sortable(
        "comments",
        "t.comments",
        "inventory.clusters.columns.comments",
    ),
];

impl SqlxClusterRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_cluster_row(row: &PgRow) -> Result<Cluster, AppError> {
        Ok(Cluster {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read cluster id: {}", e)))?,
            external_id: row.try_get::<Option<i64>, _>("external_id").map_err(|e| {
                AppError::Database(format!("Failed to read cluster external_id: {}", e))
            })?,
            name: row
                .try_get("name")
                .map_err(|e| AppError::Database(format!("Failed to read cluster name: {}", e)))?,
            site_id: row.try_get("_site_id").ok(),
            tenant_id: row.try_get("tenant_id").map_err(|e| {
                AppError::Database(format!("Failed to read cluster tenant_id: {}", e))
            })?,
            cluster_type_id: row.try_get("type_id").ok(),
            cluster_group_id: row.try_get("group_id").ok(),
            status: row.try_get("status").ok(),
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
                    AppError::Database(format!("Failed to read cluster piping_synced_at: {}", e))
                })?,
        })
    }

    async fn count_hydrated(
        &self,
        filter: &ClusterFilter,
        search: Option<&str>,
    ) -> Result<i64, AppError> {
        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM virtualization_cluster t");
        Self::push_hydrated_filters(&mut builder, filter, search)?;
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count clusters: {}", e)))
    }

    /// The filtered candidate set of one cluster read: explicit filters, the
    /// caller's typed row predicate and the search term, always before the page,
    /// its count or its ordering.
    fn push_hydrated_filters(
        builder: &mut QueryBuilder<Postgres>,
        filter: &ClusterFilter,
        search: Option<&str>,
    ) -> Result<(), AppError> {
        let has_filter = filter.ids.is_some()
            || !filter.cluster_type_id.is_empty()
            || !filter.cluster_group_id.is_empty()
            || !filter.site_id.is_empty()
            || !filter.tenant_id.is_empty()
            || !filter.status.is_empty()
            || !filter.custom_fields.is_empty()
            // The typed row scope is a filter in its own right: without it an
            // unfiltered GET would return denied rows and an unfiltered total.
            || filter.visibility.is_some()
            || search.is_some();
        if !has_filter {
            return Ok(());
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();

        push_id_filter(builder, &mut where_state, "t.id", filter.ids.as_deref());

        push_uuid_in(
            builder,
            &mut where_state,
            "t.type_id",
            &filter.cluster_type_id,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            "t.group_id",
            &filter.cluster_group_id,
        );
        push_uuid_in(builder, &mut where_state, "t._site_id", &filter.site_id);
        push_uuid_in(builder, &mut where_state, "t.tenant_id", &filter.tenant_id);
        push_string_in(builder, &mut where_state, "t.status", &filter.status);
        push_custom_field_filters(
            builder,
            &mut where_state,
            "t.custom_field_data",
            "t.id",
            &filter.custom_fields,
            |builder| {
                builder.push("TRUE");
            },
        );

        // Row scope first: the same predicate filters the visible set, its
        // search matches and its total.
        if let Some(predicate) = filter.visibility.as_ref() {
            let definition = content_type::by_token(CLUSTER_CONTENT_TYPE).ok_or_else(|| {
                AppError::Internal("Cluster content type is not registered".into())
            })?;
            where_state.and(builder);
            push_visibility_expr(
                builder,
                predicate,
                &object_ref_visibility_columns(definition),
            );
        }

        if let Some(search_term) = search {
            where_state.and(builder);
            builder.push("t.name ILIKE ");
            builder.push_bind(search_term.to_owned());
        }
        Ok(())
    }
}

impl ClusterRepository for SqlxClusterRepository {
    async fn get_by_id(
        &self,
        cluster_id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<Cluster>, AppError> {
        let definition = content_type::by_token(CLUSTER_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("Cluster content type is not registered".into()))?;
        let mut builder = QueryBuilder::<Postgres>::new(
            "SELECT t.id, t.external_id, t.name, t._site_id, t.tenant_id, t.type_id, t.group_id, \
             t.status, t.description, t.comments, t.tags, t.custom_field_data, t.piping_synced_at \
             FROM virtualization_cluster t WHERE t.id = ",
        );
        builder.push_bind(cluster_id);
        if let Some(predicate) = visibility {
            push_visibility_and(
                &mut builder,
                predicate,
                &object_ref_visibility_columns(definition),
            );
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load cluster: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_cluster_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<Cluster>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let rows = sqlx::query(
            r#"
            SELECT id, external_id, name, _site_id, tenant_id, type_id, group_id, status,
                   description, comments, tags, custom_field_data, piping_synced_at,
                   COUNT(*) OVER() AS total_count
            FROM virtualization_cluster
            ORDER BY name
            LIMIT $1 OFFSET $2
            "#,
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to list clusters: {}", e)))?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read cluster total_count: {}", e))
            })?,
            None => sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM virtualization_cluster")
                .fetch_one(&self.pool)
                .await
                .map_err(|e| AppError::Database(format!("Failed to count clusters: {}", e)))?,
        };
        let items = rows
            .iter()
            .map(Self::parse_cluster_row)
            .collect::<Result<Vec<Cluster>, AppError>>()?;
        Ok((items, total))
    }

    async fn list_hydrated(
        &self,
        filter: ClusterFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
    ) -> Result<(Vec<ClusterListView>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new(
            r#"
            SELECT t.id, t.external_id, t.name, t._site_id, t.tenant_id, t.type_id, t.group_id,
                   t.status, t.description, t.comments, t.tags, t.custom_field_data,
                   t.piping_synced_at,
                   ct.name AS cluster_type_name,
                   cg.name AS cluster_group_name,
                   s.name AS site_name,
                   tn.name AS tenant_name,
                   COUNT(*) OVER() AS total_count
            FROM virtualization_cluster t
            "#,
        );

        push_scoped_label_join(
            &mut builder,
            " LEFT JOIN virtualization_clustertype ct ON ct.id = t.type_id",
            "virtualization.clustertype",
            "ct",
            filter.labels.cluster_type.as_ref(),
        )?;
        push_scoped_label_join(
            &mut builder,
            " LEFT JOIN virtualization_clustergroup cg ON cg.id = t.group_id",
            "virtualization.clustergroup",
            "cg",
            filter.labels.cluster_group.as_ref(),
        )?;
        push_scoped_label_join(
            &mut builder,
            " LEFT JOIN dcim_site s ON s.id = t._site_id",
            "dcim.site",
            "s",
            filter.labels.site.as_ref(),
        )?;
        push_scoped_label_join(
            &mut builder,
            " LEFT JOIN tenancy_tenant tn ON tn.id = t.tenant_id",
            "tenancy.tenant",
            "tn",
            filter.labels.tenant.as_ref(),
        )?;

        Self::push_hydrated_filters(&mut builder, &filter, search)?;

        push_order_by(
            &mut builder,
            CLUSTER_COLUMNS,
            filter.sort.as_ref(),
            "t.name",
        );
        builder.push(", t.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows =
            builder.build().fetch_all(&self.pool).await.map_err(|e| {
                AppError::Database(format!("Failed to list clusters hydrated: {}", e))
            })?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read cluster total_count: {}", e))
            })?,
            None => self.count_hydrated(&filter, search).await?,
        };

        let items = rows
            .iter()
            .map(|row| {
                Ok(ClusterListView {
                    record: Self::parse_cluster_row(row)?,
                    cluster_type_name: row.try_get("cluster_type_name").ok(),
                    cluster_group_name: row.try_get("cluster_group_name").ok(),
                    site_name: row.try_get("site_name").ok(),
                    tenant_name: row.try_get("tenant_name").ok(),
                })
            })
            .collect::<Result<Vec<ClusterListView>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        cluster: &Cluster,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Cluster, AppError> {
        self.create_with_secret_intents(cluster, inputs, authorize)
            .await
    }

    async fn update(
        &self,
        cluster: &Cluster,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Cluster, AppError> {
        self.update_with_secret_intents(cluster, inputs, authorize)
            .await
    }

    async fn delete(
        &self,
        cluster_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        let original = Self::locked_cluster(&mut transaction, cluster_id).await?;
        let projection = Self::projection(&original);
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                cluster_id,
                projection.clone(),
            )
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "virtualization_cluster",
            cluster_id,
        )
        .await?;
        // Replay the CURRENT decision after the SQL: authority revoked or a token
        // narrowed while the writer waited must not survive the delete.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, cluster_id, projection)
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

impl SqlxClusterRepository {
    /// The one canonical cluster write transaction: READ COMMITTED, native tag
    /// membership, the hardware graph lock and the field catalog, all on the
    /// connection that later holds the row lock.
    async fn begin_mutation(&self) -> Result<sqlx::Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        super::super::extras::tag_repository::lock_tag_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// Load and lock the persisted row the update/delete decisions are made on.
    /// Missing is reported exactly like an absent cluster.
    async fn locked_cluster(
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        cluster_id: Uuid,
    ) -> Result<Cluster, AppError> {
        let row = sqlx::query(
            "SELECT id, external_id, name, _site_id, tenant_id, type_id, group_id, status, \
             description, comments, tags, custom_field_data, piping_synced_at \
             FROM virtualization_cluster WHERE id = $1 FOR UPDATE",
        )
        .bind(cluster_id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock cluster: {}", e)))?
        .ok_or_else(|| AppError::NotFound("Cluster not found".to_string()))?;
        Self::parse_cluster_row(&row)
    }

    /// The exact policy projection of a cluster: canonical content type plus the
    /// declared `tenant_id` facet, present as JSON null when there is no tenant.
    fn projection(cluster: &Cluster) -> serde_json::Value {
        json!({
            "object_type": CLUSTER_CONTENT_TYPE,
            "tenant_id": cluster.tenant_id,
        })
    }

    /// Authorize one newly attached reference row for Read on its OWN persisted
    /// identity, locked `FOR SHARE` first so authority is decided on the row that
    /// will actually be referenced.
    async fn authorize_reference(
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        table: &'static str,
        token: &'static str,
        id: Uuid,
        label: &'static str,
    ) -> Result<(), AppError> {
        // Lock the row that will actually be referenced, then project THAT row:
        // the canonical registry declares which attributes the type supplies, so
        // the authorizer receives the real stored facets (site tenant/status,
        // tenant/type/group object_type) and a declared key the row cannot
        // supply fails closed instead of weakening a policy constraint.
        let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
        query
            .push(table)
            .push(" t WHERE t.id = ")
            .push_bind(id)
            .push(" FOR SHARE");
        let row: Option<serde_json::Value> = query
            .build_query_scalar()
            .fetch_optional(&mut **transaction)
            .await?;
        let row = row.ok_or_else(|| AppError::Validation(format!("{label} does not exist")))?;
        let declared = content_type::inventory_type_attribute_keys(token).ok_or_else(|| {
            AppError::Internal(format!("Reference type {token} has no inventory policy"))
        })?;
        let mut attributes = serde_json::Map::new();
        attributes.insert("object_type".to_string(), json!(token));
        for key in declared {
            let value = row.get(*key).ok_or_else(|| {
                AppError::Internal(format!(
                    "Reference projection of {token} omits declared key {key}"
                ))
            })?;
            attributes.insert((*key).to_string(), value.clone());
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Read,
                id,
                serde_json::Value::Object(attributes),
            )
            .await
    }

    async fn authorize_changed_references(
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        previous: Option<&Cluster>,
        candidate: &Cluster,
    ) -> Result<(), AppError> {
        let changed = |previous_value: Option<Uuid>, value: Option<Uuid>| {
            previous.is_none() || previous_value != value
        };
        let type_id = candidate
            .cluster_type_id
            .ok_or_else(|| AppError::Validation("Cluster type is required".to_string()))?;
        if changed(previous.and_then(|row| row.cluster_type_id), Some(type_id)) {
            Self::authorize_reference(
                transaction,
                authorize,
                "virtualization_clustertype",
                "virtualization.clustertype",
                type_id,
                "Cluster type",
            )
            .await?;
        }
        if let Some(group_id) = candidate.cluster_group_id
            && changed(
                previous.and_then(|row| row.cluster_group_id),
                Some(group_id),
            )
        {
            Self::authorize_reference(
                transaction,
                authorize,
                "virtualization_clustergroup",
                "virtualization.clustergroup",
                group_id,
                "Cluster group",
            )
            .await?;
        }
        if let Some(site_id) = candidate.site_id
            && changed(previous.and_then(|row| row.site_id), Some(site_id))
        {
            Self::authorize_reference(
                transaction,
                authorize,
                "dcim_site",
                "dcim.site",
                site_id,
                "Site",
            )
            .await?;
        }
        if let Some(tenant_id) = candidate.tenant_id
            && changed(previous.and_then(|row| row.tenant_id), Some(tenant_id))
        {
            Self::authorize_reference(
                transaction,
                authorize,
                "tenancy_tenant",
                "tenancy.tenant",
                tenant_id,
                "Tenant",
            )
            .await?;
        }
        Ok(())
    }

    /// The stored row read INSIDE the writer's transaction, so the response
    /// carries persisted values (import tags, CF, external metadata) rather than
    /// payload defaults.
    async fn stored_cluster(
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        cluster_id: Uuid,
    ) -> Result<Cluster, AppError> {
        let row = sqlx::query(
            "SELECT id, external_id, name, _site_id, tenant_id, type_id, group_id, status, \
             description, comments, tags, custom_field_data, piping_synced_at \
             FROM virtualization_cluster WHERE id = $1",
        )
        .bind(cluster_id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to reload cluster: {}", e)))?
        .ok_or_else(|| AppError::NotFound("Cluster not found".to_string()))?;
        Self::parse_cluster_row(&row)
    }

    pub async fn update_with_secret_intents(
        &self,
        cluster: &Cluster,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Cluster, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let type_id = cluster
            .cluster_type_id
            .ok_or_else(|| AppError::Validation("Cluster type is required".to_string()))?;
        let mut tx = self.begin_mutation().await?;
        lock_field_intent_batch(&mut tx, &inputs).await?;
        let original = Self::locked_cluster(&mut tx, cluster.id).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                cluster.id,
                Self::projection(&original),
            )
            .await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                cluster.id,
                Self::projection(cluster),
            )
            .await?;
        Self::authorize_changed_references(&mut tx, authorize, Some(&original), cluster).await?;
        sqlx::query(
            r#"
            -- The cluster payload does not edit tags, and external/piping metadata
            -- belongs to the import owner: an omitted payload field must never
            -- reset a stored value.
            UPDATE virtualization_cluster
            SET name = $2,
                _site_id = $3,
                tenant_id = $4,
                type_id = $5,
                group_id = $6,
                status = COALESCE($7, status),
                description = $8,
                comments = $9,
                custom_field_data = COALESCE($10, custom_field_data),
                external_id = COALESCE($11, external_id),
                piping_synced_at = COALESCE($12, piping_synced_at)
            WHERE id = $1
            "#,
        )
        .bind(cluster.id)
        .bind(&cluster.name)
        .bind(cluster.site_id)
        .bind(cluster.tenant_id)
        .bind(type_id)
        .bind(cluster.cluster_group_id)
        .bind(cluster.status.as_deref().unwrap_or("active"))
        .bind(cluster.description.as_deref().unwrap_or(""))
        .bind(cluster.comments.as_deref().unwrap_or(""))
        .bind(cluster.custom_fields.clone())
        .bind(cluster.external_id)
        .bind(cluster.piping_synced_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update cluster: {}", e)))?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut tx, inputs)
            .await?;
        Self::authorize_changed_references(&mut tx, authorize, Some(&original), cluster).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                cluster.id,
                Self::projection(cluster),
            )
            .await?;
        let stored = Self::stored_cluster(&mut tx, cluster.id).await?;
        tx.commit().await?;
        Ok(stored)
    }

    pub async fn create_with_secret_intents(
        &self,
        cluster: &Cluster,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Cluster, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let type_id = cluster
            .cluster_type_id
            .ok_or_else(|| AppError::Validation("Cluster type is required".to_string()))?;
        let mut tx = self.begin_mutation().await?;
        lock_field_intent_batch(&mut tx, &inputs).await?;
        let projection = Self::projection(cluster);
        authorize
            .authorize(tx.as_mut(), Action::Create, cluster.id, projection.clone())
            .await?;
        Self::authorize_changed_references(&mut tx, authorize, None, cluster).await?;
        sqlx::query(
            r#"
            INSERT INTO virtualization_cluster (
                id, custom_field_data, name, comments, type_id, status,
                description, group_id, tenant_id, _site_id, tags, external_id,
                piping_synced_at
            )
            VALUES (
                $1, COALESCE($2, '{}'::jsonb), $3, $4, $5, $6, $7, $8, $9, $10,
                $11, $12, $13
            )
            "#,
        )
        .bind(cluster.id)
        .bind(cluster.custom_fields.clone())
        .bind(&cluster.name)
        .bind(cluster.comments.as_deref().unwrap_or(""))
        .bind(type_id)
        .bind(cluster.status.as_deref().unwrap_or("active"))
        .bind(cluster.description.as_deref().unwrap_or(""))
        .bind(cluster.cluster_group_id)
        .bind(cluster.tenant_id)
        .bind(cluster.site_id)
        .bind(&cluster.tags)
        .bind(cluster.external_id)
        .bind(cluster.piping_synced_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create cluster: {}", e)))?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut tx, inputs)
            .await?;
        Self::authorize_changed_references(&mut tx, authorize, None, cluster).await?;
        authorize
            .authorize(tx.as_mut(), Action::Create, cluster.id, projection)
            .await?;
        let stored = Self::stored_cluster(&mut tx, cluster.id).await?;
        tx.commit().await?;
        Ok(stored)
    }
}

/// One label join. A hidden label row is withheld by a correlated `EXISTS` over
/// the canonical per-type projection (the same column map the object-reference
/// resolver uses), so only the LABEL disappears while the cluster row stays
/// governed by its own read predicate. Structural FK columns are untouched.
fn push_scoped_label_join(
    builder: &mut QueryBuilder<Postgres>,
    join: &'static str,
    token: &'static str,
    join_alias: &'static str,
    predicate: Option<&VisibilityPredicate>,
) -> Result<(), AppError> {
    builder.push(join);
    let Some(predicate) = predicate.filter(|predicate| !predicate.is_always()) else {
        return Ok(());
    };
    let definition = content_type::by_token(token).ok_or_else(|| {
        AppError::Internal(format!("Cluster label type {token} is not registered"))
    })?;
    builder
        .push(" AND EXISTS (SELECT 1 FROM ")
        .push(definition.table)
        .push(" t WHERE t.id = ")
        .push(join_alias)
        .push(".id AND ");
    push_visibility_expr(
        builder,
        predicate,
        &object_ref_visibility_columns(definition),
    );
    builder.push(")");
    Ok(())
}
