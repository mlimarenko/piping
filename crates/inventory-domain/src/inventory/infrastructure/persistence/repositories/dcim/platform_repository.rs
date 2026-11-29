//! Platform repository — scoped reads and the canonical Platform writer.
//!
//! The collection read is filtered by the caller's typed Inventory row predicate
//! and the hydrated manufacturer label is only rendered for a Manufacturer row
//! the caller may read. Writes run in one READ COMMITTED transaction that
//! authorizes the locked original and the effective candidate, checks the actual
//! manufacturer reference on the same locked connection, and replays every
//! decision after the write.

use serde_json::json;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::super::SortSpec;
use super::manufacturer_repository::{MANUFACTURER_CONTENT_TYPE, manufacturer_policy_projection};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::shared::list_query::{ListColumn, WhereState, push_order_by, push_uuid_in};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// Canonical content-type token of a platform row.
pub const PLATFORM_CONTENT_TYPE: &str = "dcim.platform";

pub const PLATFORM_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "t.name", "inventory.platforms.columns.name"),
    ListColumn::sortable("slug", "t.slug", "inventory.platforms.columns.slug"),
    ListColumn::fk_filter(
        "manufacturer",
        "manufacturer_name",
        "manufacturer_id",
        "t.manufacturer_id",
        "manufacturers",
        "inventory.platforms.columns.manufacturer",
    ),
    ListColumn::sortable(
        "napalm_driver",
        "t.napalm_driver",
        "inventory.platforms.columns.napalmDriver",
    ),
    ListColumn::sortable(
        "description",
        "t.description",
        "inventory.platforms.columns.description",
    ),
];

/// Minimal representation of a `dcim_platform` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct PlatformRecord {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub manufacturer_id: Option<Uuid>,
    pub napalm_driver: Option<String>,
    pub description: Option<String>,
}

/// Hydrated list row for `dcim_platform` — includes the manufacturer name
/// resolved via LEFT JOIN for the collection list endpoint. The name is `None`
/// when the caller may not read that manufacturer; the structural id stays.
#[derive(Debug, Clone)]
pub struct PlatformListItem {
    pub record: PlatformRecord,
    pub manufacturer_name: Option<String>,
}

/// Input for creating a new `dcim_platform` row.
#[derive(Debug, Clone)]
pub struct NewPlatform {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub manufacturer_id: Option<Uuid>,
    pub napalm_driver: Option<String>,
    pub description: Option<String>,
}

/// Fields that may be updated on an existing `dcim_platform` row.
///
/// `None` means "leave the stored value": the current PUT contract cannot clear
/// `manufacturer_id` or `napalm_driver`.
#[derive(Debug, Clone)]
pub struct UpdatePlatform {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub manufacturer_id: Option<Uuid>,
    pub napalm_driver: Option<String>,
    pub description: Option<String>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait PlatformRepository: Send + Sync {
    /// The one platform read. `visibility` is the caller's typed Inventory row
    /// predicate; an internal metadata caller passes `None` deliberately.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<PlatformRecord>, AppError>;
    /// Hydrated collection read. `manufacturer_visibility` scopes the joined
    /// label: a manufacturer the caller cannot read contributes no name, while
    /// its structural id and the platform row stay visible.
    async fn list_hydrated(
        &self,
        manufacturer_id: Vec<Uuid>,
        search: Option<String>,
        sort: Option<SortSpec>,
        limit: Option<u32>,
        offset: Option<u32>,
        visibility: Option<&VisibilityPredicate>,
        manufacturer_visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<PlatformListItem>, i64), AppError>;
    async fn create(
        &self,
        new_platform: &NewPlatform,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<PlatformRecord, AppError>;
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdatePlatform,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<PlatformRecord>, AppError>;
    /// Atomic-authorization bulk insert: every candidate and every actual
    /// manufacturer reference is decided before the first insert in the same
    /// transaction. A refusal rolls the whole batch back; an insert conflict
    /// keeps the existing per-item error contract.
    async fn bulk_create(
        &self,
        items: &[NewPlatform],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<PlatformRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxPlatformRepository {
    pool: PgPool,
}

impl SqlxPlatformRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<PlatformRecord, AppError> {
        Ok(PlatformRecord {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read platform id: {}", e)))?,
            name: row
                .try_get("name")
                .map_err(|e| AppError::Database(format!("Failed to read platform name: {}", e)))?,
            slug: row
                .try_get("slug")
                .map_err(|e| AppError::Database(format!("Failed to read platform slug: {}", e)))?,
            manufacturer_id: row
                .try_get::<Option<Uuid>, _>("manufacturer_id")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read platform manufacturer_id: {}", e))
                })?,
            napalm_driver: row
                .try_get::<Option<String>, _>("napalm_driver")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read platform napalm_driver: {}", e))
                })?,
            description: row
                .try_get::<Option<String>, _>("description")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read platform description: {}", e))
                })?,
        })
    }

    fn platform_definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(PLATFORM_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("Platform content type is not registered".into()))
    }

    /// The exact policy projection: the canonical type only (this content type
    /// declares no additional attribute keys).
    fn projection() -> serde_json::Value {
        json!({"object_type": PLATFORM_CONTENT_TYPE})
    }

    /// The one canonical platform write transaction.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *transaction)
            .await?;
        crate::inventory::infrastructure::persistence::repositories::write_transaction::initialize(
            &mut transaction,
        )
        .await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    /// Lock and existence-check one actual manufacturer reference, then decide
    /// `Read` on its canonical persisted projection. The lock keeps the target
    /// row alive until commit.
    async fn authorize_manufacturer_reference(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        manufacturer_id: Option<Uuid>,
    ) -> Result<(), AppError> {
        let Some(manufacturer_id) = manufacturer_id else {
            return Ok(());
        };
        let exists: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM dcim_manufacturer WHERE id = $1 FOR SHARE")
                .bind(manufacturer_id)
                .fetch_optional(&mut **transaction)
                .await
                .map_err(crate::errors::classify_sqlx_error_owned)?;
        if exists.is_none() {
            return Err(AppError::Validation(
                "manufacturer_id reference does not exist".to_string(),
            ));
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Read,
                manufacturer_id,
                manufacturer_policy_projection(),
            )
            .await
    }

    async fn locked_platform(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<PlatformRecord>, AppError> {
        let row = sqlx::query(
            "SELECT t.id, t.name, t.slug, t.manufacturer_id, t.napalm_driver, t.description \
             FROM dcim_platform t WHERE t.id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    async fn stored_platform(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<PlatformRecord, AppError> {
        let row = sqlx::query(
            "SELECT t.id, t.name, t.slug, t.manufacturer_id, t.napalm_driver, t.description \
             FROM dcim_platform t WHERE t.id = $1",
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?
        .ok_or_else(|| AppError::NotFound("Platform not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Ids of manufacturers the caller may read, used to scope the joined label
    /// and its sort. `None` means the caller's read is unconditional.
    async fn readable_manufacturer_ids(
        &self,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<Vec<Uuid>>, AppError> {
        let Some(predicate) = visibility else {
            return Ok(None);
        };
        if predicate.is_always() {
            return Ok(None);
        }
        let definition = content_type::by_token(MANUFACTURER_CONTENT_TYPE).ok_or_else(|| {
            AppError::Internal("Manufacturer content type is not registered".into())
        })?;
        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT t.id FROM dcim_manufacturer t WHERE ");
        push_visibility_expr(
            &mut builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        let ids = builder
            .build_query_scalar::<Uuid>()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to scope manufacturer labels: {}", e))
            })?;
        Ok(Some(ids))
    }

    fn push_list_filters<'a>(
        builder: &mut QueryBuilder<Postgres>,
        search_pattern: Option<&'a str>,
        manufacturer_id: &[Uuid],
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let mut where_state = WhereState::new();
        push_uuid_in(
            builder,
            &mut where_state,
            "t.manufacturer_id",
            manufacturer_id,
        );
        if let Some(search_pattern) = search_pattern {
            where_state.and(builder);
            builder.push("(");
            builder.push_bind(search_pattern);
            builder.push("::text IS NULL OR t.name ILIKE ");
            builder.push_bind(search_pattern);
            builder.push(" OR t.slug ILIKE ");
            builder.push_bind(search_pattern);
            builder.push(")");
        }
        if let Some(predicate) = visibility {
            where_state.and(builder);
            push_visibility_expr(
                builder,
                predicate,
                &object_ref_visibility_columns(Self::platform_definition()?),
            );
        }
        Ok(())
    }
}

impl PlatformRepository for SqlxPlatformRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<PlatformRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(
            "SELECT t.id, t.name, t.slug, t.manufacturer_id, t.napalm_driver, t.description \
             FROM dcim_platform t WHERE t.id = ",
        );
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(
                &mut builder,
                predicate,
                &object_ref_visibility_columns(Self::platform_definition()?),
            );
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load platform: {}", e)))?;
        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_hydrated(
        &self,
        manufacturer_id: Vec<Uuid>,
        search: Option<String>,
        sort: Option<SortSpec>,
        limit: Option<u32>,
        offset: Option<u32>,
        visibility: Option<&VisibilityPredicate>,
        manufacturer_visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<PlatformListItem>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;
        let search_pattern = search.as_deref().map(|s| format!("%{}%", s));
        let readable_manufacturers = self
            .readable_manufacturer_ids(manufacturer_visibility)
            .await?;

        let mut builder = QueryBuilder::<Postgres>::new(
            r#"
            SELECT t.id, t.name, t.slug, t.manufacturer_id, t.napalm_driver, t.description,
                   CASE WHEN "#,
        );
        // A hidden manufacturer contributes no label: the name is NULL on that
        // row, and the scoped output column is also the manufacturer sort key,
        // so ordering never compares names the caller may not read.
        builder.push_bind(readable_manufacturers.clone());
        builder.push("::uuid[] IS NULL OR t.manufacturer_id = ANY(");
        builder.push_bind(readable_manufacturers);
        builder.push(
            "::uuid[]) THEN m.name ELSE NULL END AS manufacturer_name,
                   COUNT(*) OVER() AS total_count
            FROM dcim_platform t
            LEFT JOIN dcim_manufacturer m ON m.id = t.manufacturer_id
            ",
        );
        Self::push_list_filters(
            &mut builder,
            search_pattern.as_deref(),
            &manufacturer_id,
            visibility,
        )?;
        push_order_by(&mut builder, PLATFORM_COLUMNS, sort.as_ref(), "t.name");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);
        let rows =
            builder.build().fetch_all(&self.pool).await.map_err(|e| {
                AppError::Database(format!("Failed to list platforms hydrated: {}", e))
            })?;

        let total = match rows.first() {
            Some(row) => row.try_get::<i64, _>("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read platform total_count: {}", e))
            })?,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count_builder =
                    QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_platform t");
                Self::push_list_filters(
                    &mut count_builder,
                    search_pattern.as_deref(),
                    &manufacturer_id,
                    visibility,
                )?;
                count_builder
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|e| AppError::Database(format!("Failed to count platforms: {}", e)))?
            }
        };
        let items = rows
            .iter()
            .map(|row| {
                Ok::<PlatformListItem, AppError>(PlatformListItem {
                    record: Self::parse_row(row)?,
                    manufacturer_name: row.try_get("manufacturer_name").ok(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_platform: &NewPlatform,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<PlatformRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        Self::authorize_manufacturer_reference(
            &mut transaction,
            authorize,
            new_platform.manufacturer_id,
        )
        .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_platform.id,
                Self::projection(),
            )
            .await?;
        sqlx::query(
            r#"
            INSERT INTO dcim_platform (
                id, name, slug, manufacturer_id, napalm_driver, description,
                tags, custom_field_data, comments, level, lft, rght, tree_id
            )
            VALUES ($1, $2, $3, $4, $5, COALESCE($6, ''), '{}', '{}'::jsonb, '', 0, 0, 0, 0)
            "#,
        )
        .bind(new_platform.id)
        .bind(&new_platform.name)
        .bind(&new_platform.slug)
        .bind(new_platform.manufacturer_id)
        .bind(new_platform.napalm_driver.as_deref())
        .bind(new_platform.description.as_deref())
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create platform: {}", e)))?;
        // The insert and its FK/trigger waits can outlive the first decision;
        // replay the stored row's and the attached reference's authority.
        Self::authorize_manufacturer_reference(
            &mut transaction,
            authorize,
            new_platform.manufacturer_id,
        )
        .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_platform.id,
                Self::projection(),
            )
            .await?;
        let stored = Self::stored_platform(&mut transaction, new_platform.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdatePlatform,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<PlatformRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(original) = Self::locked_platform(&mut transaction, id).await? else {
            return Ok(None);
        };

        let name = changes.name.clone().unwrap_or(original.name);
        let slug = changes.slug.clone().unwrap_or(original.slug);
        let manufacturer_id = changes.manufacturer_id.or(original.manufacturer_id);
        let napalm_driver = if changes.napalm_driver.is_some() {
            changes.napalm_driver.clone()
        } else {
            original.napalm_driver
        };
        let description = if changes.description.is_some() {
            changes.description.clone()
        } else {
            original.description
        };

        // Only a newly attached manufacturer is an actual reference decision.
        if changes.manufacturer_id.is_some() && changes.manufacturer_id != original.manufacturer_id
        {
            Self::authorize_manufacturer_reference(
                &mut transaction,
                authorize,
                changes.manufacturer_id,
            )
            .await?;
        }
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        // The locked original and the effective candidate carry the same closed
        // projection for this type; both decide where the row is and where the
        // write would move it.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        sqlx::query(
            r#"
            UPDATE dcim_platform
            SET name = $2, slug = $3, manufacturer_id = $4, napalm_driver = $5, description = $6
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(&slug)
        .bind(manufacturer_id)
        .bind(napalm_driver.as_deref())
        .bind(description.as_deref())
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update platform: {}", e)))?;
        // Replay the effective row and any attached reference immediately
        // before commit; the update may have waited on a trigger or row lock.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        if changes.manufacturer_id.is_some() && changes.manufacturer_id != original.manufacturer_id
        {
            Self::authorize_manufacturer_reference(
                &mut transaction,
                authorize,
                changes.manufacturer_id,
            )
            .await?;
        }
        let stored = Self::stored_platform(&mut transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn bulk_create(
        &self,
        items: &[NewPlatform],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<PlatformRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        super::super::bulk_insert::prepare(&mut transaction).await?;
        // Every concrete candidate and every actual manufacturer reference is
        // decided in this transaction before the first insert. A refusal aborts
        // the batch; insert conflicts keep the per-item error contract.
        for item in items {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    item.id,
                    Self::projection(),
                )
                .await?;
            Self::authorize_manufacturer_reference(
                &mut transaction,
                authorize,
                item.manufacturer_id,
            )
            .await?;
        }
        let result = super::super::bulk_insert::execute_in_transaction(
            &mut transaction,
            items,
            |connection, item| {
                Box::pin(async move {
                    sqlx::query(
                        r#"
                INSERT INTO dcim_platform (
                    id, name, slug, manufacturer_id, napalm_driver, description,
                    tags, custom_field_data, comments, level, lft, rght, tree_id
                )
                VALUES ($1, $2, $3, $4, $5, COALESCE($6, ''), '{}', '{}'::jsonb, '', 0, 0, 0, 0)
                "#,
                    )
                    .bind(item.id)
                    .bind(&item.name)
                    .bind(&item.slug)
                    .bind(item.manufacturer_id)
                    .bind(item.napalm_driver.as_deref())
                    .bind(item.description.as_deref())
                    .execute(connection)
                    .await
                    .map_err(|error| {
                        format!("Failed to insert platform '{}': {error}", item.name)
                    })?;

                    Ok(PlatformRecord {
                        id: item.id,
                        name: item.name.clone(),
                        slug: item.slug.clone(),
                        manufacturer_id: item.manufacturer_id,
                        napalm_driver: item.napalm_driver.clone(),
                        description: item.description.clone(),
                    })
                })
            },
        )
        .await?;
        // Replay every decision taken for the batch before commit.
        for item in items {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    item.id,
                    Self::projection(),
                )
                .await?;
            Self::authorize_manufacturer_reference(
                &mut transaction,
                authorize,
                item.manufacturer_id,
            )
            .await?;
        }
        transaction.commit().await?;
        Ok(result)
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        // The DELETE contract advertises 404; deleting an absent row must not
        // silently answer 204.
        if Self::locked_platform(&mut transaction, id).await?.is_none() {
            return Err(AppError::NotFound(format!("Platform '{id}' not found")));
        }
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_platform",
            id,
        )
        .await?;
        // The guard scans and locks consumers after the first decision;
        // re-authorize the same identity immediately before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
