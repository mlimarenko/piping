//! Rack role repository — full CRUD over `dcim_rackrole`.
//!
//! Reads and mutations are decided by the caller's typed Inventory authority:
//! reads carry the compiled row predicate, and every mutation is decided on the
//! locked persisted row by [`InventoryMutationAuthorizer`] inside the one write
//! transaction that also applies the custom-field secret intents.

use std::collections::HashSet;
use std::sync::Arc;

use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::custom_fields::application::custom_field_value_service::stored_custom_fields_match_base;
use crate::errors::AppError;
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

/// Canonical content-type token of a rack role row.
pub const RACK_ROLE_CONTENT_TYPE: &str = "dcim.rackrole";

pub const RACK_ROLE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "external_id",
        "t.external_id",
        "inventory.rackRoles.columns.externalId",
    ),
    ListColumn::sortable("name", "t.name", "inventory.rackRoles.columns.name"),
    ListColumn::sortable("slug", "t.slug", "inventory.rackRoles.columns.slug"),
    ListColumn::sortable("color", "t.color", "inventory.rackRoles.columns.color"),
    ListColumn::sortable(
        "description",
        "t.description",
        "inventory.rackRoles.columns.description",
    ),
    ListColumn::sortable("tags", "t.tags", "inventory.rackRoles.columns.tags"),
    ListColumn::sortable(
        "piping_synced_at",
        "t.piping_synced_at",
        "inventory.rackRoles.columns.syncedAt",
    ),
];

/// The full row projection shared by the locked preimage and the stored result.
const ROW_PROJECTION: &str = "SELECT t.id, t.external_id, t.name, t.slug, t.color, t.description, \
     t.owner_id, t.tags, t.custom_field_data, t.piping_synced_at FROM dcim_rackrole t";

/// Representation of a `dcim_rackrole` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct RackRoleRecord {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub name: String,
    pub slug: String,
    pub color: Option<String>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
    pub custom_fields: Option<serde_json::Value>,
    pub piping_synced_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Input for creating a new `dcim_rackrole` row.
#[derive(Debug, Clone)]
pub struct NewRackRole {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub color: Option<String>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub custom_fields: Option<serde_json::Value>,
}

/// One bulk candidate: the parsed row plus the secret-field intents its own
/// payload produced. The intents are applied only if this exact candidate is
/// actually inserted, so a rejected duplicate leaves no secret reference behind.
#[derive(Debug, Clone)]
pub struct NewRackRoleCandidate {
    pub role: NewRackRole,
    pub secret_intents: Vec<ApplySecretFieldIntentInput>,
}

impl NewRackRoleCandidate {
    /// The validated intents of this candidate without consuming it.
    fn intents(&self) -> Vec<ApplySecretFieldIntentInput> {
        self.secret_intents.clone()
    }
}

/// Fields that may be updated on an existing `dcim_rackrole` row.
#[derive(Debug, Clone)]
pub struct UpdateRackRole {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub color: Option<String>,
    pub description: Option<String>,
    pub custom_fields: Option<serde_json::Value>,
    /// The stored custom-field map the payload was merged into. Present exactly
    /// when `custom_fields` is present; compared under the row lock before the
    /// merged map may replace the stored one.
    pub custom_fields_base: Option<serde_json::Value>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait RackRoleRepository: Send + Sync {
    /// The one rack-role read. `visibility` is the caller's typed Inventory row
    /// predicate; an internal metadata caller passes `None` deliberately.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<RackRoleRecord>, AppError>;
    /// The filtered candidate set of one rack-role page. The caller's typed row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<String>,
        sort: Option<SortSpec>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<RackRoleRecord>, i64), AppError>;
    /// Insert one rack role and its secret-field intents in one transaction,
    /// decided by the canonical authorizer on the candidate row.
    async fn create(
        &self,
        new_role: &NewRackRole,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<RackRoleRecord, AppError>;
    /// Replace the payload's own columns on the locked row. Tags, the owner and
    /// the import metadata belong to other owners and are never reset here.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateRackRole,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<RackRoleRecord>, AppError>;
    /// Atomic-authorization bulk insert: every candidate is decided before the
    /// first insert in the same transaction. A refusal rolls the whole batch
    /// back; an insert conflict keeps the existing per-item error contract.
    async fn bulk_create(
        &self,
        candidates: &[NewRackRoleCandidate],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<RackRoleRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxRackRoleRepository {
    pool: PgPool,
}

impl SqlxRackRoleRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<RackRoleRecord, AppError> {
        Ok(RackRoleRecord {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read rack_role id: {}", e)))?,
            external_id: row.try_get::<Option<i64>, _>("external_id").map_err(|e| {
                AppError::Database(format!("Failed to read rack_role external_id: {}", e))
            })?,
            name: row
                .try_get("name")
                .map_err(|e| AppError::Database(format!("Failed to read rack_role name: {}", e)))?,
            slug: row
                .try_get("slug")
                .map_err(|e| AppError::Database(format!("Failed to read rack_role slug: {}", e)))?,
            color: row.try_get::<Option<String>, _>("color").ok().flatten(),
            description: row
                .try_get::<Option<String>, _>("description")
                .ok()
                .flatten(),
            owner_id: row.try_get::<Option<Uuid>, _>("owner_id").map_err(|e| {
                AppError::Database(format!("Failed to read rack_role owner_id: {}", e))
            })?,
            tags: row.try_get::<Vec<String>, _>("tags").unwrap_or_default(),
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
            piping_synced_at: row
                .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("piping_synced_at")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read rack_role piping_synced_at: {}", e))
                })?,
        })
    }

    fn rack_role_definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(RACK_ROLE_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("Rack role content type is not registered".into()))
    }

    /// The exact policy projection: `dcim.rackrole` is a registered coarse
    /// public type, so its closed projection is the `object_type` discriminator
    /// and the registry declares no additional attribute keys.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": RACK_ROLE_CONTENT_TYPE })
    }

    /// The one canonical rack-role write transaction. Isolation and the shared
    /// membership/graph/field-catalog locks match every other native Inventory
    /// writer, so the request decides against authority that is current when its
    /// row and intent locks are granted.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *transaction)
            .await?;
        crate::inventory::application::tag_authorization::authorize_native_memberships(
            &mut transaction,
        )
        .await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    async fn locked_original(
        transaction: &mut Transaction<'_, Postgres>,
        role_id: Uuid,
    ) -> Result<RackRoleRecord, AppError> {
        let mut query = QueryBuilder::<Postgres>::new(ROW_PROJECTION);
        query
            .push(" WHERE t.id = ")
            .push_bind(role_id)
            .push(" FOR UPDATE");
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock rack_role: {}", e)))?
            .ok_or_else(|| AppError::NotFound("Rack role not found".to_string()))?;
        Self::parse_row(&row)
    }

    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        role_id: Uuid,
    ) -> Result<RackRoleRecord, AppError> {
        let mut query = QueryBuilder::<Postgres>::new(ROW_PROJECTION);
        query.push(" WHERE t.id = ").push_bind(role_id);
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to reload rack_role: {}", e)))?
            .ok_or_else(|| AppError::NotFound("Rack role not found".to_string()))?;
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
                "t.color",
                "t.description",
                "t.tags",
            ],
            search,
        );
        if let Some(predicate) = visibility {
            let definition = Self::rack_role_definition()?;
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

impl RackRoleRepository for SqlxRackRoleRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<RackRoleRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(ROW_PROJECTION);
        builder.push(" WHERE t.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            let definition = Self::rack_role_definition()?;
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
            .map_err(|e| AppError::Database(format!("Failed to load rack_role: {}", e)))?;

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
    ) -> Result<(Vec<RackRoleRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::new(
            r#"
            SELECT t.id, t.external_id, t.name, t.slug, t.color, t.description,
                   t.owner_id, t.tags, t.custom_field_data, t.piping_synced_at,
                   COUNT(*) OVER() AS total_count
            FROM dcim_rackrole t
            "#,
        );
        Self::push_list_filters(&mut builder, search.as_deref(), visibility)?;
        push_order_by(&mut builder, RACK_ROLE_COLUMNS, sort.as_ref(), "t.name");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list rack_roles: {}", e)))?;

        let total: i64 = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read rack_role total_count: {}", e))
            })?,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count = QueryBuilder::new("SELECT COUNT(*) FROM dcim_rackrole t");
                Self::push_list_filters(&mut count, search.as_deref(), visibility)?;
                count
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|e| AppError::Database(format!("Failed to count rack_roles: {}", e)))?
            }
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<RackRoleRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_role: &NewRackRole,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<RackRoleRecord, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_role.id,
                Self::projection(),
            )
            .await?;
        let color = new_role.color.clone().unwrap_or_default();
        let description = new_role.description.clone().unwrap_or_default();
        sqlx::query(
            r#"
            INSERT INTO dcim_rackrole (
                id, custom_field_data, name, slug, color, description, comments,
                owner_id, tags
            )
            VALUES ($1, COALESCE($2, '{}'::jsonb), $3, $4, $5, $6, '', $7, '{}')
            "#,
        )
        .bind(new_role.id)
        .bind(new_role.custom_fields.clone())
        .bind(&new_role.name)
        .bind(&new_role.slug)
        .bind(&color)
        .bind(&description)
        .bind(new_role.owner_id)
        .execute(&mut *transaction)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
        Self::apply_intents(&mut transaction, &self.pool, inputs).await?;
        // Replay after the SQL and before the commit: authority committed while
        // this request waited must be observed, and a refusal rolls the row back.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_role.id,
                Self::projection(),
            )
            .await?;
        let stored = Self::stored_row(&mut transaction, new_role.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateRackRole,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<RackRoleRecord>, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        let original = Self::locked_original(&mut transaction, id).await?;
        // The locked stored row and the effective row decide through the same
        // closed projection: `dcim.rackrole` is coarse, so the projection is the
        // `object_type` discriminator and no attribute can differ between them.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        // Authority is decided on the locked row; only then may a stale
        // custom-field merge be refused. The base and the locked map must name
        // the same stored value, otherwise a concurrent writer's value — or its
        // secret reference — would be overwritten below.
        if changes.custom_fields.is_some() {
            let base = changes.custom_fields_base.as_ref().ok_or_else(|| {
                AppError::Internal(
                    "Rack role custom-field write requires the validated base".into(),
                )
            })?;
            if !stored_custom_fields_match_base(original.custom_fields.as_ref(), base) {
                return Err(AppError::Conflict(
                    "Rack role custom fields changed since they were validated; retry the update"
                        .to_string(),
                ));
            }
        }
        let name = changes
            .name
            .clone()
            .unwrap_or_else(|| original.name.clone());
        let slug = changes
            .slug
            .clone()
            .unwrap_or_else(|| original.slug.clone());
        let color = if changes.color.is_some() {
            changes.color.clone()
        } else {
            original.color.clone()
        };
        let description = if changes.description.is_some() {
            changes.description.clone()
        } else {
            original.description.clone()
        };
        // The payload edits only its own columns. Tags, the owner and the import
        // metadata belong to other owners and are never reset here.
        let result = sqlx::query(
            r#"
            UPDATE dcim_rackrole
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
        .map_err(crate::errors::classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Rack role not found".to_string()));
        }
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
        candidates: &[NewRackRoleCandidate],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<RackRoleRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        super::super::bulk_insert::prepare(&mut transaction).await?;
        // The intent owners are locked in the canonical order before any row
        // lock, so the later application re-enters the same transaction-scoped
        // advisories instead of inverting the order.
        let all_intents: Vec<ApplySecretFieldIntentInput> = candidates
            .iter()
            .flat_map(NewRackRoleCandidate::intents)
            .collect();
        let all_intents =
            SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(all_intents)?;
        lock_field_intent_batch(&mut transaction, &all_intents).await?;
        // Every concrete candidate is decided in this transaction before the
        // first insert. A refusal aborts the batch; insert conflicts keep the
        // per-item error contract.
        for candidate in candidates {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    candidate.role.id,
                    Self::projection(),
                )
                .await?;
        }
        let result = super::super::bulk_insert::execute_in_transaction(
            &mut transaction,
            candidates,
            |connection, candidate| {
                Box::pin(async move {
                    let item = &candidate.role;
                    let color = item.color.clone().unwrap_or_default();
                    let description = item.description.clone().unwrap_or_default();
                    sqlx::query(
                        r#"
                INSERT INTO dcim_rackrole (
                    id, custom_field_data, name, slug, color, description, comments,
                    owner_id, tags
                )
                VALUES ($1, COALESCE($2, '{}'::jsonb), $3, $4, $5, $6, '', $7, '{}')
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
                    .map_err(|error| {
                        format!("Failed to insert rack_role '{}': {error}", item.name)
                    })?;

                    Ok(RackRoleRecord {
                        id: item.id,
                        external_id: None,
                        name: item.name.clone(),
                        slug: item.slug.clone(),
                        color: Some(color),
                        description: Some(description),
                        owner_id: item.owner_id,
                        tags: Vec::new(),
                        custom_fields: item.custom_fields.clone(),
                        piping_synced_at: None,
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
            if !created_ids.contains(&candidate.role.id) {
                continue;
            }
            let intents = candidate.intents();
            let intents =
                SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(intents)?;
            Self::apply_intents(&mut transaction, &self.pool, intents).await?;
        }
        // Replay the decision of every row this transaction will commit.
        for candidate in candidates {
            if !created_ids.contains(&candidate.role.id) {
                continue;
            }
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    candidate.role.id,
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
            "dcim_rackrole",
            id,
        )
        .await?;
        // The guard scans and locks referencing racks and secret consumers after
        // the first decision; re-authorize the same identity before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
