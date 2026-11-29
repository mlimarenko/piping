//! Rack group repository — full CRUD over `dcim_rackgroup`.
//!
//! Reads and mutations are decided by the caller's typed Inventory authority:
//! reads carry the compiled row predicate, and every mutation is decided on the
//! locked persisted row by [`InventoryMutationAuthorizer`] inside the one write
//! transaction that also applies the custom-field secret intents. Rack groups
//! own real tags and a `users_owner` reference; the tag memberships stay under
//! the canonical request authority and the owner reference keeps its existing
//! "the owner must exist" contract without inventing an Inventory class for it.

use std::collections::HashSet;
use std::sync::Arc;

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

pub use crate::inventory::domain::RackGroup as RackGroupRecord;

/// Canonical content-type token of a rack group row.
pub const RACK_GROUP_CONTENT_TYPE: &str = "dcim.rackgroup";

pub const RACK_GROUP_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "external_id",
        "t.external_id",
        "inventory.rackGroups.columns.externalId",
    ),
    ListColumn::sortable("name", "t.name", "inventory.rackGroups.columns.name"),
    ListColumn::sortable("slug", "t.slug", "inventory.rackGroups.columns.slug"),
    ListColumn::sortable(
        "comments",
        "t.comments",
        "inventory.rackGroups.columns.comments",
    ),
    ListColumn::sortable(
        "description",
        "t.description",
        "inventory.rackGroups.columns.description",
    ),
    ListColumn::sortable("tags", "t.tags", "inventory.rackGroups.columns.tags"),
    ListColumn::sortable(
        "piping_synced_at",
        "t.piping_synced_at",
        "inventory.rackGroups.columns.syncedAt",
    ),
];

/// The full row projection shared by the locked preimage and the stored result.
const ROW_PROJECTION: &str = "SELECT t.id, t.external_id, t.name, t.slug, t.description, \
     t.comments, t.owner_id, t.tags, t.custom_field_data, t.created, t.last_updated, \
     t.piping_synced_at FROM dcim_rackgroup t";

const INSERT: &str = "INSERT INTO dcim_rackgroup (id, name, slug, description, comments, \
     owner_id, tags, custom_field_data, created, last_updated) \
     VALUES ($1, $2, $3, COALESCE($4, ''), COALESCE($5, ''), $6, $7, \
     COALESCE($8, '{}'::jsonb), NOW(), NOW()) RETURNING *";

#[derive(Debug, Clone)]
pub struct NewRackGroup {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
    pub custom_fields: Option<serde_json::Value>,
}

/// One bulk candidate: the parsed row plus the secret-field intents its own
/// payload produced. The intents are applied only if this exact candidate is
/// actually inserted, so a rejected duplicate leaves no secret reference behind.
#[derive(Debug, Clone)]
pub struct NewRackGroupCandidate {
    pub group: NewRackGroup,
    pub secret_intents: Vec<ApplySecretFieldIntentInput>,
}

impl NewRackGroupCandidate {
    /// The validated intents of this candidate without consuming it.
    fn intents(&self) -> Vec<ApplySecretFieldIntentInput> {
        self.secret_intents.clone()
    }
}

/// Absent fields are preserved; `Some(None)` explicitly clears the owner.
#[derive(Debug, Clone, Default)]
pub struct UpdateRackGroup {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub owner_id: Option<Option<Uuid>>,
    pub tags: Option<Vec<String>>,
    /// Validated key-level delta, merged atomically with the stored JSON object.
    pub custom_fields: Option<serde_json::Value>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async inventory port; callers do not require an implementation-independent Send future"
)]
pub trait RackGroupRepository: Send + Sync {
    /// The one rack-group read. `visibility` is the caller's typed Inventory row
    /// predicate; an internal metadata caller passes `None` deliberately.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<RackGroupRecord>, AppError>;
    /// The filtered candidate set of one rack-group page. The caller's typed row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<String>,
        sort: Option<SortSpec>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<RackGroupRecord>, i64), AppError>;
    /// Insert one rack group and its secret-field intents in one transaction,
    /// decided by the canonical authorizer on the candidate row.
    async fn create(
        &self,
        item: &NewRackGroup,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<RackGroupRecord, AppError>;
    /// Apply the payload's own columns on the locked row. Tags, the owner and
    /// the import metadata belong to other owners and are only written from an
    /// explicit payload field.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateRackGroup,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<RackGroupRecord>, AppError>;
    /// Atomic-authorization bulk insert: every candidate is decided before the
    /// first insert in the same transaction. A refusal rolls the whole batch
    /// back; an insert conflict keeps the existing per-item error contract.
    async fn bulk_create(
        &self,
        candidates: &[NewRackGroupCandidate],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<RackGroupRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxRackGroupRepository {
    pool: PgPool,
}

impl SqlxRackGroupRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<RackGroupRecord, AppError> {
        Ok(RackGroupRecord {
            id: row.try_get("id").map_err(classify_sqlx_error_owned)?,
            external_id: row
                .try_get("external_id")
                .map_err(classify_sqlx_error_owned)?,
            name: row.try_get("name").map_err(classify_sqlx_error_owned)?,
            slug: row.try_get("slug").map_err(classify_sqlx_error_owned)?,
            description: row
                .try_get("description")
                .map_err(classify_sqlx_error_owned)?,
            comments: row.try_get("comments").map_err(classify_sqlx_error_owned)?,
            owner_id: row.try_get("owner_id").map_err(classify_sqlx_error_owned)?,
            tags: row.try_get("tags").map_err(classify_sqlx_error_owned)?,
            custom_fields: row
                .try_get("custom_field_data")
                .map_err(classify_sqlx_error_owned)?,
            created: row.try_get("created").map_err(classify_sqlx_error_owned)?,
            last_updated: row
                .try_get("last_updated")
                .map_err(classify_sqlx_error_owned)?,
            piping_synced_at: row
                .try_get("piping_synced_at")
                .map_err(classify_sqlx_error_owned)?,
        })
    }

    fn rack_group_definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(RACK_GROUP_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("Rack group content type is not registered".into()))
    }

    /// The exact policy projection: `dcim.rackgroup` is a registered coarse
    /// public type, so its closed projection is the `object_type` discriminator
    /// and the registry declares no additional attribute keys.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": RACK_GROUP_CONTENT_TYPE })
    }

    /// The one canonical rack-group write transaction. Isolation and the shared
    /// membership/graph/field-catalog locks match every other native Inventory
    /// writer, so the request decides against authority that is current when its
    /// row and intent locks are granted.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        super::super::extras::tag_repository::lock_tag_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    async fn locked_original(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<RackGroupRecord, AppError> {
        let mut query = QueryBuilder::<Postgres>::new(ROW_PROJECTION);
        query
            .push(" WHERE t.id = ")
            .push_bind(id)
            .push(" FOR UPDATE");
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock rack_group: {}", e)))?
            .ok_or_else(|| AppError::NotFound("Rack group not found".to_string()))?;
        Self::parse_row(&row)
    }

    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<RackGroupRecord, AppError> {
        let mut query = QueryBuilder::<Postgres>::new(ROW_PROJECTION);
        query.push(" WHERE t.id = ").push_bind(id);
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to reload rack_group: {}", e)))?
            .ok_or_else(|| AppError::NotFound("Rack group not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// `owner_id` is a `users_owner` reference, not an Inventory class: it has no
    /// content-type policy and no typed projection. The writer therefore keeps
    /// the existing reference contract — the owner must exist — and locks the
    /// row on the write connection so a concurrent delete cannot slip between
    /// the check and the insert.
    async fn ensure_owner_exists(connection: &mut PgConnection, id: Uuid) -> Result<(), AppError> {
        let exists: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM users_owner WHERE id = $1 FOR SHARE")
                .bind(id)
                .fetch_optional(connection)
                .await?;
        if exists.is_none() {
            return Err(AppError::Validation("owner_id does not exist".into()));
        }
        Ok(())
    }

    async fn insert(
        connection: &mut PgConnection,
        item: &NewRackGroup,
    ) -> Result<RackGroupRecord, AppError> {
        validate(
            Some(&item.name),
            Some(&item.slug),
            item.description.as_deref(),
            item.custom_fields.as_ref(),
        )?;
        let row = sqlx::query(INSERT)
            .bind(item.id)
            .bind(&item.name)
            .bind(&item.slug)
            .bind(&item.description)
            .bind(&item.comments)
            .bind(item.owner_id)
            .bind(&item.tags)
            .bind(&item.custom_fields)
            .fetch_one(connection)
            .await
            .map_err(classify_sqlx_error_owned)?;
        Self::parse_row(&row)
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        search: Option<&str>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "t.external_id",
                "t.name",
                "t.slug",
                "t.description",
                "t.comments",
                "t.tags",
            ],
            search,
        );
        if let Some(predicate) = visibility {
            let definition = Self::rack_group_definition()?;
            where_state.and(builder);
            push_visibility_expr(
                builder,
                predicate,
                &object_ref_visibility_columns(definition),
            );
        }
        Ok(())
    }

    async fn apply_intents(
        transaction: &mut Transaction<'_, Postgres>,
        pool: &PgPool,
        inputs: Vec<ApplySecretFieldIntentInput>,
    ) -> Result<(), AppError> {
        if inputs.is_empty() {
            return Ok(());
        }
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(pool.clone())))
            .apply_intents_in_transaction(transaction, inputs)
            .await?;
        Ok(())
    }
}

impl RackGroupRepository for SqlxRackGroupRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<RackGroupRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(ROW_PROJECTION);
        builder.push(" WHERE t.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            let definition = Self::rack_group_definition()?;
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
            .map_err(|e| AppError::Database(format!("Failed to load rack_group: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<String>,
        sort: Option<SortSpec>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<RackGroupRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::new(
            r#"
            SELECT t.id, t.external_id, t.name, t.slug, t.description, t.comments,
                   t.owner_id, t.tags, t.custom_field_data, t.created, t.last_updated,
                   t.piping_synced_at, COUNT(*) OVER() AS total_count
            FROM dcim_rackgroup t
            "#,
        );
        Self::push_list_filters(&mut builder, search.as_deref(), visibility)?;
        push_order_by(&mut builder, RACK_GROUP_COLUMNS, sort.as_ref(), "t.name");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list rack_groups: {}", e)))?;

        let total: i64 = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read rack_group total_count: {}", e))
            })?,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count = QueryBuilder::new("SELECT COUNT(*) FROM dcim_rackgroup t");
                Self::push_list_filters(&mut count, search.as_deref(), visibility)?;
                count
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|e| {
                        AppError::Database(format!("Failed to count rack_groups: {}", e))
                    })?
            }
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<RackGroupRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        item: &NewRackGroup,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<RackGroupRecord, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                Self::projection(),
            )
            .await?;
        // The owner reference is an existing relation, not an Inventory class:
        // lock its row so a concurrent owner delete cannot slip between this
        // decision and the insert.
        if let Some(owner) = item.owner_id {
            Self::ensure_owner_exists(transaction.as_mut(), owner).await?;
        }
        Self::insert(transaction.as_mut(), item).await?;
        Self::apply_intents(&mut transaction, &self.pool, inputs).await?;
        // Replay after the SQL and before the commit: authority committed while
        // this request waited must be observed, and a refusal rolls the row back.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                Self::projection(),
            )
            .await?;
        let stored = Self::stored_row(&mut transaction, item.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateRackGroup,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<RackGroupRecord>, AppError> {
        validate(
            changes.name.as_deref(),
            changes.slug.as_deref(),
            changes.description.as_deref(),
            changes.custom_fields.as_ref(),
        )?;
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        let original = Self::locked_original(&mut transaction, id).await?;
        // The locked stored row and the effective row decide through the same
        // closed projection: `dcim.rackgroup` is coarse, so the projection is the
        // `object_type` discriminator and no attribute can differ between them.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        // A changed owner is the one relation this payload attaches; keep its
        // existing existence contract on the write connection.
        if let Some(Some(owner)) = changes.owner_id
            && original.owner_id != Some(owner)
        {
            Self::ensure_owner_exists(transaction.as_mut(), owner).await?;
        }
        // The payload applies one column set; absent fields keep the stored
        // value and an explicitly empty tag list clears the memberships. The
        // custom-field column keeps its real delta merge, so keys the payload
        // does not name survive unchanged.
        let row = sqlx::query(
            "UPDATE dcim_rackgroup SET name = COALESCE($2, name), \
             slug = COALESCE($3, slug), description = COALESCE($4, description), \
             comments = COALESCE($5, comments), \
             owner_id = CASE WHEN $6 THEN $7 ELSE owner_id END, \
             tags = COALESCE($8, tags), \
             custom_field_data = custom_field_data || COALESCE($9, '{}'::jsonb), \
             last_updated = NOW() WHERE id = $1 RETURNING *",
        )
        .bind(id)
        .bind(&changes.name)
        .bind(&changes.slug)
        .bind(&changes.description)
        .bind(&changes.comments)
        .bind(changes.owner_id.is_some())
        .bind(changes.owner_id.flatten())
        .bind(&changes.tags)
        .bind(&changes.custom_fields)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let _ = Self::parse_row(&row)?;
        Self::apply_intents(&mut transaction, &self.pool, inputs).await?;
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        let stored = Self::stored_row(&mut transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn bulk_create(
        &self,
        candidates: &[NewRackGroupCandidate],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<RackGroupRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        super::super::bulk_insert::prepare(&mut transaction).await?;
        // The intent owners are locked in the canonical order before any row
        // lock, so the later application re-enters the same transaction-scoped
        // advisories instead of inverting the order.
        let all_intents: Vec<ApplySecretFieldIntentInput> = candidates
            .iter()
            .flat_map(NewRackGroupCandidate::intents)
            .collect();
        let all_intents =
            SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(all_intents)?;
        lock_field_intent_batch(&mut transaction, &all_intents).await?;
        // Every concrete candidate is decided in this transaction before the
        // first insert. A refusal aborts the batch; insert conflicts and a
        // missing owner keep the per-item error contract.
        for candidate in candidates {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    candidate.group.id,
                    Self::projection(),
                )
                .await?;
        }
        let result = super::super::bulk_insert::execute_in_transaction(
            &mut transaction,
            candidates,
            |connection, candidate| {
                Box::pin(async move {
                    let item = &candidate.group;
                    if let Some(owner) = item.owner_id
                        && let Err(error) = Self::ensure_owner_exists(&mut *connection, owner).await
                    {
                        return Err(format!(
                            "Failed to insert rack group '{}': {error}",
                            item.name
                        ));
                    }
                    Self::insert(connection, item).await.map_err(|error| {
                        format!("Failed to insert rack group '{}': {error}", item.name)
                    })
                })
            },
        )
        .await?;
        // Only the rows that actually survived their savepoint carry a secret
        // intent: a duplicate or otherwise refused candidate leaves no binding
        // behind, and the insert never touched an existing row.
        let created_ids: HashSet<Uuid> = result.created.iter().map(|record| record.id).collect();
        for candidate in candidates {
            if !created_ids.contains(&candidate.group.id) {
                continue;
            }
            let intents = candidate.intents();
            let intents =
                SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(intents)?;
            Self::apply_intents(&mut transaction, &self.pool, intents).await?;
        }
        // Replay the decision of every row this transaction will commit.
        for candidate in candidates {
            if !created_ids.contains(&candidate.group.id) {
                continue;
            }
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    candidate.group.id,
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
        // The DELETE contract reports a missing row instead of answering 204 for
        // an object that does not exist, so no decision is taken on nothing.
        Self::locked_original(&mut transaction, id).await?;
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_rackgroup",
            id,
        )
        .await?;
        // The guard scans and locks referencing racks after the first decision;
        // re-authorize the same identity before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

pub fn validate(
    name: Option<&str>,
    slug: Option<&str>,
    description: Option<&str>,
    custom_fields: Option<&serde_json::Value>,
) -> Result<(), AppError> {
    for (field, value) in [("name", name), ("slug", slug)] {
        if let Some(value) = value {
            if value.trim().is_empty() || value.chars().count() > 100 {
                return Err(AppError::Validation(format!(
                    "{field} must contain 1 to 100 characters"
                )));
            }
        }
    }
    if description.is_some_and(|value| value.chars().count() > 200) {
        return Err(AppError::Validation(
            "description must not exceed 200 characters".to_string(),
        ));
    }
    if custom_fields.is_some_and(|value| !value.is_object()) {
        return Err(AppError::Validation(
            "custom_fields must be an object".to_string(),
        ));
    }
    Ok(())
}
