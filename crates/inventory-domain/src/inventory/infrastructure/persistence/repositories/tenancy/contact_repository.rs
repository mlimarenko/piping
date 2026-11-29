//! Contact repository — typed read scope and transaction-bound writers.
//!
//! `tenancy.contact` is a registered coarse public type: its closed projection is
//! the row identity plus the `object_type` discriminator, so no typed facet is
//! invented here. The only authored reference is the contact group, a structural
//! membership in `tenancy_contact_groups` whose target is decided by that group's
//! own `Read × Inventory` class. The response has no label field, so no value is
//! rendered under a second scope.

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

/// The canonical content type of a contact row.
const CONTACT_CONTENT_TYPE: &str = "tenancy.contact";

/// The content type of the group a contact membership references.
const CONTACT_GROUP_CONTENT_TYPE: &str = "tenancy.contactgroup";

/// The stored group of one contact row. The writers rewrite the set as a whole,
/// but legacy and imported rows may still carry several memberships: the
/// response reports and the group sort uses the oldest one, while the group
/// filter matches any membership.
const CONTACT_GROUP_SQL: &str = r#"
(
    SELECT cg.contactgroup_id
    FROM tenancy_contact_groups cg
    WHERE cg.contact_id = c.id
    ORDER BY cg.id
    LIMIT 1
)
"#;

/// The row predicate of `tenancy.contact`. The class is a registered coarse
/// public type with no declared attribute keys, so only the identity and the
/// discriminator are representable; a stored constraint naming another facet is
/// unrepresentable here and compiles to "no row", never to an invented column.
const CONTACT_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "c.id",
    object_type: "'tenancy.contact'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn contact_policy_attributes() -> Value {
    json!({"object_type": CONTACT_CONTENT_TYPE})
}

pub const CONTACT_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "c.name", "inventory.resources.fields.name"),
    ListColumn::fk_filter(
        "group",
        CONTACT_GROUP_SQL,
        "group_id",
        CONTACT_GROUP_SQL,
        "contactGroups",
        "inventory.resources.fields.group",
    ),
    ListColumn::sortable("title", "c.title", "inventory.resources.fields.title"),
    ListColumn::sortable("phone", "c.phone", "inventory.resources.fields.phone"),
    ListColumn::sortable("email", "c.email", "inventory.resources.fields.email"),
    ListColumn::sortable("address", "c.address", "inventory.resources.fields.address"),
    ListColumn::sortable("link", "c.link", "inventory.resources.fields.link"),
    ListColumn::sortable(
        "description",
        "c.description",
        "inventory.resources.fields.description",
    ),
];

/// Minimal representation of a `tenancy_contact` row exposed by the REST API.
///
/// The scalar text columns are NOT NULL in the schema and are stored as an empty
/// string when the payload omits them, so a stored row reports `Some("")` and
/// every echo matches the following detail read.
#[derive(Debug, Clone)]
pub struct ContactRecord {
    pub id: Uuid,
    pub name: String,
    pub group_id: Option<Uuid>,
    pub title: Option<String>,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub address: Option<String>,
    pub link: Option<String>,
    pub description: Option<String>,
}

/// Input for creating a new `tenancy_contact` row.
#[derive(Debug, Clone)]
pub struct NewContact {
    pub id: Uuid,
    pub name: String,
    pub group_id: Option<Uuid>,
    pub title: Option<String>,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub address: Option<String>,
    pub link: Option<String>,
    pub description: Option<String>,
}

/// Fields that may be updated on an existing `tenancy_contact` row.
///
/// Every field is a plain `Option`: the payload cannot distinguish an omitted
/// `group_id` from a JSON `null`, so `None` keeps the stored group and
/// `Some(id)` replaces it. The text columns have the same merge shape and are
/// written as an empty string when absent.
#[derive(Debug, Clone)]
pub struct UpdateContact {
    pub name: Option<String>,
    pub group_id: Option<Uuid>,
    pub title: Option<String>,
    pub phone: Option<String>,
    pub email: Option<String>,
    pub address: Option<String>,
    pub link: Option<String>,
    pub description: Option<String>,
}

/// Selection, paging and ordering of one contact page.
#[derive(Debug, Clone, Default)]
pub struct ContactListFilter {
    pub search: Option<String>,
    pub group_ids: Vec<Uuid>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row.
    pub visibility: Option<VisibilityPredicate>,
}

impl ContactListFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some() || self.search.is_some() || !self.group_ids.is_empty()
    }
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ContactRepository: Send + Sync {
    /// The raw persisted row, without a policy decision. It backs the
    /// direct-repository persistence assertions; the public detail read is
    /// [`Self::get_visible_by_id`].
    async fn get_by_id(&self, id: Uuid) -> Result<Option<ContactRecord>, AppError>;
    /// The one public detail read: the caller's typed Inventory row predicate
    /// decides the row.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ContactRecord>, AppError>;
    async fn list(
        &self,
        filter: ContactListFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<ContactRecord>, i64), AppError>;
    /// Insert one contact and its group membership, decided by the canonical
    /// authorizer on the candidate row and on a newly attached group.
    async fn create(
        &self,
        new_contact: &NewContact,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ContactRecord, AppError>;
    /// Apply the payload's own fields to the locked row and its membership.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateContact,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ContactRecord>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewContact],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<ContactRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// The one row projection shared by the list candidate set, the detail read and
/// the writer's stored echo.
const CONTACT_SELECT_HEAD: &str = "SELECT c.id, c.name, ";

const CONTACT_SELECT_COLUMNS: &str =
    " AS group_id, c.title, c.phone, c.email, c.address, c.link, c.description";

const CONTACT_SELECT_FROM: &str = " FROM tenancy_contact c";

/// Authorize one persisted contact group for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator.
async fn authorize_contact_group_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    field: &str,
    id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token(CONTACT_GROUP_CONTENT_TYPE).ok_or_else(|| {
        AppError::Internal("unregistered contact-group reference type".to_string())
    })?;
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
    let row = row.ok_or_else(|| AppError::Validation(format!("{field} does not exist")))?;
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
pub struct SqlxContactRepository {
    pool: PgPool,
}

impl SqlxContactRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. A contact stores but never writes
    /// `tags` or `custom_field_data`, so it takes no field-catalog lock.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    fn push_projection(builder: &mut QueryBuilder<Postgres>, with_total: bool) {
        builder.push(CONTACT_SELECT_HEAD);
        builder.push(CONTACT_GROUP_SQL);
        builder.push(CONTACT_SELECT_COLUMNS);
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count");
        }
        builder.push(CONTACT_SELECT_FROM);
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ContactRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE c.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &CONTACT_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load contact: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored group and the stored text columns an
    /// omission keeps.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ContactRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE c.id = ").push_bind(id);
        builder.push(" FOR UPDATE OF c");
        let row = builder
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock contact: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction: the stored row
    /// as the following detail read returns it. No preflight scope is restated and
    /// no row predicate is claimed — the mutation decision is the writer's
    /// authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ContactRecord>, AppError> {
        Self::load(transaction.as_mut(), id, None).await
    }

    /// The one insert owner shared by the single and bulk writers. `comments`,
    /// `custom_field_data` and `tags` keep the schema's required canonical empty
    /// values; the public payload authors none of them.
    async fn insert_row(
        connection: &mut PgConnection,
        new_contact: &NewContact,
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO tenancy_contact (
                id, name, title, phone, email, address, link, description,
                custom_field_data, comments, tags
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, '{}'::jsonb, '', '{}')
            "#,
        )
        .bind(new_contact.id)
        .bind(&new_contact.name)
        .bind(new_contact.title.as_deref().unwrap_or(""))
        .bind(new_contact.phone.as_deref().unwrap_or(""))
        .bind(new_contact.email.as_deref().unwrap_or(""))
        .bind(new_contact.address.as_deref().unwrap_or(""))
        .bind(new_contact.link.as_deref().unwrap_or(""))
        .bind(new_contact.description.as_deref().unwrap_or(""))
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create contact: {}", e)))?;
        Ok(())
    }

    /// Replace the stored group membership of one contact with the effective
    /// group. The set is rewritten as a whole, exactly as the response's single
    /// `group_id` reports it.
    async fn replace_group(
        connection: &mut PgConnection,
        id: Uuid,
        group_id: Option<Uuid>,
    ) -> Result<(), AppError> {
        sqlx::query("DELETE FROM tenancy_contact_groups WHERE contact_id = $1")
            .bind(id)
            .execute(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to clear contact groups: {}", e)))?;
        if let Some(group_id) = group_id {
            sqlx::query(
                r#"
                INSERT INTO tenancy_contact_groups (contact_id, contactgroup_id)
                VALUES ($1, $2)
                "#,
            )
            .bind(id)
            .bind(group_id)
            .execute(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to assign contact group: {}", e)))?;
        }
        Ok(())
    }

    /// The candidate decision of one create: the object identity, then every
    /// newly attached reference. The single writer and each bulk savepoint call it
    /// before the insert, and the bulk batch replays it for every inserted
    /// candidate immediately before the owning commit.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        new_contact: &NewContact,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the reference, so an unauthorized caller
        // cannot probe a group or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_contact.id,
                contact_policy_attributes(),
            )
            .await?;
        // A create has no preimage: a stated group is newly attached.
        if let Some(group_id) = new_contact.group_id {
            authorize_contact_group_reference(transaction, authorize, "group_id", group_id).await?;
        }
        Ok(())
    }

    /// One create unit: candidate decision, the row and membership inserts, the
    /// replay and the stored echo. The single writer wraps it in its own
    /// transaction; the bulk writer wraps each item in a savepoint of the batch
    /// transaction, so a refused or failed item rolls back as one unit.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        new_contact: &NewContact,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ContactRecord, AppError> {
        Self::authorize_create_candidate(transaction, new_contact, authorize).await?;

        Self::insert_row(transaction.as_mut(), new_contact).await?;
        Self::replace_group(transaction.as_mut(), new_contact.id, new_contact.group_id).await?;

        // The insert and its FK waits can outlive the first decisions; replay the
        // stored identity and the attached group before the savepoint is released.
        Self::authorize_create_candidate(transaction, new_contact, authorize).await?;

        Self::stored_row(transaction, new_contact.id)
            .await?
            .ok_or_else(|| AppError::Database("Created contact disappeared".to_string()))
    }

    fn parse_row(row: &PgRow) -> Result<ContactRecord, AppError> {
        Ok(ContactRecord {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read contact id: {}", e)))?,
            name: row
                .try_get("name")
                .map_err(|e| AppError::Database(format!("Failed to read contact name: {}", e)))?,
            group_id: row.try_get::<Option<Uuid>, _>("group_id").map_err(|e| {
                AppError::Database(format!("Failed to read contact group_id: {}", e))
            })?,
            title: row
                .try_get::<Option<String>, _>("title")
                .map_err(|e| AppError::Database(format!("Failed to read contact title: {}", e)))?,
            phone: row
                .try_get::<Option<String>, _>("phone")
                .map_err(|e| AppError::Database(format!("Failed to read contact phone: {}", e)))?,
            email: row
                .try_get::<Option<String>, _>("email")
                .map_err(|e| AppError::Database(format!("Failed to read contact email: {}", e)))?,
            address: row.try_get::<Option<String>, _>("address").map_err(|e| {
                AppError::Database(format!("Failed to read contact address: {}", e))
            })?,
            link: row
                .try_get::<Option<String>, _>("link")
                .map_err(|e| AppError::Database(format!("Failed to read contact link: {}", e)))?,
            description: row
                .try_get::<Option<String>, _>("description")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read contact description: {}", e))
                })?,
        })
    }

    fn push_list_filters(builder: &mut QueryBuilder<Postgres>, filter: &ContactListFilter) {
        if !filter.has_row_filter() {
            return;
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &CONTACT_VISIBILITY_COLUMNS);
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &["c.name", "c.email"],
            filter.search.as_deref(),
        );
        // Any stored membership of the requested set matches, which is the
        // established collection filter; the response still reports the oldest
        // membership.
        if !filter.group_ids.is_empty() {
            where_state.and(builder);
            builder.push(
                "EXISTS (SELECT 1 FROM tenancy_contact_groups membership \
                 WHERE membership.contact_id = c.id AND ",
            );
            push_uuid_in(
                builder,
                &mut WhereState::after_where(),
                "membership.contactgroup_id",
                &filter.group_ids,
            );
            builder.push(")");
        }
    }

    async fn count_filtered(&self, filter: &ContactListFilter) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM tenancy_contact c");
        Self::push_list_filters(&mut builder, filter);
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count contacts: {}", e)))
    }
}

impl ContactRepository for SqlxContactRepository {
    async fn get_by_id(&self, id: Uuid) -> Result<Option<ContactRecord>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(&mut connection, id, None).await
    }

    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ContactRecord>, AppError> {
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
        filter: ContactListFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<ContactRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, true);
        Self::push_list_filters(&mut builder, &filter);
        push_order_by(&mut builder, CONTACT_COLUMNS, sort.as_ref(), "c.name");
        builder.push(", c.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list contacts: {}", e)))?;

        let total = rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| {
                AppError::Database(format!("Failed to read contact total_count: {}", e))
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
        new_contact: &NewContact,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ContactRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record = Self::create_in_transaction(&mut transaction, new_contact, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateContact,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ContactRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row before any
        // stored-state-dependent reference decision. Update needs its own action
        // only: the payload has no reference that is already readable by
        // mutation, so no standalone contact read is claimed.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                contact_policy_attributes(),
            )
            .await?;

        let stored_group = existing.group_id;
        let effective_group = changes.group_id.or(stored_group);
        let attaches_group = effective_group != stored_group;
        // Only a group the payload actually attaches is newly attached; an
        // unchanged membership keeps its row and needs no new read right. The
        // payload cannot clear the membership, so there is no clear path.
        if attaches_group && let Some(group_id) = effective_group {
            authorize_contact_group_reference(&mut transaction, authorize, "group_id", group_id)
                .await?;
        }

        let name = changes.name.clone().unwrap_or(existing.name);
        let title = if changes.title.is_some() {
            changes.title.clone()
        } else {
            existing.title
        };
        let phone = if changes.phone.is_some() {
            changes.phone.clone()
        } else {
            existing.phone
        };
        let email = if changes.email.is_some() {
            changes.email.clone()
        } else {
            existing.email
        };
        let address = if changes.address.is_some() {
            changes.address.clone()
        } else {
            existing.address
        };
        let link = if changes.link.is_some() {
            changes.link.clone()
        } else {
            existing.link
        };
        let description = if changes.description.is_some() {
            changes.description.clone()
        } else {
            existing.description
        };

        sqlx::query(
            r#"
            UPDATE tenancy_contact
            SET name = $2, title = $3, phone = $4, email = $5,
                address = $6, link = $7, description = $8
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(title.as_deref().unwrap_or(""))
        .bind(phone.as_deref().unwrap_or(""))
        .bind(email.as_deref().unwrap_or(""))
        .bind(address.as_deref().unwrap_or(""))
        .bind(link.as_deref().unwrap_or(""))
        .bind(description.as_deref().unwrap_or(""))
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update contact: {}", e)))?;

        Self::replace_group(transaction.as_mut(), id, effective_group).await?;

        // Replay immediately before commit; the write may have waited on a row
        // lock or the referenced group.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                contact_policy_attributes(),
            )
            .await?;
        if attaches_group && let Some(group_id) = effective_group {
            authorize_contact_group_reference(&mut transaction, authorize, "group_id", group_id)
                .await?;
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
        items: &[NewContact],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<ContactRecord>, AppError> {
        let mut inserted = Vec::new();
        let mut errors = Vec::new();

        // One batch transaction and one graph lock, with one savepoint per item: a
        // refused or failed item rolls back alone while the others still commit.
        // Constraints are made immediate so a bad group reference or a duplicate
        // surfaces inside its own savepoint.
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
                        "Failed to insert contact '{}': {}",
                        item.name, error
                    ));
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's group lock, so the current authority of the
        // whole batch must be re-decided after that wait. A failure here rolls back
        // the owning transaction instead of persisting a stale decision.
        let persisted: Vec<&NewContact> = items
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
                        AppError::Database("Bulk-created contact disappeared".to_string())
                    })?,
            );
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk contact insert: {}", e))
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
                contact_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove; a missing row keeps
        // the established idempotent 204 contract.
        if Self::lock_preimage(&mut transaction, id).await?.is_some() {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                "tenancy_contact",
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
                contact_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
