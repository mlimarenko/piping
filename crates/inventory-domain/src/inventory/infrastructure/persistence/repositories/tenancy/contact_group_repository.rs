//! ContactGroup repository — typed read scope and transaction-bound writers.
//!
//! `tenancy.contactgroup` is a registered coarse public type: its closed
//! projection is the row identity plus the `object_type` discriminator, so no
//! typed facet is invented here. The one authored reference is `parent_id`, a
//! self-reference whose target is decided by that same class's own `Read`
//! right. The response has no label field, so no value is rendered under a
//! second scope.

use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{Acquire, PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::closed_reference_projection;
use crate::inventory::domain::content_type;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a contact-group row.
const CONTACT_GROUP_CONTENT_TYPE: &str = "tenancy.contactgroup";

/// The row predicate of `tenancy.contactgroup`. The class is a registered coarse
/// public type with no declared attribute keys, so only the identity and the
/// discriminator are representable; a stored constraint naming another facet is
/// unrepresentable here and compiles to "no row", never to an invented column.
const CONTACT_GROUP_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "cg.id",
    object_type: "'tenancy.contactgroup'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn contact_group_policy_attributes() -> Value {
    json!({"object_type": CONTACT_GROUP_CONTENT_TYPE})
}

pub const CONTACT_GROUP_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "cg.name", "inventory.resources.fields.name"),
    ListColumn::sortable("slug", "cg.slug", "inventory.resources.fields.slug"),
    ListColumn::fk_filter(
        "parent",
        "cg.parent_id",
        "parent_id",
        "cg.parent_id",
        "contactGroups",
        "inventory.resources.fields.parent",
    ),
    ListColumn::sortable(
        "description",
        "cg.description",
        "inventory.resources.fields.description",
    ),
];

/// Minimal representation of a `tenancy_contactgroup` row exposed by the REST API.
///
/// `description` is NOT NULL in the schema and is stored as an empty string when
/// the payload omits it, so a stored row reports `Some("")` and every echo matches
/// the following detail read.
#[derive(Debug, Clone)]
pub struct ContactGroupRecord {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub parent_id: Option<Uuid>,
    pub description: Option<String>,
}

/// Input for creating a new `tenancy_contactgroup` row.
#[derive(Debug, Clone)]
pub struct NewContactGroup {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub parent_id: Option<Uuid>,
    pub description: Option<String>,
}

/// Fields that may be updated on an existing `tenancy_contactgroup` row.
///
/// Every field is a plain `Option`: the payload cannot distinguish an omitted
/// `parent_id` from a JSON `null`, so `None` keeps the stored parent and
/// `Some(id)` replaces it. There is no clear path, exactly as the merge of the
/// sibling families behaves. `description` is NOT NULL in the schema and is
/// written as an empty string when absent.
#[derive(Debug, Clone)]
pub struct UpdateContactGroup {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub parent_id: Option<Uuid>,
    pub description: Option<String>,
}

/// Result of a bulk-create operation.
#[derive(Debug, Clone)]
pub struct BulkContactGroupResult {
    pub created: Vec<ContactGroupRecord>,
    pub errors: Vec<String>,
}

/// Selection, paging and ordering of one contact-group page.
#[derive(Debug, Clone, Default)]
pub struct ContactGroupListFilter {
    pub search: Option<String>,
    pub parent_ids: Vec<Uuid>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row.
    pub visibility: Option<VisibilityPredicate>,
}

impl ContactGroupListFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some() || self.search.is_some() || !self.parent_ids.is_empty()
    }
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ContactGroupRepository: Send + Sync {
    /// The raw persisted row, without a policy decision. It backs the
    /// direct-repository persistence assertions; the public detail read is
    /// [`Self::get_visible_by_id`].
    async fn get_by_id(&self, id: Uuid) -> Result<Option<ContactGroupRecord>, AppError>;
    /// The one public detail read: the caller's typed Inventory row predicate
    /// decides the row.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ContactGroupRecord>, AppError>;
    async fn list(
        &self,
        filter: ContactGroupListFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<ContactGroupRecord>, i64), AppError>;
    /// Insert one group and decide a newly stated parent, on the writer's own
    /// transaction and before the owning commit.
    async fn create(
        &self,
        new_group: &NewContactGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ContactGroupRecord, AppError>;
    /// Apply the payload's own fields to the locked row, deciding only the
    /// parent the payload actually attaches.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateContactGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ContactGroupRecord>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewContactGroup],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkContactGroupResult, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// Authorize one persisted parent group for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator.
async fn authorize_parent_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token(CONTACT_GROUP_CONTENT_TYPE)
        .ok_or_else(|| AppError::Internal("unregistered contact-group type".to_string()))?;
    let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(definition.table)
        .push(" t WHERE t.id = ")
        .push_bind(id)
        .push(" FOR SHARE");
    let row: Option<Value> = query
        .build_query_scalar()
        .fetch_optional(&mut **transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let row = row.ok_or_else(|| AppError::Validation("parent_id does not exist".to_string()))?;
    authorize
        .authorize(
            transaction.as_mut(),
            Action::Read,
            id,
            closed_reference_projection(CONTACT_GROUP_CONTENT_TYPE, &row)?,
        )
        .await
}

#[derive(Clone)]
pub struct SqlxContactGroupRepository {
    pool: PgPool,
}

impl SqlxContactGroupRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. A contact group stores but never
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
        builder.push("SELECT cg.id, cg.name, cg.slug, cg.parent_id, cg.description");
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count");
        }
        builder.push(" FROM tenancy_contactgroup cg");
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ContactGroupRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE cg.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &CONTACT_GROUP_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load contact_group: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored parent and description an omission keeps.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ContactGroupRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE cg.id = ").push_bind(id);
        builder.push(" FOR UPDATE OF cg");
        let row = builder
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock contact_group: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction: the stored row
    /// as the following detail read returns it. No preflight scope is restated and
    /// no row predicate is claimed — the mutation decision is the writer's
    /// authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ContactGroupRecord>, AppError> {
        Self::load(transaction.as_mut(), id, None).await
    }

    /// The one insert owner shared by the single and bulk writers. The mptt and
    /// catalog columns keep the schema's required canonical empty values; the
    /// public payload authors none of them.
    async fn insert_row(
        connection: &mut PgConnection,
        new_group: &NewContactGroup,
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO tenancy_contactgroup (
                id, name, slug, parent_id, description,
                custom_field_data, comments, lft, rght, tree_id, level, tags
            )
            VALUES ($1, $2, $3, $4, $5, '{}'::jsonb, '', 0, 0, 0, 0, '{}')
            "#,
        )
        .bind(new_group.id)
        .bind(&new_group.name)
        .bind(&new_group.slug)
        .bind(new_group.parent_id)
        .bind(new_group.description.as_deref().unwrap_or(""))
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create contact_group: {}", e)))?;
        Ok(())
    }

    /// The candidate decision of one create: the object identity, then the parent
    /// the candidate attaches. The single writer and each bulk savepoint call it
    /// before the insert, and the bulk batch replays it for every inserted
    /// candidate immediately before the owning commit.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        new_group: &NewContactGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the reference, so an unauthorized caller
        // cannot probe a parent or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_group.id,
                contact_group_policy_attributes(),
            )
            .await?;
        // A create has no preimage: a stated parent is newly attached.
        if let Some(parent_id) = new_group.parent_id {
            authorize_parent_reference(transaction, authorize, parent_id).await?;
        }
        Ok(())
    }

    /// One create unit: candidate decision, the row insert, the replay and the
    /// stored echo. The single writer wraps it in its own transaction; the bulk
    /// writer wraps each item in a savepoint of the batch transaction, so a
    /// refused or failed item rolls back as one unit.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        new_group: &NewContactGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ContactGroupRecord, AppError> {
        Self::authorize_create_candidate(transaction, new_group, authorize).await?;

        Self::insert_row(transaction.as_mut(), new_group).await?;

        // The insert and its FK waits can outlive the first decisions; replay the
        // stored identity and the attached parent before the savepoint is released.
        Self::authorize_create_candidate(transaction, new_group, authorize).await?;

        Self::stored_row(transaction, new_group.id)
            .await?
            .ok_or_else(|| AppError::Database("Created contact_group disappeared".to_string()))
    }

    fn parse_row(row: &PgRow) -> Result<ContactGroupRecord, AppError> {
        Ok(ContactGroupRecord {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read contact_group id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read contact_group name: {}", e))
            })?,
            slug: row.try_get("slug").map_err(|e| {
                AppError::Database(format!("Failed to read contact_group slug: {}", e))
            })?,
            parent_id: row.try_get::<Option<Uuid>, _>("parent_id").map_err(|e| {
                AppError::Database(format!("Failed to read contactgroup parent_id: {}", e))
            })?,
            description: row
                .try_get::<Option<String>, _>("description")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read contactgroup description: {}", e))
                })?,
        })
    }

    fn push_list_filters(builder: &mut QueryBuilder<Postgres>, filter: &ContactGroupListFilter) {
        if !filter.has_row_filter() {
            return;
        }

        let mut where_state = WhereState::new();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &CONTACT_GROUP_VISIBILITY_COLUMNS);
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &["cg.name", "cg.slug", "cg.description"],
            filter.search.as_deref(),
        );
        push_uuid_in(
            builder,
            &mut where_state,
            "cg.parent_id",
            &filter.parent_ids,
        );
    }

    async fn count_filtered(&self, filter: &ContactGroupListFilter) -> Result<i64, AppError> {
        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM tenancy_contactgroup cg");
        Self::push_list_filters(&mut builder, filter);
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count contact_groups: {}", e)))
    }
}

impl ContactGroupRepository for SqlxContactGroupRepository {
    async fn get_by_id(&self, id: Uuid) -> Result<Option<ContactGroupRecord>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(&mut connection, id, None).await
    }

    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ContactGroupRecord>, AppError> {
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
        filter: ContactGroupListFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<ContactGroupRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, true);
        Self::push_list_filters(&mut builder, &filter);
        push_order_by(
            &mut builder,
            CONTACT_GROUP_COLUMNS,
            sort.as_ref(),
            "cg.name",
        );
        builder.push(", cg.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list contact_groups: {}", e)))?;

        let total = rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| {
                AppError::Database(format!("Failed to read contact_group total_count: {}", e))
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
        new_group: &NewContactGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ContactGroupRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record = Self::create_in_transaction(&mut transaction, new_group, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateContactGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ContactGroupRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row before any
        // stored-state-dependent reference decision. Update needs its own action
        // only; no standalone group read is claimed for the row being updated.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                contact_group_policy_attributes(),
            )
            .await?;

        let stored_parent = existing.parent_id;
        let effective_parent = changes.parent_id.or(stored_parent);
        let attaches_parent = effective_parent != stored_parent;
        // Only a parent the payload actually attaches is newly attached; an
        // unchanged parent keeps its row and needs no new read right. The payload
        // cannot clear the parent, so there is no clear path.
        if attaches_parent && let Some(parent_id) = effective_parent {
            authorize_parent_reference(&mut transaction, authorize, parent_id).await?;
        }

        let name = changes.name.clone().unwrap_or(existing.name);
        let slug = changes.slug.clone().unwrap_or(existing.slug);
        let description = if changes.description.is_some() {
            changes.description.clone()
        } else {
            existing.description
        };

        sqlx::query(
            r#"
            UPDATE tenancy_contactgroup
            SET name = $2, slug = $3, parent_id = $4, description = $5
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(&slug)
        .bind(effective_parent)
        .bind(description.as_deref().unwrap_or(""))
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update contact_group: {}", e)))?;

        // Replay immediately before commit; the write may have waited on a row
        // lock or the referenced parent.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                contact_group_policy_attributes(),
            )
            .await?;
        if attaches_parent && let Some(parent_id) = effective_parent {
            authorize_parent_reference(&mut transaction, authorize, parent_id).await?;
        }

        let record = Self::stored_row(&mut transaction, id).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn bulk_create(
        &self,
        items: &[NewContactGroup],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkContactGroupResult, AppError> {
        let mut inserted = Vec::new();
        let mut errors = Vec::new();

        // One batch transaction and one graph lock, with one savepoint per item: a
        // refused or failed item rolls back alone while the others still commit.
        // Constraints are made immediate so a bad parent reference or a duplicate
        // name surfaces inside its own savepoint.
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
                        "Failed to insert contact_group '{}': {}",
                        item.name, error
                    ));
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's parent lock, so the current authority of the
        // whole batch must be re-decided after that wait. A failure here rolls back
        // the owning transaction instead of persisting a stale decision.
        let persisted: Vec<&NewContactGroup> = items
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
                        AppError::Database("Bulk-created contact_group disappeared".to_string())
                    })?,
            );
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk contact_group insert: {}", e))
        })?;

        Ok(BulkContactGroupResult { created, errors })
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
                contact_group_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove; a missing row keeps
        // the established idempotent 204 contract.
        if Self::lock_preimage(&mut transaction, id).await?.is_some() {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                "tenancy_contactgroup",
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
                contact_group_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
