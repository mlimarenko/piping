//! Circuit type repository — CRUD over `circuits_circuittype`.
//!
//! Runtime sqlx only (`sqlx::query` + `.bind`) so the crate type-checks and the
//! contract verifies via `cargo check` without a database.
//!
//! `circuits.circuittype` is a registered coarse public content type: its
//! closed projection is the `object_type` discriminator, the registry declares
//! no additional attribute keys, and the row addresses nothing but itself, so
//! its read predicate is the row id and its payload edits `name`, `slug`,
//! `color`, `description` and the entity's own custom-field values. Every
//! mutation is decided by the canonical [`InventoryMutationAuthorizer`] inside
//! the write transaction, and the returned record is read back from the
//! database inside that transaction, so the response is the stored row rather
//! than an echo of the payload. `owner_id`, `tags`, `comments` and the import
//! watermark (`external_id`, `piping_synced_at`) belong to their own owners and
//! are never rewritten by this payload.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::secrets::application::{
    ApplySecretFieldIntentInput, INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE, SecretFieldIntentService,
};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

/// The canonical content type of a circuit-type row.
pub const CIRCUIT_TYPE_CONTENT_TYPE: &str = "circuits.circuittype";

pub const CIRCUIT_TYPE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "t.name", "inventory.resources.fields.name"),
    ListColumn::sortable("slug", "t.slug", "inventory.resources.fields.slug"),
    ListColumn::sortable("color", "t.color", "inventory.resources.fields.color"),
    ListColumn::sortable(
        "description",
        "t.description",
        "inventory.resources.fields.description",
    ),
    ListColumn::fk_filter(
        "owner",
        "t.owner_id",
        "t.owner_id",
        "t.owner_id",
        "users",
        "inventory.resources.fields.owner",
    ),
];

/// The row projection shared by the list page, the detail read, the locked
/// preimage and the stored result of a write. Under the `t` alias the typed
/// predicate compiler, the search, the ordering and the row lock all name the
/// same row.
macro_rules! circuit_type_row_columns {
    () => {
        r#"
    t.id, t.name, t.slug, t.color, t.description, t.owner_id, t.custom_field_data
"#
    };
}

/// Representation of a `circuits_circuittype` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct CircuitTypeRecord {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub color: Option<String>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub custom_fields: Option<Value>,
}

/// Input for creating a new `circuits_circuittype` row.
#[derive(Debug, Clone)]
pub struct NewCircuitType {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub color: Option<String>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub custom_fields: Option<Value>,
}

/// Fields that may be updated on an existing `circuits_circuittype` row.
///
/// The custom-field payload is not part of this value: it is validated and
/// merged against the locked preimage by the custom-field owner inside the write
/// transaction, so no stored document is read before the object decision.
#[derive(Debug, Clone, Default)]
pub struct UpdateCircuitType {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub color: Option<String>,
    pub description: Option<String>,
}

/// The stored-document custom-field merge of one update payload.
pub struct MergedCustomFields {
    /// The sanitized non-secret map the row persists; unknown stored keys the
    /// payload does not name are already carried over.
    pub custom_fields: Value,
    /// The validated secret intents, keyed to the entity and applied in the
    /// same transaction.
    pub secret_intents: Vec<ApplySecretFieldIntentInput>,
}

/// The canonical custom-field owner, borrowed by the writer for the one
/// stored-document merge an update needs.
///
/// The merge depends on the row's stored document, so it is executed inside the
/// write transaction after the locked preimage and the `Update` decision: an
/// unauthorized caller can never reach a validation error that reflects stored
/// state. Validation, required-field completeness, default values and secret
/// routing stay with the custom-field service; this trait only names the
/// capability the writer borrows.
pub trait CircuitTypeCustomFieldMerge: Send + Sync {
    fn merge<'a>(
        &'a self,
        id: Uuid,
        stored: &'a Value,
        incoming: Value,
    ) -> futures_util::future::BoxFuture<'a, Result<MergedCustomFields, AppError>>;
}

/// Selection, paging, filtering and ordering for the circuit-type collection,
/// plus the caller's typed Inventory row predicate.
pub struct CircuitTypeListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub owner_ids: &'a [Uuid],
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    pub visibility: Option<&'a VisibilityPredicate>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait CircuitTypeRepository: Send + Sync {
    /// The one circuit-type read. `visibility` is the caller's typed Inventory
    /// row predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<CircuitTypeRecord>, AppError>;
    /// The filtered candidate set of one circuit-type page. The caller's typed
    /// row predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list(
        &self,
        params: CircuitTypeListParams<'_>,
    ) -> Result<(Vec<CircuitTypeRecord>, i64), AppError>;
    /// Insert one circuit type, decided by the canonical authorizer on the
    /// candidate row, and apply the validated secret intents in that same
    /// transaction.
    async fn create(
        &self,
        new_circuit_type: &NewCircuitType,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CircuitTypeRecord, AppError>;
    /// Apply the payload's own columns to the locked row. The optional raw
    /// `custom_fields` payload is validated and merged against that locked
    /// document by `merge`, after the `Update` decision; an absent payload keeps
    /// the stored column untouched. Tags, the owner, the comments and the import
    /// metadata belong to other owners and are never rewritten here.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateCircuitType,
        custom_fields: Option<Value>,
        merge: &dyn CircuitTypeCustomFieldMerge,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<CircuitTypeRecord>, AppError>;
    /// Bulk insert with the request's own per-item savepoints: every candidate
    /// is decided before the first insert, an authority refusal rolls the whole
    /// batch back, and a row conflict stays a per-item error while its siblings
    /// keep their outcomes.
    async fn bulk_create(
        &self,
        items: &[NewCircuitType],
        inputs: HashMap<Uuid, Vec<ApplySecretFieldIntentInput>>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<CircuitTypeRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxCircuitTypeRepository {
    pool: PgPool,
}

impl SqlxCircuitTypeRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<CircuitTypeRecord, AppError> {
        Ok(CircuitTypeRecord {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read circuit_type id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read circuit_type name: {}", e))
            })?,
            slug: row.try_get("slug").map_err(|e| {
                AppError::Database(format!("Failed to read circuit_type slug: {}", e))
            })?,
            color: col(row, "color")?,
            description: col(row, "description")?,
            owner_id: row.try_get::<Option<Uuid>, _>("owner_id").map_err(|e| {
                AppError::Database(format!("Failed to read circuit_type owner_id: {}", e))
            })?,
            custom_fields: col(row, "custom_field_data")?,
        })
    }

    fn definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(CIRCUIT_TYPE_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("Circuit type content type is not registered".into()))
    }

    /// The exact policy projection: `circuits.circuittype` is a registered
    /// coarse public type, so its closed projection is the `object_type`
    /// discriminator and the registry declares no additional attribute keys.
    /// The candidate, the locked original and the stored result project
    /// identically.
    fn projection() -> Value {
        serde_json::json!({ "object_type": CIRCUIT_TYPE_CONTENT_TYPE })
    }

    /// The caller's row predicate rendered against the `circuits_circuittype`
    /// row under the canonical `t` alias. The declared projection carries no
    /// facet column, so only the row id decides a row, exactly as the registry
    /// states.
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

    /// The one canonical circuit-type write transaction. Isolation and the
    /// shared membership/graph/field-catalog locks match every other native
    /// Inventory writer, so the request decides against authority that is
    /// current when its row and intent locks are granted.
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
    ) -> Result<Option<CircuitTypeRecord>, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            circuit_type_row_columns!(),
            " FROM circuits_circuittype t WHERE t.id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock circuit_type: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds rather than what the payload asked for.
    async fn stored_row(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<CircuitTypeRecord, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            circuit_type_row_columns!(),
            " FROM circuits_circuittype t WHERE t.id = $1"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to reload circuit_type: {}", e)))?
        .ok_or_else(|| AppError::NotFound("Circuit type not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Insert the scalar row. Only the payload's columns and the `NOT NULL`
    /// columns without a schema default (`custom_field_data`, `comments`) are
    /// named: `tags`, `external_id` and `piping_synced_at` keep the defaults of
    /// their own owners. `color` and `description` are `NOT NULL` without a
    /// schema default, so an omitted value is stored as the empty string, which
    /// is also what the stored-row response then carries.
    async fn insert_scalar(
        connection: &mut PgConnection,
        item: &NewCircuitType,
    ) -> Result<(), AppError> {
        let color = item.color.clone().unwrap_or_default();
        let description = item.description.clone().unwrap_or_default();

        sqlx::query(
            r#"
            INSERT INTO circuits_circuittype (
                id, custom_field_data, name, slug, color, description, comments,
                owner_id
            )
            VALUES ($1, COALESCE($2, '{}'::jsonb), $3, $4, $5, $6, '', $7)
            "#,
        )
        .bind(item.id)
        .bind(item.custom_fields.clone())
        .bind(&item.name)
        .bind(&item.slug)
        .bind(&color)
        .bind(&description)
        .bind(item.owner_id)
        .execute(connection)
        .await
        .map_err(classify_sqlx_error_owned)?;
        Ok(())
    }

    /// One bulk item: the scalar row, its own secret bindings and the stored
    /// read-back, all inside the item's savepoint so a failure rolls back
    /// exactly this item, including its bindings.
    async fn create_item_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        item: &NewCircuitType,
        inputs: Vec<ApplySecretFieldIntentInput>,
        pool: PgPool,
    ) -> Result<CircuitTypeRecord, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        Self::insert_scalar(&mut **transaction, item).await?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(pool)))
            .apply_intents_in_transaction(transaction, inputs)
            .await?;
        Self::stored_row(&mut **transaction, item.id).await
    }

    /// The row one update payload describes, resolved against the locked
    /// preimage: an omitted column keeps its stored value.
    fn candidate(original: &CircuitTypeRecord, changes: &UpdateCircuitType) -> CircuitTypeRecord {
        CircuitTypeRecord {
            id: original.id,
            name: changes
                .name
                .clone()
                .unwrap_or_else(|| original.name.clone()),
            slug: changes
                .slug
                .clone()
                .unwrap_or_else(|| original.slug.clone()),
            color: if changes.color.is_some() {
                changes.color.clone()
            } else {
                original.color.clone()
            },
            description: if changes.description.is_some() {
                changes.description.clone()
            } else {
                original.description.clone()
            },
            owner_id: original.owner_id,
            // The stored document is replaced only by the validated merge; a
            // payload without custom fields keeps the locked original.
            custom_fields: original.custom_fields.clone(),
        }
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        params: &CircuitTypeListParams<'_>,
    ) -> Result<(), AppError> {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &["t.name", "t.slug", "t.color", "t.description"],
            params.search.as_deref(),
        );
        push_uuid_in(builder, &mut where_state, "t.owner_id", params.owner_ids);
        if let Some(predicate) = params.visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    async fn count_filtered(&self, params: &CircuitTypeListParams<'_>) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::new("SELECT COUNT(*) FROM circuits_circuittype t");
        Self::push_list_filters(&mut builder, params)?;
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count circuit_types: {}", e)))
    }
}

impl CircuitTypeRepository for SqlxCircuitTypeRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<CircuitTypeRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(circuit_type_row_columns!());
        builder.push(" FROM circuits_circuittype t WHERE t.id = ");
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load circuit_type: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list(
        &self,
        params: CircuitTypeListParams<'_>,
    ) -> Result<(Vec<CircuitTypeRecord>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder
            .push(circuit_type_row_columns!())
            .push(", COUNT(*) OVER() AS total_count FROM circuits_circuittype t");
        Self::push_list_filters(&mut builder, &params)?;
        push_order_by(
            &mut builder,
            CIRCUIT_TYPE_COLUMNS,
            params.sort.as_ref(),
            "t.name",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list circuit_types: {}", e)))?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read circuit_type total_count: {}", e))
            })?,
            // The empty page must report the same filtered total, never the
            // unfiltered row count.
            None => self.count_filtered(&params).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<CircuitTypeRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_circuit_type: &NewCircuitType,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CircuitTypeRecord, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        // The object decision precedes every data-dependent guard, so an
        // unauthorized caller cannot probe the row or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_circuit_type.id,
                Self::projection(),
            )
            .await?;

        Self::insert_scalar(&mut *transaction, new_circuit_type).await?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        // The insert, the secret bindings and their trigger waits can outlive
        // the first decision; replay the stored identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_circuit_type.id,
                Self::projection(),
            )
            .await?;
        let stored = Self::stored_row(&mut *transaction, new_circuit_type.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateCircuitType,
        custom_fields: Option<Value>,
        merge: &dyn CircuitTypeCustomFieldMerge,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<CircuitTypeRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The canonical secret-field contract takes the consumer's owner-scope
        // advisory lock before the consumer row, and the request already names
        // that owner: this row. The intent batch lock taken after the merge
        // re-enters the same transaction-scoped locks, so the catalog →
        // owner-scope → row order of every other consumer writer is preserved.
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .lock_field_owners_in_transaction(
                &mut transaction,
                &[(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE, id)],
            )
            .await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row before any
        // stored-state-dependent guard: the custom-field merge below depends on
        // the stored document, so an unauthorized caller must never reach its
        // validation.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;

        let mut candidate = Self::candidate(&original, changes);
        let mut inputs = Vec::new();
        if let Some(incoming) = custom_fields {
            // The merge of the payload into the locked document, with required
            // completeness, defaults and secret routing, is the custom-field
            // owner's. The row lock and the field-catalog share lock are already
            // held, so the document it merges into cannot change underneath it
            // and no stale-base re-check is needed.
            let stored = original
                .custom_fields
                .clone()
                .unwrap_or_else(|| serde_json::json!({}));
            let merged = merge.merge(id, &stored, incoming).await?;
            inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(
                merged.secret_intents,
            )?;
            if !inputs.is_empty() {
                lock_field_intent_batch(&mut transaction, &inputs).await?;
            }
            candidate.custom_fields = Some(merged.custom_fields);
        }

        // The payload edits only its own columns. Tags, the owner, the comments
        // and the import metadata belong to other owners and are never reset
        // here; an omitted custom-field payload keeps the stored map as well.
        let result = sqlx::query(
            r#"
            UPDATE circuits_circuittype
            SET name = $2,
                slug = $3,
                color = $4,
                description = $5,
                custom_field_data = COALESCE($6, custom_field_data)
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&candidate.name)
        .bind(&candidate.slug)
        .bind(candidate.color.clone().unwrap_or_default())
        .bind(candidate.description.clone().unwrap_or_default())
        .bind(candidate.custom_fields.clone())
        .execute(&mut *transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Circuit type not found".to_string()));
        }
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;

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
        items: &[NewCircuitType],
        inputs: HashMap<Uuid, Vec<ApplySecretFieldIntentInput>>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<CircuitTypeRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // A deferred unique violation would otherwise surface at the final
        // commit and roll back valid items too, so this batch checks its
        // constraints per item, exactly like every partial-success bulk insert.
        super::super::bulk_insert::prepare(&mut transaction).await?;
        let batch_inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(
            inputs.values().flatten().cloned().collect(),
        )?;
        lock_field_intent_batch(&mut transaction, &batch_inputs).await?;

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

        let pool = self.pool.clone();
        let mut pending = inputs;
        let created = super::super::bulk_insert::execute_in_transaction_with_savepoint(
            &mut transaction,
            items,
            |savepoint, item| {
                let item_inputs = pending.remove(&item.id).unwrap_or_default();
                let pool = pool.clone();
                Box::pin(async move {
                    SqlxCircuitTypeRepository::create_item_in_transaction(
                        savepoint,
                        item,
                        item_inputs,
                        pool,
                    )
                    .await
                    .map_err(|error| {
                        format!("Failed to insert circuit_type '{}': {error}", item.name)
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
            AppError::Database(format!("Failed to commit bulk circuit_type insert: {}", e))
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
        // `circuits_circuit.type_id` is a real blocking foreign key. The guard
        // reports that inbound block instead of detaching, rewriting or
        // cascading the referencing circuits.
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "circuits_circuittype",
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
