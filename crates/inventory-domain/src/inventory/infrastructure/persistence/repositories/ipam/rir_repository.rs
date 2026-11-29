//! RIR repository — full CRUD over `ipam_rir`.
//!
//! Reads carry the caller's typed Inventory row predicate, so the page, its
//! total, an empty page and the detail describe one visible set. Every mutation
//! is decided on the locked persisted row by [`InventoryMutationAuthorizer`]
//! inside the one write transaction that also applies the write.

use std::collections::HashSet;

use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_string_in,
    push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// Canonical content-type token of a RIR row.
pub const RIR_CONTENT_TYPE: &str = "ipam.rir";

pub const RIR_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "t.name", "inventory.resources.fields.name"),
    ListColumn::sortable("slug", "t.slug", "inventory.resources.fields.slug"),
    ListColumn::enum_filter(
        "is_private",
        "t.is_private",
        "t.is_private",
        "inventory.resources.fields.isPrivate",
    ),
    ListColumn::sortable(
        "description",
        "t.description",
        "inventory.resources.fields.description",
    ),
    ListColumn::fk_filter(
        "owner",
        "t.owner_id",
        "owner_id",
        "t.owner_id",
        "users",
        "inventory.resources.fields.owner",
    ),
];

/// The row projection shared by the list page, the detail read and the locked
/// preimage/stored result of a write. Under the `t` alias the typed predicate
/// compiler, the search and the ordering all name the same row.
const ROW_COLUMNS: &str = "t.id, t.external_id, t.name, t.slug, t.is_private, t.description, \
     t.owner_id, t.tags, t.custom_field_data, t.piping_synced_at";

/// Representation of an `ipam_rir` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct RirRecord {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub name: String,
    pub slug: String,
    pub is_private: bool,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
    pub custom_fields: Option<serde_json::Value>,
    pub piping_synced_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Input for creating a new `ipam_rir` row.
#[derive(Debug, Clone)]
pub struct NewRir {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub is_private: bool,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
}

/// Fields that may be updated on an existing `ipam_rir` row.
#[derive(Debug, Clone)]
pub struct UpdateRir {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub is_private: Option<bool>,
    pub description: Option<String>,
}

/// Selection, paging and ordering for the RIR collection, plus the caller's
/// typed Inventory row predicate.
pub struct RirListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub is_private: &'a [String],
    pub owner_ids: &'a [Uuid],
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    pub visibility: Option<&'a VisibilityPredicate>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait RirRepository: Send + Sync {
    /// The one RIR read. `visibility` is the caller's typed Inventory row
    /// predicate; an internal metadata caller passes `None` deliberately.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<RirRecord>, AppError>;
    /// The filtered candidate set of one RIR page. The caller's typed row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list(&self, params: RirListParams<'_>) -> Result<(Vec<RirRecord>, i64), AppError>;
    /// Insert one RIR, decided by the canonical authorizer on the candidate row.
    async fn create(
        &self,
        new_rir: &NewRir,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<RirRecord, AppError>;
    /// Replace the payload's own columns on the locked row. Tags, the owner and
    /// the import metadata belong to other owners and are never reset here.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateRir,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<RirRecord>, AppError>;
    /// Atomic-authorization bulk insert: every candidate is decided before the
    /// first insert in the same transaction. A refusal rolls the whole batch
    /// back; an insert conflict keeps the existing per-item error contract.
    async fn bulk_create(
        &self,
        items: &[NewRir],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<RirRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxRirRepository {
    pool: PgPool,
}

impl SqlxRirRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<RirRecord, AppError> {
        Ok(RirRecord {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read rir id: {}", e)))?,
            external_id: row.try_get::<Option<i64>, _>("external_id").map_err(|e| {
                AppError::Database(format!("Failed to read rir external_id: {}", e))
            })?,
            name: row
                .try_get("name")
                .map_err(|e| AppError::Database(format!("Failed to read rir name: {}", e)))?,
            slug: row
                .try_get("slug")
                .map_err(|e| AppError::Database(format!("Failed to read rir slug: {}", e)))?,
            is_private: row
                .try_get("is_private")
                .map_err(|e| AppError::Database(format!("Failed to read rir is_private: {}", e)))?,
            description: row
                .try_get::<Option<String>, _>("description")
                .ok()
                .flatten(),
            owner_id: row
                .try_get::<Option<Uuid>, _>("owner_id")
                .map_err(|e| AppError::Database(format!("Failed to read rir owner_id: {}", e)))?,
            tags: row.try_get::<Vec<String>, _>("tags").unwrap_or_default(),
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
            piping_synced_at: row
                .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("piping_synced_at")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read rir piping_synced_at: {}", e))
                })?,
        })
    }

    fn rir_definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(RIR_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("RIR content type is not registered".into()))
    }

    /// The exact policy projection: `ipam.rir` is a registered coarse public
    /// type, so its closed projection is the `object_type` discriminator and the
    /// registry declares no additional attribute keys.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": RIR_CONTENT_TYPE })
    }

    /// The one canonical RIR write transaction. Isolation and the shared
    /// membership/graph/field-catalog locks match every other native Inventory
    /// writer, so the request decides against authority that is current when its
    /// row locks are granted.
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
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    async fn locked_original(
        transaction: &mut Transaction<'_, Postgres>,
        rir_id: Uuid,
    ) -> Result<RirRecord, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(ROW_COLUMNS)
            .push(" FROM ipam_rir t WHERE t.id = ");
        query.push_bind(rir_id).push(" FOR UPDATE");
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock rir: {}", e)))?
            .ok_or_else(|| AppError::NotFound("RIR not found".to_string()))?;
        Self::parse_row(&row)
    }

    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        rir_id: Uuid,
    ) -> Result<RirRecord, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(ROW_COLUMNS)
            .push(" FROM ipam_rir t WHERE t.id = ");
        query.push_bind(rir_id);
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to reload rir: {}", e)))?
            .ok_or_else(|| AppError::NotFound("RIR not found".to_string()))?;
        Self::parse_row(&row)
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        is_private: &[String],
        owner_ids: &[Uuid],
        search: Option<&str>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let mut where_state = WhereState::new();
        push_string_in(builder, &mut where_state, "t.is_private::text", is_private);
        push_uuid_in(builder, &mut where_state, "t.owner_id", owner_ids);
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "t.external_id",
                "t.name",
                "t.slug",
                "t.is_private",
                "t.description",
                "t.tags",
            ],
            search,
        );
        if let Some(predicate) = visibility {
            let definition = Self::rir_definition()?;
            where_state.and(builder);
            push_visibility_expr(
                builder,
                predicate,
                &object_ref_visibility_columns(definition),
            );
        }
        Ok(())
    }
}

impl RirRepository for SqlxRirRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<RirRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder
            .push(ROW_COLUMNS)
            .push(" FROM ipam_rir t WHERE t.id = ");
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            let definition = Self::rir_definition()?;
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
            .map_err(|e| AppError::Database(format!("Failed to load rir: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list(&self, params: RirListParams<'_>) -> Result<(Vec<RirRecord>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder
            .push(ROW_COLUMNS)
            .push(", COUNT(*) OVER() AS total_count FROM ipam_rir t");
        Self::push_list_filters(
            &mut builder,
            params.is_private,
            params.owner_ids,
            params.search.as_deref(),
            params.visibility,
        )?;
        push_order_by(&mut builder, RIR_COLUMNS, params.sort.as_ref(), "t.name");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list rirs: {}", e)))?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read rir total_count: {}", e))
            })?,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM ipam_rir t");
                Self::push_list_filters(
                    &mut count,
                    params.is_private,
                    params.owner_ids,
                    params.search.as_deref(),
                    params.visibility,
                )?;
                count
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|e| AppError::Database(format!("Failed to count rirs: {}", e)))?
            }
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<RirRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_rir: &NewRir,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<RirRecord, AppError> {
        let description = new_rir.description.clone().unwrap_or_default();
        let mut transaction = self.begin_mutation().await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_rir.id,
                Self::projection(),
            )
            .await?;
        sqlx::query(
            r#"
            INSERT INTO ipam_rir (
                id, custom_field_data, name, slug, is_private, description, comments,
                owner_id, tags
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, '', $6, '{}')
            "#,
        )
        .bind(new_rir.id)
        .bind(&new_rir.name)
        .bind(&new_rir.slug)
        .bind(new_rir.is_private)
        .bind(&description)
        .bind(new_rir.owner_id)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create rir: {}", e)))?;
        // Replay after the SQL and before the commit: authority committed while
        // this request waited must be observed, and a refusal rolls the row back.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_rir.id,
                Self::projection(),
            )
            .await?;
        let stored = Self::stored_row(&mut transaction, new_rir.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateRir,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<RirRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let original = Self::locked_original(&mut transaction, id).await?;
        // The locked stored row and the effective row decide through the same
        // closed projection: `ipam.rir` is coarse, so the projection is the
        // `object_type` discriminator and no attribute can differ between them.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        let name = changes
            .name
            .clone()
            .unwrap_or_else(|| original.name.clone());
        let slug = changes
            .slug
            .clone()
            .unwrap_or_else(|| original.slug.clone());
        let is_private = changes.is_private.unwrap_or(original.is_private);
        let description = if changes.description.is_some() {
            changes.description.clone()
        } else {
            original.description.clone()
        };
        // The payload edits only its own columns. Tags, the owner, the stored
        // custom fields and the import metadata belong to other owners and are
        // never reset here.
        sqlx::query(
            r#"
            UPDATE ipam_rir
            SET name = $2,
                slug = $3,
                is_private = $4,
                description = $5
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(&slug)
        .bind(is_private)
        .bind(description.clone().unwrap_or_default())
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update rir: {}", e)))?;
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        let stored = Self::stored_row(&mut transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn bulk_create(
        &self,
        items: &[NewRir],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<RirRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        super::super::bulk_insert::prepare(&mut transaction).await?;
        // Every concrete candidate is decided in this transaction before the
        // first insert. A refusal aborts the batch; insert conflicts keep the
        // per-item error contract.
        for item in items {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    item.id,
                    Self::projection(),
                )
                .await?;
        }
        let result = super::super::bulk_insert::execute_in_transaction(
            &mut transaction,
            items,
            |connection, item| {
                Box::pin(async move {
                    let description = item.description.clone().unwrap_or_default();

                    sqlx::query(
                        r#"
                INSERT INTO ipam_rir (
                    id, custom_field_data, name, slug, is_private, description, comments,
                    owner_id, tags
                )
                VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, '', $6, '{}')
                "#,
                    )
                    .bind(item.id)
                    .bind(&item.name)
                    .bind(&item.slug)
                    .bind(item.is_private)
                    .bind(&description)
                    .bind(item.owner_id)
                    .execute(connection)
                    .await
                    .map_err(|error| format!("Failed to insert rir '{}': {error}", item.name))?;

                    Ok(RirRecord {
                        id: item.id,
                        external_id: None,
                        name: item.name.clone(),
                        slug: item.slug.clone(),
                        is_private: item.is_private,
                        description: Some(description),
                        owner_id: item.owner_id,
                        tags: Vec::new(),
                        custom_fields: None,
                        piping_synced_at: None,
                    })
                })
            },
        )
        .await?;
        // Replay the decision of every row this transaction will commit.
        let created_ids: HashSet<Uuid> = result.created.iter().map(|record| record.id).collect();
        for item in items {
            if !created_ids.contains(&item.id) {
                continue;
            }
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    item.id,
                    Self::projection(),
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
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        // Inbound Aggregate/ASN/ASN-range references block the delete instead of
        // detaching or cascading their rows.
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "ipam_rir",
            id,
        )
        .await?;
        // The guard scans referencing rows after the first decision; re-authorize
        // the same identity before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
