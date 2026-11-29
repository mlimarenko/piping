//! ContactRole repository — typed read scope and transaction-bound writers.
//!
//! `tenancy.contactrole` is a registered coarse public type: its closed
//! projection is the row identity plus the `object_type` discriminator, so no
//! typed facet is invented here. The payload authors no reference, so a writer
//! decides the object identity alone. The response has no label field, so no
//! value is rendered under a second scope.

use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{Acquire, PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a contact-role row.
const CONTACT_ROLE_CONTENT_TYPE: &str = "tenancy.contactrole";

/// The row predicate of `tenancy.contactrole`. The class is a registered coarse
/// public type with no declared attribute keys, so only the identity and the
/// discriminator are representable; a stored constraint naming another facet is
/// unrepresentable here and compiles to "no row", never to an invented column.
const CONTACT_ROLE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "cr.id",
    object_type: "'tenancy.contactrole'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn contact_role_policy_attributes() -> Value {
    json!({"object_type": CONTACT_ROLE_CONTENT_TYPE})
}

pub const CONTACT_ROLE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "cr.name", "inventory.resources.fields.name"),
    ListColumn::sortable("slug", "cr.slug", "inventory.resources.fields.slug"),
    ListColumn::sortable(
        "description",
        "cr.description",
        "inventory.resources.fields.description",
    ),
];

/// Minimal representation of a `tenancy_contactrole` row exposed by the REST API.
///
/// `description` is NOT NULL in the schema and is stored as an empty string when
/// the payload omits it, so a stored row reports `Some("")` and every echo matches
/// the following detail read.
#[derive(Debug, Clone)]
pub struct ContactRoleRecord {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub description: Option<String>,
}

/// Input for creating a new `tenancy_contactrole` row.
#[derive(Debug, Clone)]
pub struct NewContactRole {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub description: Option<String>,
}

/// Fields that may be updated on an existing `tenancy_contactrole` row.
///
/// Every field is a plain `Option`: `None` keeps the stored value. `description`
/// is NOT NULL in the schema and is written as an empty string when absent.
#[derive(Debug, Clone)]
pub struct UpdateContactRole {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub description: Option<String>,
}

/// Selection, paging and ordering of one contact-role page.
#[derive(Debug, Clone, Default)]
pub struct ContactRoleListFilter {
    pub search: Option<String>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row.
    pub visibility: Option<VisibilityPredicate>,
}

impl ContactRoleListFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some() || self.search.is_some()
    }
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ContactRoleRepository: Send + Sync {
    /// The raw persisted row, without a policy decision. It backs the
    /// direct-repository persistence assertions; the public detail read is
    /// [`Self::get_visible_by_id`].
    async fn get_by_id(&self, id: Uuid) -> Result<Option<ContactRoleRecord>, AppError>;
    /// The one public detail read: the caller's typed Inventory row predicate
    /// decides the row.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ContactRoleRecord>, AppError>;
    async fn list(
        &self,
        filter: ContactRoleListFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<ContactRoleRecord>, i64), AppError>;
    async fn create(
        &self,
        new_role: &NewContactRole,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ContactRoleRecord, AppError>;
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateContactRole,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ContactRoleRecord>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewContactRole],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<ContactRoleRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxContactRoleRepository {
    pool: PgPool,
}

impl SqlxContactRoleRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. A contact role stores but never
    /// writes `tags` or `custom_field_data`, so it takes no field-catalog lock.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *transaction)
            .await?;
        crate::inventory::infrastructure::persistence::repositories::write_transaction::initialize(
            &mut transaction,
        )
        .await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    fn push_projection(builder: &mut QueryBuilder<Postgres>, with_total: bool) {
        builder.push("SELECT cr.id, cr.name, cr.slug, cr.description");
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count");
        }
        builder.push(" FROM tenancy_contactrole cr");
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ContactRoleRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE cr.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &CONTACT_ROLE_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load contact_role: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored values an omission keeps.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ContactRoleRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE cr.id = ").push_bind(id);
        builder.push(" FOR UPDATE OF cr");
        let row = builder
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock contact_role: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction: the stored row
    /// as the following detail read returns it. No preflight scope is restated and
    /// no row predicate is claimed — the mutation decision is the writer's
    /// authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ContactRoleRecord>, AppError> {
        Self::load(transaction.as_mut(), id, None).await
    }

    /// The one insert owner shared by the single and bulk writers. `comments`,
    /// `custom_field_data` and `tags` keep the schema's required canonical empty
    /// values; the public payload authors none of them.
    async fn insert_row(
        connection: &mut PgConnection,
        new_role: &NewContactRole,
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO tenancy_contactrole (
                id, name, slug, description, custom_field_data, comments, tags
            )
            VALUES ($1, $2, $3, $4, '{}'::jsonb, '', '{}')
            "#,
        )
        .bind(new_role.id)
        .bind(&new_role.name)
        .bind(&new_role.slug)
        .bind(new_role.description.as_deref().unwrap_or(""))
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create contact_role: {}", e)))?;
        Ok(())
    }

    /// The candidate decision of one create: the object identity. The single
    /// writer and each bulk savepoint call it before the insert, and the bulk
    /// batch replays it for every inserted candidate immediately before the
    /// owning commit.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        new_role: &NewContactRole,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_role.id,
                contact_role_policy_attributes(),
            )
            .await
    }

    /// One create unit: candidate decision, the row insert, the replay and the
    /// stored echo. The single writer wraps it in its own transaction; the bulk
    /// writer wraps each item in a savepoint of the batch transaction, so a
    /// refused or failed item rolls back as one unit.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        new_role: &NewContactRole,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ContactRoleRecord, AppError> {
        Self::authorize_create_candidate(transaction, new_role, authorize).await?;

        Self::insert_row(transaction.as_mut(), new_role).await?;

        // The insert and its waits can outlive the first decision; replay the
        // stored identity before the savepoint is released.
        Self::authorize_create_candidate(transaction, new_role, authorize).await?;

        Self::stored_row(transaction, new_role.id)
            .await?
            .ok_or_else(|| AppError::Database("Created contact_role disappeared".to_string()))
    }

    fn parse_row(row: &PgRow) -> Result<ContactRoleRecord, AppError> {
        Ok(ContactRoleRecord {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read contact_role id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read contact_role name: {}", e))
            })?,
            slug: row.try_get("slug").map_err(|e| {
                AppError::Database(format!("Failed to read contact_role slug: {}", e))
            })?,
            description: row
                .try_get::<Option<String>, _>("description")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read contactrole description: {}", e))
                })?,
        })
    }

    fn push_list_filters(builder: &mut QueryBuilder<Postgres>, filter: &ContactRoleListFilter) {
        if !filter.has_row_filter() {
            return;
        }

        let mut where_state = WhereState::new();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &CONTACT_ROLE_VISIBILITY_COLUMNS);
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &["cr.name", "cr.slug"],
            filter.search.as_deref(),
        );
    }

    async fn count_filtered(&self, filter: &ContactRoleListFilter) -> Result<i64, AppError> {
        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM tenancy_contactrole cr");
        Self::push_list_filters(&mut builder, filter);
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count contact_roles: {}", e)))
    }
}

impl ContactRoleRepository for SqlxContactRoleRepository {
    async fn get_by_id(&self, id: Uuid) -> Result<Option<ContactRoleRecord>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(&mut connection, id, None).await
    }

    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ContactRoleRecord>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(
            &mut connection,
            id,
            (!visibility.is_always()).then_some(visibility),
        )
        .await
    }

    async fn list(
        &self,
        filter: ContactRoleListFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<ContactRoleRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, true);
        Self::push_list_filters(&mut builder, &filter);
        push_order_by(&mut builder, CONTACT_ROLE_COLUMNS, sort.as_ref(), "cr.name");
        builder.push(", cr.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list contact_roles: {}", e)))?;

        let total = rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| {
                AppError::Database(format!("Failed to read contact_role total_count: {}", e))
            })?;
        let total = match total {
            Some(total) => total,
            None => self.count_filtered(&filter).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_role: &NewContactRole,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ContactRoleRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record = Self::create_in_transaction(&mut transaction, new_role, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateContactRole,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ContactRoleRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row. Update needs its own
        // action only; no standalone role read is claimed for the row being
        // updated.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                contact_role_policy_attributes(),
            )
            .await?;

        let name = changes.name.clone().unwrap_or(existing.name);
        let slug = changes.slug.clone().unwrap_or(existing.slug);
        let description = if changes.description.is_some() {
            changes.description.clone()
        } else {
            existing.description
        };

        sqlx::query(
            r#"
            UPDATE tenancy_contactrole
            SET name = $2, slug = $3, description = $4
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(&slug)
        .bind(description.as_deref().unwrap_or(""))
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update contact_role: {}", e)))?;

        // Replay immediately before commit; the write may have waited on a row
        // lock or a trigger.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                contact_role_policy_attributes(),
            )
            .await?;

        let record = Self::stored_row(&mut transaction, id).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn bulk_create(
        &self,
        items: &[NewContactRole],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<ContactRoleRecord>, AppError> {
        let mut inserted = Vec::new();
        let mut errors = Vec::new();

        // One batch transaction and one graph lock, with one savepoint per item: a
        // refused or failed item rolls back alone while the others still commit.
        // Constraints are made immediate so a duplicate name or slug surfaces
        // inside its own savepoint.
        let mut transaction = self.begin_mutation().await?;
        super::super::bulk_insert::prepare(&mut transaction).await?;

        for item in items {
            let mut savepoint = transaction.begin().await.map_err(|error| {
                AppError::Database(format!("Failed to open savepoint: {error}"))
            })?;
            match Self::create_in_transaction(&mut savepoint, item, authorize).await {
                Ok(record) => {
                    savepoint.commit().await.map_err(|error| {
                        AppError::Database(format!("Failed to release savepoint: {error}"))
                    })?;
                    // The echo is rebuilt after the final replay below, so no value
                    // read before a later wait is returned as current.
                    inserted.push(record.id);
                }
                Err(error) => {
                    savepoint.rollback().await.map_err(|rollback_error| {
                        AppError::Database(format!(
                            "Failed to roll back savepoint: {rollback_error}"
                        ))
                    })?;
                    errors.push(format!(
                        "Failed to insert contact_role '{}': {}",
                        item.name, error
                    ));
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's constraint check, so the current authority of
        // the whole batch must be re-decided after that wait. A failure here rolls
        // back the owning transaction instead of persisting a stale decision.
        let persisted: Vec<&NewContactRole> = items
            .iter()
            .filter(|item| inserted.contains(&item.id))
            .collect();
        for item in &persisted {
            Self::authorize_create_candidate(&mut transaction, item, authorize).await?;
        }
        let mut created = Vec::with_capacity(persisted.len());
        for item in &persisted {
            created.push(
                Self::stored_row(&mut transaction, item.id)
                    .await?
                    .ok_or_else(|| {
                        AppError::Database("Bulk-created contact_role disappeared".to_string())
                    })?,
            );
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk contact_role insert: {}", e))
        })?;

        Ok(super::super::bulk_insert::BulkCreateResult { created, errors })
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        // Delete authority is decided on the requested identity inside the write
        // transaction, before the shared guard scans the graph.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                contact_role_policy_attributes(),
            )
            .await?;
        // The DELETE contract for this entity advertises 404; deleting an
        // absent row must not silently answer 204.
        let deleted = super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "tenancy_contactrole",
            id,
        )
        .await?;
        if deleted == 0 {
            return Err(AppError::NotFound(format!("Contact role '{id}' not found")));
        }
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                contact_role_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
