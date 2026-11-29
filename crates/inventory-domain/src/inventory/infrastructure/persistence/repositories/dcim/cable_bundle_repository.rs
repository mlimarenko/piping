//! Typed reads and transaction-bound writers for cable bundles.
//!
//! `dcim.cablebundle` is a registered coarse public type: its closed policy
//! projection is the row identity plus the `object_type` discriminator, so this
//! repository invents no facet column. Reads take the caller's compiled row
//! predicate into the page, the total and the detail lookup. Writes take the
//! canonical object decision on the transaction that owns the graph, tag and
//! field-catalog locks, and return the stored echo read from it.

use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use sqlx::postgres::PgRow;
use sqlx::{Acquire, PgConnection, Postgres, Transaction};
use sqlx::{PgPool, QueryBuilder, Row};
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
pub use crate::inventory::domain::CableBundle as CableBundleRecord;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

pub const CABLE_BUNDLE_CONTENT_TYPE: &str = "dcim.cablebundle";

/// The row predicate of `dcim.cablebundle`. The class declares no attribute
/// keys, so only the identity and the discriminator are representable.
const CABLE_BUNDLE_VISIBILITY: VisibilityColumns = VisibilityColumns {
    id: "cb.id",
    object_type: "'dcim.cablebundle'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn policy_attributes() -> serde_json::Value {
    serde_json::json!({"object_type": CABLE_BUNDLE_CONTENT_TYPE})
}

pub const CABLE_BUNDLE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "external_id",
        "external_id",
        "inventory.cableBundles.columns.externalId",
    ),
    ListColumn::sortable("name", "name", "inventory.cableBundles.columns.name"),
    ListColumn::sortable(
        "comments",
        "comments",
        "inventory.cableBundles.columns.comments",
    ),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.cableBundles.columns.description",
    ),
    ListColumn::sortable("tags", "tags", "inventory.cableBundles.columns.tags"),
    ListColumn::sortable(
        "piping_synced_at",
        "piping_synced_at",
        "inventory.cableBundles.columns.syncedAt",
    ),
];

macro_rules! cable_bundle_fields { () => { "id, external_id, name, description, comments, owner_id, tags, custom_field_data, created, last_updated, piping_synced_at" }; }
const INSERT: &str = "INSERT INTO dcim_cablebundle (id, name, description, comments, owner_id, tags, custom_field_data, created, last_updated) VALUES ($1, $2, COALESCE($3, ''), COALESCE($4, ''), $5, $6, COALESCE($7, '{}'::jsonb), NOW(), NOW()) RETURNING *";
const UPDATE: &str = "UPDATE dcim_cablebundle SET name = COALESCE($2, name), description = COALESCE($3, description), comments = COALESCE($4, comments), owner_id = CASE WHEN $5 THEN $6 ELSE owner_id END, tags = COALESCE($7, tags), custom_field_data = custom_field_data || COALESCE($8, '{}'::jsonb), last_updated = NOW() WHERE id = $1";

#[derive(Debug, Clone)]
pub struct NewCableBundle {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
    pub custom_fields: Option<serde_json::Value>,
}

/// Absent fields are preserved; `Some(None)` explicitly clears the owner.
#[derive(Debug, Clone, Default)]
pub struct UpdateCableBundle {
    pub name: Option<String>,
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
pub trait CableBundleRepository: Send + Sync {
    /// The one bundle detail read: the caller's typed Inventory row predicate
    /// decides the row.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<CableBundleRecord>, AppError>;
    async fn list(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<String>,
        sort: Option<SortSpec>,
        visibility: &VisibilityPredicate,
    ) -> Result<(Vec<CableBundleRecord>, i64), AppError>;
    async fn create(
        &self,
        item: &NewCableBundle,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CableBundleRecord, AppError>;
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateCableBundle,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<CableBundleRecord>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewCableBundle],
        inputs: HashMap<Uuid, Vec<ApplySecretFieldIntentInput>>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<CableBundleRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxCableBundleRepository {
    pool: PgPool,
}

impl SqlxCableBundleRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<CableBundleRecord, AppError> {
        Ok(CableBundleRecord {
            id: row.try_get("id").map_err(classify_sqlx_error_owned)?,
            external_id: row
                .try_get("external_id")
                .map_err(classify_sqlx_error_owned)?,
            name: row.try_get("name").map_err(classify_sqlx_error_owned)?,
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

    /// The canonical bundle write transaction: READ COMMITTED, tag membership
    /// authorization, the hardware graph, then the field and tag catalog locks
    /// this writer stores.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        super::super::extras::tag_repository::lock_tag_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// One row under the caller's row scope. The writer's stored echo passes
    /// `None`: the mutation decision is its authority.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<CableBundleRecord>, AppError> {
        let mut query = QueryBuilder::new(concat!(
            "SELECT ",
            cable_bundle_fields!(),
            " FROM dcim_cablebundle cb WHERE cb.id = "
        ));
        query.push_bind(id);
        if let Some(predicate) = visibility {
            query.push(" AND ");
            push_visibility_expr(&mut query, predicate, &CABLE_BUNDLE_VISIBILITY);
        }
        let row = query
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(classify_sqlx_error_owned)?;
        row.as_ref().map(Self::parse_row).transpose()
    }

    /// Lock the persisted row the payload replaces.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<CableBundleRecord>, AppError> {
        let sql = concat!(
            "SELECT ",
            cable_bundle_fields!(),
            " FROM dcim_cablebundle cb WHERE cb.id = $1 FOR UPDATE OF cb"
        );
        let row = sqlx::query(sql)
            .bind(id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(classify_sqlx_error_owned)?;
        row.as_ref().map(Self::parse_row).transpose()
    }

    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<CableBundleRecord>, AppError> {
        Self::load(transaction.as_mut(), id, None).await
    }

    async fn insert(
        connection: &mut PgConnection,
        item: &NewCableBundle,
    ) -> Result<CableBundleRecord, AppError> {
        validate(
            Some(&item.name),
            item.description.as_deref(),
            item.custom_fields.as_ref(),
        )?;
        let row = sqlx::query(INSERT)
            .bind(item.id)
            .bind(&item.name)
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

    /// The candidate decision of one create. A bundle attaches no authorable
    /// reference, so the object identity is the whole decision.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                id,
                policy_attributes(),
            )
            .await
    }

    /// One create unit: candidate decision, the insert, the replay and the stored
    /// echo. The single writer wraps it in its own transaction; the bulk writer
    /// wraps each item in a savepoint of the batch transaction.
    async fn create_in_transaction(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        item: &NewCableBundle,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CableBundleRecord, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        Self::authorize_create_candidate(transaction, item.id, authorize).await?;
        lock_field_intent_batch(transaction, &inputs).await?;
        Self::insert(transaction.as_mut(), item).await?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(transaction, inputs)
            .await?;
        // The insert and its waits can outlive the first decision; replay the
        // stored candidate before the savepoint is released.
        Self::authorize_create_candidate(transaction, item.id, authorize).await?;
        Self::stored_row(transaction, item.id)
            .await?
            .ok_or_else(|| AppError::Database("Created cable bundle disappeared".into()))
    }
}

impl CableBundleRepository for SqlxCableBundleRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<CableBundleRecord>, AppError> {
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
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<String>,
        sort: Option<SortSpec>,
        visibility: &VisibilityPredicate,
    ) -> Result<(Vec<CableBundleRecord>, i64), AppError> {
        let visibility = (!visibility.is_always()).then_some(visibility);
        let mut query = QueryBuilder::new(concat!(
            "SELECT ",
            cable_bundle_fields!(),
            ", COUNT(*) OVER() AS total_count FROM dcim_cablebundle cb"
        ));
        push_filters(&mut query, search.as_deref(), visibility);
        push_order_by(&mut query, CABLE_BUNDLE_COLUMNS, sort.as_ref(), "name");
        query
            .push(" LIMIT ")
            .push_bind(i64::from(clamp_limit(limit)));
        query
            .push(" OFFSET ")
            .push_bind(i64::from(clamp_offset(offset)));
        let rows = query
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)?;
        let total = match rows.first() {
            Some(row) => row
                .try_get("total_count")
                .map_err(classify_sqlx_error_owned)?,
            None => {
                // The empty-page count fallback applies the same predicate, so a
                // total never counts a hidden row.
                let mut count = QueryBuilder::new("SELECT COUNT(*) FROM dcim_cablebundle cb");
                push_filters(&mut count, search.as_deref(), visibility);
                count
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(classify_sqlx_error_owned)?
            }
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        item: &NewCableBundle,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CableBundleRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record = self
            .create_in_transaction(&mut transaction, item, inputs, authorize)
            .await?;
        transaction.commit().await?;
        Ok(record)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateCableBundle,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<CableBundleRecord>, AppError> {
        validate(
            changes.name.as_deref(),
            changes.description.as_deref(),
            changes.custom_fields.as_ref(),
        )?;
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        if Self::lock_preimage(&mut transaction, id).await?.is_none() {
            return Ok(None);
        }
        // The object decision is taken on the locked row, before the write and
        // after every graph/catalog wait.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                policy_attributes(),
            )
            .await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        sqlx::query(UPDATE)
            .bind(id)
            .bind(&changes.name)
            .bind(&changes.description)
            .bind(&changes.comments)
            .bind(changes.owner_id.is_some())
            .bind(changes.owner_id.flatten())
            .bind(&changes.tags)
            .bind(&changes.custom_fields)
            .execute(&mut *transaction)
            .await
            .map_err(classify_sqlx_error_owned)?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        // Replay immediately before commit; the write may have waited on a row
        // lock.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                policy_attributes(),
            )
            .await?;
        let record = Self::stored_row(&mut transaction, id).await?;
        transaction.commit().await?;
        Ok(record)
    }

    async fn bulk_create(
        &self,
        items: &[NewCableBundle],
        mut inputs: HashMap<Uuid, Vec<ApplySecretFieldIntentInput>>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<CableBundleRecord>, AppError> {
        let mut inserted = Vec::new();
        let mut errors = Vec::new();

        // One batch transaction with one savepoint per item: a refused or failed
        // item rolls back alone while the others still commit.
        let mut transaction = self.begin_mutation().await?;
        super::super::bulk_insert::prepare(&mut transaction).await?;
        let batch_inputs: Vec<_> = inputs.values().flatten().cloned().collect();
        lock_field_intent_batch(&mut transaction, &batch_inputs).await?;

        for item in items {
            let mut savepoint = transaction.begin().await?;
            match self
                .create_in_transaction(
                    &mut savepoint,
                    item,
                    inputs.remove(&item.id).unwrap_or_default(),
                    authorize,
                )
                .await
            {
                Ok(record) => {
                    savepoint.commit().await?;
                    // The echo is rebuilt after the final replay below, so no value
                    // rendered before a later wait is returned as current.
                    inserted.push(record.id);
                }
                Err(error) => {
                    savepoint.rollback().await?;
                    errors.push(format!(
                        "Failed to insert cable bundle '{}': {error}",
                        item.name
                    ));
                }
            }
        }

        // An item inserted earlier completed its own replay before this batch
        // waited on a later item, so the whole batch is re-decided after that
        // wait. A failure here rolls back the owning transaction.
        let persisted: Vec<&NewCableBundle> = items
            .iter()
            .filter(|item| inserted.contains(&item.id))
            .collect();
        for item in &persisted {
            Self::authorize_create_candidate(&mut transaction, item.id, authorize).await?;
        }
        let mut created = Vec::with_capacity(persisted.len());
        for item in &persisted {
            created.push(
                Self::stored_row(&mut transaction, item.id)
                    .await?
                    .ok_or_else(|| {
                        AppError::Database("Bulk-created cable bundle disappeared".into())
                    })?,
            );
        }

        transaction.commit().await?;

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
                policy_attributes(),
            )
            .await?;
        if Self::lock_preimage(&mut transaction, id).await?.is_none() {
            return Err(AppError::NotFound("Cable bundle not found".to_string()));
        }
        let deleted = super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_cablebundle",
            id,
        )
        .await?;
        if deleted == 0 {
            return Err(AppError::NotFound("Cable bundle not found".to_string()));
        }
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

fn push_filters(
    builder: &mut QueryBuilder<Postgres>,
    search: Option<&str>,
    visibility: Option<&VisibilityPredicate>,
) {
    let mut state = WhereState::new();
    if let Some(visibility) = visibility {
        state.and(builder);
        push_visibility_expr(builder, visibility, &CABLE_BUNDLE_VISIBILITY);
    }
    push_search_ilike(
        builder,
        &mut state,
        &["external_id", "name", "description", "comments", "tags"],
        search,
    );
}

pub fn validate(
    name: Option<&str>,
    description: Option<&str>,
    custom_fields: Option<&serde_json::Value>,
) -> Result<(), AppError> {
    if let Some(name) = name {
        if name.trim().is_empty() || name.chars().count() > 100 {
            return Err(AppError::Validation(
                "name must contain 1 to 100 characters".to_string(),
            ));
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
