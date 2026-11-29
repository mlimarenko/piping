//! IPAM role repository — full CRUD over `ipam_role`.
//!
//! The shared prefix/VLAN role (distinct from DCIM `device_role`).
//! Runtime sqlx only (`sqlx::query` + `.bind`) so the crate type-checks and the
//! contract verifies via `cargo check` without a database.
//!
//! `ipam.role` is a registered coarse public content type with no reference
//! columns: an IPAM role addresses nothing but itself, so its read predicate is
//! the row id and its payload edits `name`, `slug`, `weight` and `description`
//! only. Every mutation is decided by the canonical
//! [`InventoryMutationAuthorizer`] inside the write transaction, and the
//! returned record is read back from the database inside that transaction, so
//! the response is the stored row rather than an echo of the payload — the
//! `NOT NULL` `description` and `weight` defaults therefore surface as stored.
//! `owner_id`, `tags`, `custom_field_data`, `comments` and the import watermark
//! belong to their own owners and are never rewritten by this payload.

use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of an IPAM role row.
pub const IPAM_ROLE_CONTENT_TYPE: &str = "ipam.role";

/// NetBox default ordering weight for a freshly-created role.
const DEFAULT_WEIGHT: i16 = 1000;

pub const IPAM_ROLE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "t.name", "inventory.ipamRole.columns.name"),
    ListColumn::sortable("slug", "t.slug", "inventory.ipamRole.columns.slug"),
    ListColumn::sortable("weight", "t.weight", "inventory.ipamRole.columns.weight"),
    ListColumn::sortable(
        "description",
        "t.description",
        "inventory.ipamRole.columns.description",
    ),
    ListColumn::sortable(
        "external_id",
        "t.external_id",
        "inventory.ipamRole.columns.externalId",
    ),
];

/// The row projection shared by the list page, the detail read and the locked
/// preimage/stored result of a write. Under the `t` alias the typed predicate
/// compiler, the search and the ordering all name the same row.
macro_rules! ipam_role_row_columns {
    () => {
        r#"
    t.id, t.external_id, t.name, t.slug, t.weight, t.description,
    t.owner_id, t.tags, t.custom_field_data, t.piping_synced_at
"#
    };
}

/// Representation of an `ipam_role` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct IpamRoleRecord {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub name: String,
    pub slug: String,
    pub weight: i16,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
    pub custom_fields: Option<serde_json::Value>,
    pub piping_synced_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Input for creating a new `ipam_role` row.
#[derive(Debug, Clone)]
pub struct NewIpamRole {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub weight: Option<i16>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
}

/// Fields that may be updated on an existing `ipam_role` row.
#[derive(Debug, Clone)]
pub struct UpdateIpamRole {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub weight: Option<i16>,
    pub description: Option<String>,
}

/// Selection, paging and ordering for the IPAM-role collection, plus the
/// caller's typed Inventory row predicate.
pub struct IpamRoleListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    pub visibility: Option<&'a VisibilityPredicate>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait IpamRoleRepository: Send + Sync {
    /// The one IPAM-role read. `visibility` is the caller's typed Inventory row
    /// predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<IpamRoleRecord>, AppError>;
    /// The filtered candidate set of one IPAM-role page. The caller's typed row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list(
        &self,
        params: IpamRoleListParams<'_>,
    ) -> Result<(Vec<IpamRoleRecord>, i64), AppError>;
    /// Insert one role, decided by the canonical authorizer on the candidate row.
    async fn create(
        &self,
        new_role: &NewIpamRole,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<IpamRoleRecord, AppError>;
    /// Apply the payload's own columns to the locked row. The owner, tags,
    /// custom fields, comments and import metadata belong to other owners and
    /// are never rewritten here.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateIpamRole,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<IpamRoleRecord>, AppError>;
    /// Bulk insert with the request's own per-item savepoints: every candidate
    /// is decided before the first insert, an authority refusal rolls the whole
    /// batch back, and a row conflict stays a per-item error while its siblings
    /// keep their outcomes.
    async fn bulk_create(
        &self,
        items: &[NewIpamRole],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<IpamRoleRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxIpamRoleRepository {
    pool: PgPool,
}

impl SqlxIpamRoleRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<IpamRoleRecord, AppError> {
        Ok(IpamRoleRecord {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read ipam_role id: {}", e)))?,
            external_id: row.try_get::<Option<i64>, _>("external_id").map_err(|e| {
                AppError::Database(format!("Failed to read ipam_role external_id: {}", e))
            })?,
            name: row
                .try_get("name")
                .map_err(|e| AppError::Database(format!("Failed to read ipam_role name: {}", e)))?,
            slug: row
                .try_get("slug")
                .map_err(|e| AppError::Database(format!("Failed to read ipam_role slug: {}", e)))?,
            weight: row.try_get("weight").map_err(|e| {
                AppError::Database(format!("Failed to read ipam_role weight: {}", e))
            })?,
            description: row
                .try_get::<Option<String>, _>("description")
                .ok()
                .flatten(),
            owner_id: row.try_get::<Option<Uuid>, _>("owner_id").map_err(|e| {
                AppError::Database(format!("Failed to read ipam_role owner_id: {}", e))
            })?,
            tags: row.try_get::<Vec<String>, _>("tags").unwrap_or_default(),
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
            piping_synced_at: row
                .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("piping_synced_at")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read ipam_role piping_synced_at: {}", e))
                })?,
        })
    }

    fn definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(IPAM_ROLE_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("IPAM role content type is not registered".into()))
    }

    /// The exact policy projection: `ipam.role` is a registered coarse public
    /// type, so its closed projection is the `object_type` discriminator and the
    /// registry declares no additional attribute keys. The candidate, the locked
    /// original and the stored result project identically.
    fn projection() -> Value {
        serde_json::json!({ "object_type": IPAM_ROLE_CONTENT_TYPE })
    }

    /// The caller's row predicate rendered against the `ipam_role` row under the
    /// canonical `t` alias. The declared projection carries no facet column, so
    /// only the row id decides a row, exactly as the registry states.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::definition()?),
        );
        Ok(())
    }

    /// The one canonical IPAM-role write transaction. Isolation and the shared
    /// membership/graph/field-catalog locks match every other native Inventory
    /// writer, so the request decides against authority that is current when its
    /// row lock is granted.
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

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for which values the request actually changes.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<IpamRoleRecord>, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            ipam_role_row_columns!(),
            " FROM ipam_role t WHERE t.id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock ipam_role: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds rather than what the payload asked for.
    async fn stored_row(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<IpamRoleRecord, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            ipam_role_row_columns!(),
            " FROM ipam_role t WHERE t.id = $1"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to reload ipam_role: {}", e)))?
        .ok_or_else(|| AppError::NotFound("IPAM role not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Insert the scalar `ipam_role` row. Only the payload's columns and the
    /// `NOT NULL` columns without a schema default (`custom_field_data`,
    /// `comments`) are named: `tags`, `owner_id`, `external_id` and
    /// `piping_synced_at` keep the defaults of their own owners.
    ///
    /// The payload carries no owner, so the row is created unowned; the schema's
    /// `weight >= 0` check is the only weight rule and is not restated here.
    async fn insert_scalar(
        connection: &mut PgConnection,
        item: &NewIpamRole,
    ) -> Result<(), AppError> {
        let weight = item.weight.unwrap_or(DEFAULT_WEIGHT);
        let description = item.description.clone().unwrap_or_default();

        sqlx::query(
            r#"
            INSERT INTO ipam_role (
                id, custom_field_data, name, slug, weight, description, comments,
                owner_id, tags
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, '', $6, '{}')
            "#,
        )
        .bind(item.id)
        .bind(&item.name)
        .bind(&item.slug)
        .bind(weight)
        .bind(&description)
        .bind(item.owner_id)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create ipam_role: {}", e)))?;
        Ok(())
    }

    /// The row one update payload describes, resolved against the locked
    /// preimage: an omitted column keeps its stored value.
    fn candidate(original: &IpamRoleRecord, changes: &UpdateIpamRole) -> IpamRoleRecord {
        IpamRoleRecord {
            id: original.id,
            external_id: original.external_id,
            name: changes
                .name
                .clone()
                .unwrap_or_else(|| original.name.clone()),
            slug: changes
                .slug
                .clone()
                .unwrap_or_else(|| original.slug.clone()),
            weight: changes.weight.unwrap_or(original.weight),
            description: if changes.description.is_some() {
                changes.description.clone()
            } else {
                original.description.clone()
            },
            owner_id: original.owner_id,
            tags: original.tags.clone(),
            custom_fields: original.custom_fields.clone(),
            piping_synced_at: original.piping_synced_at,
        }
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        params: &IpamRoleListParams<'_>,
    ) -> Result<(), AppError> {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "t.external_id",
                "t.name",
                "t.slug",
                "t.weight",
                "t.description",
                "t.tags",
            ],
            params.search.as_deref(),
        );
        if let Some(predicate) = params.visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    async fn count_filtered(&self, params: &IpamRoleListParams<'_>) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::new("SELECT COUNT(*) FROM ipam_role t");
        Self::push_list_filters(&mut builder, params)?;
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count ipam_roles: {}", e)))
    }
}

impl IpamRoleRepository for SqlxIpamRoleRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<IpamRoleRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(ipam_role_row_columns!());
        builder.push(" FROM ipam_role t WHERE t.id = ");
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load ipam_role: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list(
        &self,
        params: IpamRoleListParams<'_>,
    ) -> Result<(Vec<IpamRoleRecord>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder
            .push(ipam_role_row_columns!())
            .push(", COUNT(*) OVER() AS total_count FROM ipam_role t");
        Self::push_list_filters(&mut builder, &params)?;
        push_order_by(
            &mut builder,
            IPAM_ROLE_COLUMNS,
            params.sort.as_ref(),
            "t.weight",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list ipam_roles: {}", e)))?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read ipam_role total_count: {}", e))
            })?,
            // The empty page must report the same filtered total, never the
            // unfiltered row count.
            None => self.count_filtered(&params).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<IpamRoleRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_role: &NewIpamRole,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<IpamRoleRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The object decision precedes every data-dependent guard, so an
        // unauthorized caller cannot probe the row or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_role.id,
                Self::projection(),
            )
            .await?;

        Self::insert_scalar(&mut *transaction, new_role).await?;
        // The insert and its trigger waits can outlive the first decision;
        // replay the stored identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_role.id,
                Self::projection(),
            )
            .await?;
        let stored = Self::stored_row(&mut *transaction, new_role.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateIpamRole,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<IpamRoleRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *transaction, id).await? else {
            return Ok(None);
        };
        // The object decision precedes every data-dependent guard.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;

        let candidate = Self::candidate(&original, changes);
        // The payload edits only its own columns. Tags, the owner, the stored
        // custom fields, the comments and the import metadata belong to other
        // owners and are never reset here.
        let result = sqlx::query(
            r#"
            UPDATE ipam_role
            SET name = $2, slug = $3, weight = $4, description = $5
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&candidate.name)
        .bind(&candidate.slug)
        .bind(candidate.weight)
        .bind(candidate.description.clone().unwrap_or_default())
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update ipam_role: {}", e)))?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("IPAM role not found".to_string()));
        }

        // Replay immediately before commit; the write may have waited on a
        // trigger or row lock.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        let stored = Self::stored_row(&mut *transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn bulk_create(
        &self,
        items: &[NewIpamRole],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<IpamRoleRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // A deferred unique violation would otherwise surface at the final
        // commit and roll back valid items too, so this batch checks its
        // constraints per item, exactly like every partial-success bulk insert.
        super::super::bulk_insert::prepare(&mut transaction).await?;

        // Every concrete candidate is decided before the first insert. An
        // authority refusal is a request error and the whole batch is rolled
        // back: a partially authorized batch would let an unauthorized item hide
        // behind an authorized sibling.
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

        let created = super::super::bulk_insert::execute_in_transaction(
            &mut transaction,
            items,
            |connection, item| {
                Box::pin(async move {
                    if let Err(error) =
                        SqlxIpamRoleRepository::insert_scalar(connection, item).await
                    {
                        return Err(format!(
                            "Failed to insert ipam_role '{}': {error}",
                            item.name
                        ));
                    }
                    SqlxIpamRoleRepository::stored_row(connection, item.id)
                        .await
                        .map_err(|error| {
                            format!("Failed to insert ipam_role '{}': {error}", item.name)
                        })
                })
            },
        )
        .await?;

        // Only the ids that actually persisted are replayed.
        for row in &created.created {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    row.id,
                    Self::projection(),
                )
                .await?;
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk ipam_role insert: {}", e))
        })?;
        Ok(created)
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The existing missing-id contract is kept: Delete authority is decided
        // on the requested identity even when the row is absent, so an
        // unauthorized caller gets the same refusal either way, while an
        // authorized request keeps its zero-row 204.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        // `ipam_prefix.role_id`, `ipam_vlan.role_id` and `ipam_iprange.role_id`
        // are real blocking foreign keys. The guard reports that inbound block
        // instead of detaching, rewriting or cascading the referencing rows.
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "ipam_role",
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
