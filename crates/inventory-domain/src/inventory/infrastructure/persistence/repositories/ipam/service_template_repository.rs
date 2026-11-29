//! Service template repository — typed read scope and transaction-bound writers
//! over `ipam_servicetemplate`.
//!
//! `ipam.servicetemplate` is a registered coarse public type: its closed policy
//! projection is the `object_type` discriminator and the registry declares no
//! attribute keys. The row has no references at all, so a write decides only its
//! own object identity.

use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::ServiceTemplate;
use crate::inventory::domain::ipam::service::validate_port_mappings;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a service template row.
pub const SERVICE_TEMPLATE_CONTENT_TYPE: &str = "ipam.servicetemplate";

/// The row predicate of `ipam.servicetemplate`, a registered coarse public type
/// with empty declared keys.
const SERVICE_TEMPLATE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "ipam_servicetemplate.id",
    object_type: "'ipam.servicetemplate'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

pub const SERVICE_TEMPLATE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "name", "inventory.resources.fields.name"),
    ListColumn::sortable(
        "port_mappings",
        "port_mappings",
        "inventory.resources.fields.portMappings",
    ),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.resources.fields.description",
    ),
    ListColumn::sortable(
        "comments",
        "comments",
        "inventory.resources.fields.comments",
    ),
];

const SERVICE_TEMPLATE_ROW_COLUMNS: &str =
    "id, name, port_mappings, description, comments, custom_field_data";

#[derive(Debug, Clone, Default)]
pub struct ServiceTemplateFilter {
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
}

fn service_template_policy_attributes() -> Value {
    json!({ "object_type": SERVICE_TEMPLATE_CONTENT_TYPE })
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ServiceTemplateRepository: Send + Sync {
    /// The one service-template detail read: the caller's typed Inventory row
    /// predicate decides the row.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ServiceTemplate>, AppError>;
    /// The filtered candidate set of one page; the page, its total and an empty
    /// page all describe the same visible set.
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: ServiceTemplateFilter,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<ServiceTemplate>, i64), AppError>;
    /// Insert one template, decided by the canonical authorizer on the candidate.
    async fn create(
        &self,
        item: &ServiceTemplate,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
    /// Apply the payload to the locked row. `false` means the row is missing.
    async fn update(
        &self,
        item: &ServiceTemplate,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<bool, AppError>;
    /// Delete the locked row. `false` means the row is missing.
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<bool, AppError>;
}

#[derive(Clone)]
pub struct SqlxServiceTemplateRepository {
    pool: PgPool,
}

impl SqlxServiceTemplateRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<ServiceTemplate, AppError> {
        Ok(ServiceTemplate {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read ipam_servicetemplate id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read ipam_servicetemplate name: {}", e))
            })?,
            port_mappings: row.try_get("port_mappings").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read ipam_servicetemplate port_mappings: {}",
                    e
                ))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read ipam_servicetemplate description: {}",
                    e
                ))
            })?,
            comments: row.try_get("comments").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read ipam_servicetemplate comments: {}",
                    e
                ))
            })?,
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
        })
    }

    /// The one canonical service-template write transaction: READ COMMITTED with
    /// the shared membership and graph locks every native Inventory writer takes.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *transaction)
            .await?;
        crate::inventory::application::tag_authorization::authorize_native_memberships(
            &mut transaction,
        )
        .await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    async fn insert_row(
        connection: &mut PgConnection,
        item: &ServiceTemplate,
    ) -> Result<(), AppError> {
        let port_mappings = validate_port_mappings(&item.port_mappings)?;
        sqlx::query(
            r#"
            INSERT INTO ipam_servicetemplate (
                id, custom_field_data, name, port_mappings, description, comments
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5)
            "#,
        )
        .bind(item.id)
        .bind(&item.name)
        .bind(&port_mappings)
        .bind(&item.description)
        .bind(&item.comments)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create ipam_servicetemplate: {}", e)))?;
        Ok(())
    }

    /// Lock the persisted row the payload replaces; the returned flag is whether
    /// it exists.
    async fn lock_row(connection: &mut PgConnection, id: Uuid) -> Result<bool, AppError> {
        let locked: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM ipam_servicetemplate WHERE id = $1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *connection)
                .await
                .map_err(|e| {
                    AppError::Database(format!("Failed to lock ipam_servicetemplate: {}", e))
                })?;
        Ok(locked.is_some())
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        filter: &ServiceTemplateFilter,
        visibility: Option<&VisibilityPredicate>,
    ) {
        // `WhereState::new` owns the keyword, so an empty filter set cannot emit
        // a dangling `WHERE`.
        let mut where_state = WhereState::new();
        if let Some(predicate) = visibility {
            where_state.and(builder);
            push_visibility_expr(builder, predicate, &SERVICE_TEMPLATE_VISIBILITY_COLUMNS);
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &["name", "port_mappings", "description", "comments"],
            filter.search.as_deref(),
        );
    }

    async fn count_filtered(
        &self,
        filter: &ServiceTemplateFilter,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<i64, AppError> {
        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM ipam_servicetemplate");
        Self::push_list_filters(&mut builder, filter, visibility);
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to count ipam_servicetemplates: {}", e))
            })
    }
}

impl ServiceTemplateRepository for SqlxServiceTemplateRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ServiceTemplate>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder
            .push(SERVICE_TEMPLATE_ROW_COLUMNS)
            .push(" FROM ipam_servicetemplate WHERE id = ")
            .push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(
                &mut builder,
                predicate,
                &SERVICE_TEMPLATE_VISIBILITY_COLUMNS,
            );
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to load ipam_servicetemplate: {}", e))
            })?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: ServiceTemplateFilter,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<ServiceTemplate>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::new("SELECT ");
        builder
            .push(SERVICE_TEMPLATE_ROW_COLUMNS)
            .push(", COUNT(*) OVER() AS total_count FROM ipam_servicetemplate");
        Self::push_list_filters(&mut builder, &filter, visibility);
        push_order_by(
            &mut builder,
            SERVICE_TEMPLATE_COLUMNS,
            filter.sort.as_ref(),
            "name",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!("Failed to list ipam_servicetemplates: {}", e))
        })?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read ipam_servicetemplate total_count: {}",
                    e
                ))
            })?,
            None => self.count_filtered(&filter, visibility).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<ServiceTemplate>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        item: &ServiceTemplate,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                service_template_policy_attributes(),
            )
            .await?;
        Self::insert_row(transaction.as_mut(), item).await?;
        // The insert and its trigger waits can outlive the first decision;
        // replay the stored identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                service_template_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn update(
        &self,
        item: &ServiceTemplate,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<bool, AppError> {
        let port_mappings = validate_port_mappings(&item.port_mappings)?;
        let mut transaction = self.begin_mutation().await?;
        if !Self::lock_row(transaction.as_mut(), item.id).await? {
            return Ok(false);
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                item.id,
                service_template_policy_attributes(),
            )
            .await?;
        sqlx::query(
            r#"
            UPDATE ipam_servicetemplate
            SET name = $2, port_mappings = $3, description = $4, comments = $5
            WHERE id = $1
            "#,
        )
        .bind(item.id)
        .bind(&item.name)
        .bind(&port_mappings)
        .bind(&item.description)
        .bind(&item.comments)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update ipam_servicetemplate: {}", e)))?;
        // Replay immediately before commit; the write may have waited on a row
        // lock.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                item.id,
                service_template_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(true)
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<bool, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let exists = Self::lock_row(transaction.as_mut(), id).await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                service_template_policy_attributes(),
            )
            .await?;
        if exists {
            // The shared guard reports an inbound block instead of detaching the
            // referencing rows.
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                "ipam_servicetemplate",
                id,
            )
            .await?;
        }
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                service_template_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(exists)
    }
}
