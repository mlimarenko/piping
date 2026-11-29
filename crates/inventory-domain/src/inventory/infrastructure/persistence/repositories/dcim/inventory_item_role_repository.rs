//! Inventory item role repository — typed read scope, admin-owned owner label
//! and transaction-bound writers.
//!
//! `dcim.inventoryitemrole` is a registered coarse public type: its closed
//! projection is the row identity plus the `object_type` discriminator, so no
//! tenant/owner facet is invented. The caller's typed `Read × Inventory` row
//! predicate decides the page, the `COUNT(*) OVER()` total and the empty-page
//! count fallback.
//!
//! `owner_id` is a foreign key to the admin-owned `users_owner` model, not a
//! public authorable field and not an Inventory policy class: its rendered
//! `owner_name` is that owner's stored `name`, read with the readable role row
//! and re-read on the writer's own transaction for the echo.
//!
//! A role is catalog data: it writes no hardware graph. A write that touches
//! `custom_field_data` takes the canonical membership then field-catalog lock
//! order and applies its validated secret intents inside the same transaction, so
//! the stored document never carries a managed secret and its bindings join the
//! row atomically.
//!
//! Runtime sqlx only (`sqlx::query` + `.bind`) so the crate type-checks and the
//! contract verifies via `cargo check` without a database.

use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{Acquire, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_and, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::custom_fields::application::custom_field_value_service::stored_custom_fields_match_base;
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of an inventory item role.
const INVENTORY_ITEM_ROLE_CONTENT_TYPE: &str = "dcim.inventoryitemrole";

/// The row predicate of `dcim.inventoryitemrole`. The class is a registered
/// coarse public type with empty declared keys, so a stored constraint naming
/// another facet is unrepresentable here and compiles to "no row", never to an
/// invented column.
const INVENTORY_ITEM_ROLE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "iir.id",
    object_type: "'dcim.inventoryitemrole'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn inventory_item_role_policy_attributes() -> Value {
    json!({"object_type": INVENTORY_ITEM_ROLE_CONTENT_TYPE})
}

pub const INVENTORY_ITEM_ROLE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "name", "inventory.inventoryItemRoles.columns.name"),
    ListColumn::sortable("slug", "slug", "inventory.inventoryItemRoles.columns.slug"),
    ListColumn::sortable(
        "color",
        "color",
        "inventory.inventoryItemRoles.columns.color",
    ),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.inventoryItemRoles.columns.description",
    ),
    ListColumn::fk_filter(
        "owner_id",
        "owner_id",
        "owner_id",
        "owner_id",
        "users",
        "inventory.inventoryItemRoles.columns.owner",
    ),
];

/// Representation of a `dcim_inventoryitemrole` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct InventoryItemRoleRecord {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub color: Option<String>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub owner_name: Option<String>,
    pub custom_fields: Option<serde_json::Value>,
}

/// Input for creating a new `dcim_inventoryitemrole` row.
#[derive(Debug, Clone)]
pub struct NewInventoryItemRole {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub color: Option<String>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub custom_fields: Option<serde_json::Value>,
}

/// Fields that may be updated on an existing `dcim_inventoryitemrole` row.
#[derive(Debug, Clone)]
pub struct UpdateInventoryItemRole {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub color: Option<String>,
    pub description: Option<String>,
    /// The sanitized non-secret document. `None` means the payload omitted the
    /// field and the stored column keeps its value and bindings.
    pub custom_fields: Option<serde_json::Value>,
    /// The stored document the payload was validated against. Required whenever
    /// `custom_fields` is set, and re-checked under the row lock so a concurrent
    /// custom-field or secret-reference write is never overwritten.
    pub custom_fields_base: Option<serde_json::Value>,
}

/// One bulk-create candidate together with the secret bindings its stored
/// document declares.
#[derive(Debug, Clone)]
pub struct NewInventoryItemRoleWithIntents {
    pub role: NewInventoryItemRole,
    pub secret_intents: Vec<ApplySecretFieldIntentInput>,
}

/// Result of a bulk-create operation.
#[derive(Debug, Clone)]
pub struct BulkInventoryItemRoleResult {
    pub created: Vec<InventoryItemRoleRecord>,
    pub errors: Vec<String>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait InventoryItemRoleRepository: Send + Sync {
    /// The one role detail read: the caller's typed Inventory row predicate
    /// decides the row, and `owner_name` follows the readable row.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<InventoryItemRoleRecord>, AppError>;
    async fn list(
        &self,
        visibility: Option<&VisibilityPredicate>,
        limit: Option<u32>,
        offset: Option<u32>,
        owner_id: &[Uuid],
        search: Option<String>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<InventoryItemRoleRecord>, i64), AppError>;
    /// Insert one role, decided by the canonical authorizer on the candidate row.
    /// `owner_id` is not authored, so a create attaches no reference; the secret
    /// intents of its validated custom fields join the row's own transaction.
    async fn create(
        &self,
        new_role: &NewInventoryItemRole,
        secret_intents: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<InventoryItemRoleRecord, AppError>;
    /// Apply the payload's own columns to the locked row.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateInventoryItemRole,
        secret_intents: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<InventoryItemRoleRecord>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewInventoryItemRoleWithIntents],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkInventoryItemRoleResult, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// The one row projection of a role: the row plus its admin-owned
/// `users_owner` label. Read candidates, the detail read and the writer's echo
/// all render the same label.
const INVENTORY_ITEM_ROLE_SELECT: &str = r#"
            SELECT iir.id, iir.name, iir.slug, iir.color, iir.description,
                   iir.owner_id, o.name AS owner_name, iir.custom_field_data
            FROM dcim_inventoryitemrole iir
            LEFT JOIN users_owner o ON o.id = iir.owner_id
            "#;

#[derive(Clone)]
pub struct SqlxInventoryItemRoleRepository {
    pool: PgPool,
}

impl SqlxInventoryItemRoleRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction for a role that writes
    /// `custom_field_data`: READ COMMITTED, tag memberships, then the field
    /// catalog. A role still writes no hardware graph.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = self.begin_delete().await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// The memberships-only transaction of a role delete, which touches no custom
    /// field and therefore takes no field-catalog lock.
    async fn begin_delete(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *transaction)
            .await?;
        crate::inventory::application::tag_authorization::authorize_native_memberships(
            &mut transaction,
        )
        .await?;
        Ok(transaction)
    }

    /// The secret-intent applier bound to this repository's pool.
    fn secret_intents(&self) -> SecretFieldIntentService<SqlxSecretRepository> {
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
    }

    /// The custom-field merge base of one role write. This is a deliberate
    /// metadata read without a row policy: the write itself is decided inside its
    /// transaction, and a required custom field the payload omits keeps its stored
    /// value.
    pub async fn stored_custom_fields(&self, id: Uuid) -> Result<serde_json::Value, AppError> {
        let stored: Option<Option<serde_json::Value>> = sqlx::query_scalar(
            "SELECT custom_field_data FROM dcim_inventoryitemrole WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| {
            AppError::Database(format!(
                "Failed to read inventory_item_role custom fields: {}",
                e
            ))
        })?;
        Ok(stored.flatten().unwrap_or_else(|| json!({})))
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored values an omission keeps; its label is not
    /// part of the decision and stays unprojected.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<InventoryItemRoleRecord>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT id, name, slug, color, description,
                   owner_id, NULL::text AS owner_name, custom_field_data
            FROM dcim_inventoryitemrole
            WHERE id = $1
            FOR UPDATE
            "#,
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock inventory_item_role: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction: the same row
    /// projection and `users_owner` label as the detail read, without the row
    /// predicate — the mutation decision is the writer's authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<InventoryItemRoleRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(INVENTORY_ITEM_ROLE_SELECT);
        builder.push(" WHERE iir.id = ").push_bind(id);
        let row = builder
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to load inventory_item_role: {}", e))
            })?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The one insert owner shared by the single and bulk writers.
    async fn insert_row(
        transaction: &mut Transaction<'_, Postgres>,
        new_role: &NewInventoryItemRole,
    ) -> Result<(), AppError> {
        let color = new_role.color.clone().unwrap_or_default();
        let description = new_role.description.clone().unwrap_or_default();

        sqlx::query(
            r#"
            INSERT INTO dcim_inventoryitemrole (
                id, custom_field_data, name, slug, color, description, comments,
                owner_id
            )
            VALUES ($1, COALESCE($2, '{}'::jsonb), $3, $4, $5, $6, '', $7)
            "#,
        )
        .bind(new_role.id)
        .bind(new_role.custom_fields.clone())
        .bind(&new_role.name)
        .bind(&new_role.slug)
        .bind(&color)
        .bind(&description)
        .bind(new_role.owner_id)
        .execute(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create inventory_item_role: {}", e)))?;
        Ok(())
    }

    /// The candidate decision of one create. A role has no authorable reference,
    /// so this is the object identity only; the bulk batch replays it for every
    /// inserted candidate immediately before the owning commit.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        new_role: &NewInventoryItemRole,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_role.id,
                inventory_item_role_policy_attributes(),
            )
            .await
    }

    /// One create unit: candidate decision, the insert, the validated secret
    /// intents, the replay and the stored echo. The single writer wraps it in its
    /// own transaction; the bulk writer wraps each item in a savepoint of the
    /// batch transaction. The caller has already taken the intent locks.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        intents_service: SecretFieldIntentService<SqlxSecretRepository>,
        validated_intents: Vec<ApplySecretFieldIntentInput>,
        new_role: &NewInventoryItemRole,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<InventoryItemRoleRecord, AppError> {
        Self::authorize_create_candidate(transaction, new_role, authorize).await?;

        Self::insert_row(transaction, new_role).await?;

        // A managed secret is bound to the row that now exists; both join this
        // transaction, so a refused intent never leaves a half-written document.
        intents_service
            .apply_intents_in_transaction(transaction, validated_intents)
            .await?;

        // The insert and its FK/uniqueness waits can outlive the first decision;
        // replay the stored identity before the savepoint is released.
        Self::authorize_create_candidate(transaction, new_role, authorize).await?;

        Self::stored_row(transaction, new_role.id)
            .await?
            .ok_or_else(|| {
                AppError::Database("Created inventory item role disappeared".to_string())
            })
    }

    /// One bulk item: take its intent locks on the item's own savepoint, then run
    /// the shared create unit, so a refused candidate or intent rolls back only
    /// this item.
    async fn create_item_in_savepoint(
        savepoint: &mut Transaction<'_, Postgres>,
        intents_service: SecretFieldIntentService<SqlxSecretRepository>,
        validated_intents: Vec<ApplySecretFieldIntentInput>,
        new_role: &NewInventoryItemRole,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<InventoryItemRoleRecord, AppError> {
        lock_field_intent_batch(savepoint, &validated_intents).await?;
        Self::create_in_transaction(
            savepoint,
            intents_service,
            validated_intents,
            new_role,
            authorize,
        )
        .await
    }

    fn parse_row(row: &PgRow) -> Result<InventoryItemRoleRecord, AppError> {
        Ok(InventoryItemRoleRecord {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read inventory_item_role id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read inventory_item_role name: {}", e))
            })?,
            slug: row.try_get("slug").map_err(|e| {
                AppError::Database(format!("Failed to read inventory_item_role slug: {}", e))
            })?,
            color: row.try_get::<Option<String>, _>("color").ok().flatten(),
            description: row
                .try_get::<Option<String>, _>("description")
                .ok()
                .flatten(),
            owner_id: row.try_get::<Option<Uuid>, _>("owner_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read inventory_item_role owner_id: {}",
                    e
                ))
            })?,
            owner_name: row
                .try_get::<Option<String>, _>("owner_name")
                .ok()
                .flatten(),
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
        })
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        where_state: &mut WhereState,
        owner_id: &[Uuid],
        search: Option<&str>,
    ) {
        push_uuid_in(builder, where_state, "owner_id", owner_id);
        push_search_ilike(
            builder,
            where_state,
            &["name", "slug", "color", "description"],
            search,
        );
    }
}

impl InventoryItemRoleRepository for SqlxInventoryItemRoleRepository {
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<InventoryItemRoleRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(INVENTORY_ITEM_ROLE_SELECT);
        builder.push(" WHERE iir.id = ").push_bind(id);
        if !visibility.is_always() {
            push_visibility_and(
                &mut builder,
                visibility,
                &INVENTORY_ITEM_ROLE_VISIBILITY_COLUMNS,
            );
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to load inventory_item_role: {}", e))
            })?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    async fn list(
        &self,
        visibility: Option<&VisibilityPredicate>,
        limit: Option<u32>,
        offset: Option<u32>,
        owner_id: &[Uuid],
        search: Option<String>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<InventoryItemRoleRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::new(
            r#"
            SELECT id, name, slug, color, description, owner_id, owner_name, custom_field_data,
                   COUNT(*) OVER() AS total_count
            FROM (
            "#,
        );
        builder.push(INVENTORY_ITEM_ROLE_SELECT);
        if let Some(visibility) = visibility {
            builder.push(" WHERE ");
            push_visibility_expr(
                &mut builder,
                visibility,
                &INVENTORY_ITEM_ROLE_VISIBILITY_COLUMNS,
            );
        }
        builder.push(") inventory_item_role_rows");
        let mut where_state = WhereState::new();
        Self::push_list_filters(&mut builder, &mut where_state, owner_id, search.as_deref());
        push_order_by(
            &mut builder,
            INVENTORY_ITEM_ROLE_COLUMNS,
            sort.as_ref(),
            "name",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!("Failed to list inventory_item_roles: {}", e))
        })?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read inventory_item_role total_count: {}",
                    e
                ))
            })?,
            None => {
                let mut count_builder =
                    QueryBuilder::new("SELECT COUNT(*) FROM dcim_inventoryitemrole iir");
                let mut count_where = WhereState::new();
                if let Some(visibility) = visibility {
                    count_where.and(&mut count_builder);
                    push_visibility_expr(
                        &mut count_builder,
                        visibility,
                        &INVENTORY_ITEM_ROLE_VISIBILITY_COLUMNS,
                    );
                }
                Self::push_list_filters(
                    &mut count_builder,
                    &mut count_where,
                    owner_id,
                    search.as_deref(),
                );
                count_builder
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|e| {
                        AppError::Database(format!("Failed to count inventory_item_roles: {}", e))
                    })?
            }
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<InventoryItemRoleRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_role: &NewInventoryItemRole,
        secret_intents: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<InventoryItemRoleRecord, AppError> {
        let validated =
            SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(secret_intents)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &validated).await?;
        let record = Self::create_in_transaction(
            &mut transaction,
            self.secret_intents(),
            validated,
            new_role,
            authorize,
        )
        .await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateInventoryItemRole,
        secret_intents: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<InventoryItemRoleRecord>, AppError> {
        let validated =
            SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(secret_intents)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &validated).await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row. Update needs its own
        // action only: the payload has no authorable reference, so no standalone
        // role read is claimed.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                inventory_item_role_policy_attributes(),
            )
            .await?;
        // Authority is decided on the locked row; only then may a stale
        // custom-field merge be refused. The base and the locked map must name the
        // same stored value, otherwise a concurrent custom-field or secret
        // reference write would be overwritten by this snapshot.
        if changes.custom_fields.is_some() {
            let base = changes.custom_fields_base.as_ref().ok_or_else(|| {
                AppError::Internal(
                    "Inventory item role custom-field write requires the validated base".into(),
                )
            })?;
            if !stored_custom_fields_match_base(existing.custom_fields.as_ref(), base) {
                return Err(AppError::Conflict(
                    "Inventory item role custom fields changed since they were validated; retry \
                     the update"
                        .to_string(),
                ));
            }
        }

        let name = changes.name.clone().unwrap_or(existing.name);
        let slug = changes.slug.clone().unwrap_or(existing.slug);
        let color = if changes.color.is_some() {
            changes.color.clone()
        } else {
            existing.color
        };
        let description = if changes.description.is_some() {
            changes.description.clone()
        } else {
            existing.description
        };

        // An omitted payload keeps the stored document and its bindings; only an
        // explicit payload replaces the columns it validated.
        sqlx::query(
            r#"
            UPDATE dcim_inventoryitemrole
            SET name = $2,
                slug = $3,
                color = $4,
                description = $5,
                custom_field_data = COALESCE($6, custom_field_data)
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(&slug)
        .bind(color.clone().unwrap_or_default())
        .bind(description.clone().unwrap_or_default())
        .bind(changes.custom_fields.clone())
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update inventory_item_role: {}", e)))?;

        self.secret_intents()
            .apply_intents_in_transaction(&mut transaction, validated)
            .await?;

        // Replay immediately before commit; the write may have waited on a row
        // lock, a uniqueness check or a secret binding.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                inventory_item_role_policy_attributes(),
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
        items: &[NewInventoryItemRoleWithIntents],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkInventoryItemRoleResult, AppError> {
        let mut inserted = Vec::new();
        let mut errors = Vec::new();

        // One batch transaction with one savepoint per item: a refused or failed
        // item — including a rejected secret intent — rolls back alone while the
        // others still commit. Constraints are made immediate so a duplicate
        // name/slug surfaces inside its own savepoint.
        let mut transaction = self.begin_mutation().await?;
        super::super::bulk_insert::prepare(&mut transaction).await?;

        for item in items {
            let validated = match SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(
                item.secret_intents.clone(),
            ) {
                Ok(validated) => validated,
                Err(error) => {
                    errors.push(format!(
                        "Failed to insert inventory_item_role '{}': {}",
                        item.role.name, error
                    ));
                    continue;
                }
            };
            let mut savepoint = transaction.begin().await.map_err(|error| {
                AppError::Database(format!("Failed to open savepoint: {error}"))
            })?;
            match Self::create_item_in_savepoint(
                &mut savepoint,
                self.secret_intents(),
                validated,
                &item.role,
                authorize,
            )
            .await
            {
                Ok(record) => {
                    savepoint.commit().await.map_err(|error| {
                        AppError::Database(format!("Failed to release savepoint: {error}"))
                    })?;
                    // The echo is rebuilt after the final replay below.
                    inserted.push(record.id);
                }
                Err(error) => {
                    savepoint.rollback().await.map_err(|rollback_error| {
                        AppError::Database(format!(
                            "Failed to roll back savepoint: {rollback_error}"
                        ))
                    })?;
                    errors.push(format!(
                        "Failed to insert inventory_item_role '{}': {}",
                        item.role.name, error
                    ));
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's lock, so the current authority of the whole
        // batch must be re-decided after that wait. A failure here rolls back the
        // owning transaction instead of persisting a stale decision.
        let persisted: Vec<&NewInventoryItemRole> = items
            .iter()
            .map(|item| &item.role)
            .filter(|role| inserted.contains(&role.id))
            .collect();
        for role in &persisted {
            Self::authorize_create_candidate(&mut transaction, role, authorize).await?;
        }
        let mut created = Vec::with_capacity(persisted.len());
        for role in &persisted {
            created.push(
                Self::stored_row(&mut transaction, role.id)
                    .await?
                    .ok_or_else(|| {
                        AppError::Database(
                            "Bulk-created inventory item role disappeared".to_string(),
                        )
                    })?,
            );
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!(
                "Failed to commit bulk inventory_item_role insert: {}",
                e
            ))
        })?;

        Ok(BulkInventoryItemRoleResult { created, errors })
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // A delete touches no custom field, so it takes the memberships-only
        // transaction and no field-catalog lock.
        let mut transaction = self.begin_delete().await?;
        // Delete authority is decided on the requested identity inside the write
        // transaction, before the shared guard scans the graph.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                inventory_item_role_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove; a missing row keeps
        // the established idempotent 204 contract.
        if Self::lock_preimage(&mut transaction, id).await?.is_some() {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                "dcim_inventoryitemrole",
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
                inventory_item_role_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
