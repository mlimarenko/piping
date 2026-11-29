use serde_json::json;
use sqlx::{FromRow, PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use std::sync::Arc;
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::closed_reference_projection;
use crate::inventory::domain::content_type;
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;

use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::domain::dcim::module_type_profile::ModuleTypeProfile;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a module type profile row.
pub const MODULE_TYPE_PROFILE_CONTENT_TYPE: &str = "dcim.moduletypeprofile";

/// The optional owner label. `users.owner` is an admin-owned label model, so its
/// closed projection carries the discriminator only and the existing coarse
/// Inventory `Read` decision on the owner id is preserved.
const MODULE_TYPE_PROFILE_OWNER_CONTENT_TYPE: &str = "users.owner";

/// The row predicate of `dcim.moduletypeprofile`. The class is a registered
/// coarse public type with empty declared keys, so a stored constraint naming
/// another facet compiles to "no row", never to an invented column.
const MODULE_TYPE_PROFILE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'dcim.moduletypeprofile'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn module_type_profile_policy_attributes() -> serde_json::Value {
    json!({ "object_type": MODULE_TYPE_PROFILE_CONTENT_TYPE })
}

#[derive(Debug, Default)]
pub struct ModuleTypeProfileChanges {
    pub name: Option<String>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub schema: Option<Option<serde_json::Value>>,
    pub owner_id: Option<Option<Uuid>>,
    pub custom_fields: Option<serde_json::Value>,
    pub tags: Option<Vec<String>>,
}

pub const MODULE_TYPE_PROFILE_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "owner_id",
        "owner_id",
        "owner_id",
        "owner_id",
        "owners",
        "inventory.resources.fields.owner",
    ),
    ListColumn::sortable("name", "name", "inventory.resources.fields.name"),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.resources.fields.description",
    ),
    ListColumn::sortable(
        "comments",
        "comments",
        "inventory.resources.fields.comments",
    ),
];

/// The one row projection shared by the list candidate set, the detail read and
/// the writer's stored echo.
const MODULE_TYPE_PROFILE_SELECT_HEAD: &str = "SELECT t.id, t.name, t.description, t.comments, t.schema, t.owner_id, \
     t.custom_field_data AS custom_fields, t.tags, t.created, t.last_updated";

const MODULE_TYPE_PROFILE_SELECT_FROM: &str = " FROM dcim_moduletypeprofile t";

#[derive(Clone)]
pub struct SqlxModuleTypeProfileRepository {
    pool: PgPool,
}

impl SqlxModuleTypeProfileRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, the hardware graph and the custom-field catalog. A profile
    /// writes `tags`, `custom_field_data` and its secret intents, so it takes the
    /// field-catalog lock.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        super::super::extras::tag_repository::lock_tag_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// One row under the caller's typed Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ModuleTypeProfile>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(MODULE_TYPE_PROFILE_SELECT_HEAD);
        builder.push(MODULE_TYPE_PROFILE_SELECT_FROM);
        builder.push(" WHERE t.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(
                &mut builder,
                predicate,
                &MODULE_TYPE_PROFILE_VISIBILITY_COLUMNS,
            );
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to load module type profile: {}", e))
            })?;
        row.as_ref()
            .map(ModuleTypeProfile::from_row)
            .transpose()
            .map_err(classify_sqlx_error_owned)
    }

    /// Lock the persisted row the payload replaces and return its stored owner,
    /// the only reference the payload can change.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<Option<Uuid>>, AppError> {
        sqlx::query_scalar(
            "SELECT owner_id FROM dcim_moduletypeprofile t WHERE t.id = $1 FOR UPDATE OF t",
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(classify_sqlx_error_owned)
    }

    /// The post-mutation read-back on the writer's own transaction. No preflight
    /// scope is restated and no row predicate is claimed — the mutation decision
    /// is the writer's authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<ModuleTypeProfile, AppError> {
        Self::load(transaction.as_mut(), id, None)
            .await?
            .ok_or_else(|| AppError::NotFound("Module type profile not found".into()))
    }

    /// Read-authorize the supplied owner row on its own persisted identity,
    /// locked `FOR SHARE` first so authority is decided on the row that will
    /// actually be referenced. A missing owner keeps the established validation
    /// message.
    async fn authorize_owner_reference(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        owner_id: Uuid,
    ) -> Result<(), AppError> {
        let definition = content_type::by_token(MODULE_TYPE_PROFILE_OWNER_CONTENT_TYPE)
            .ok_or_else(|| {
                AppError::Internal("users.owner content type is not registered".into())
            })?;
        let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
        query
            .push(definition.table)
            .push(" t WHERE t.id = ")
            .push_bind(owner_id)
            .push(" FOR SHARE");
        let row: Option<serde_json::Value> = query
            .build_query_scalar()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(classify_sqlx_error_owned)?;
        let row = row.ok_or_else(|| AppError::Validation("owner_id does not exist".into()))?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Read,
                owner_id,
                closed_reference_projection(MODULE_TYPE_PROFILE_OWNER_CONTENT_TYPE, &row)?,
            )
            .await
    }

    pub async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ModuleTypeProfile>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(
            &mut connection,
            id,
            (!visibility.is_always()).then_some(visibility),
        )
        .await
    }

    pub async fn create_with_secret_intents(
        &self,
        item: &ModuleTypeProfile,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ModuleTypeProfile, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        // The object decision precedes the reference, so an unauthorized caller
        // cannot probe an owner.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                module_type_profile_policy_attributes(),
            )
            .await?;
        if let Some(owner_id) = item.owner_id {
            Self::authorize_owner_reference(&mut transaction, authorize, owner_id).await?;
        }
        sqlx::query("INSERT INTO dcim_moduletypeprofile (id,name,description,comments,schema,owner_id,custom_field_data,tags,created,last_updated) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,NOW(),NOW())")
            .bind(item.id).bind(&item.name).bind(&item.description).bind(&item.comments).bind(&item.schema).bind(item.owner_id).bind(&item.custom_fields)
            .bind(&item.tags)
            .execute(&mut *transaction).await.map_err(classify_sqlx_error_owned)?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        // Replay every decision after the SQL and before the commit: authority
        // committed while this request waited must be observed, and a refusal rolls
        // the INSERT back.
        if let Some(owner_id) = item.owner_id {
            Self::authorize_owner_reference(&mut transaction, authorize, owner_id).await?;
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                module_type_profile_policy_attributes(),
            )
            .await?;
        let stored = Self::stored_row(&mut transaction, item.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    pub async fn update_with_secret_intents(
        &self,
        id: Uuid,
        changes: &ModuleTypeProfileChanges,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ModuleTypeProfile>, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        let Some(previous_owner_id) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // Update needs its own action only, decided on the locked preimage.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                module_type_profile_policy_attributes(),
            )
            .await?;
        // Only an owner the payload actually changes is read.
        if let Some(owner_id) = changes.owner_id.flatten()
            && previous_owner_id != Some(owner_id)
        {
            Self::authorize_owner_reference(&mut transaction, authorize, owner_id).await?;
        }
        let mut query = QueryBuilder::new("UPDATE dcim_moduletypeprofile SET last_updated=NOW()");
        macro_rules! assignment {
            ($field:ident) => {
                if let Some(value) = &changes.$field {
                    query
                        .push(concat!(", ", stringify!($field), " = "))
                        .push_bind(value);
                }
            };
        }
        assignment!(name);
        assignment!(description);
        assignment!(comments);
        assignment!(schema);
        assignment!(owner_id);
        assignment!(tags);
        if let Some(value) = &changes.custom_fields {
            query
                .push(", custom_field_data = custom_field_data || ")
                .push_bind(value);
        }
        query.push(" WHERE id = ").push_bind(id);
        let updated = query
            .build()
            .execute(&mut *transaction)
            .await
            .map_err(classify_sqlx_error_owned)?;
        if updated.rows_affected() == 0 {
            return Ok(None);
        }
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
                module_type_profile_policy_attributes(),
            )
            .await?;
        let stored = Self::stored_row(&mut transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    pub async fn delete(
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
                module_type_profile_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove.
        if Self::lock_preimage(&mut transaction, id).await?.is_none() {
            return Err(AppError::NotFound("Module type profile not found".into()));
        }
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_moduletypeprofile",
            id,
        )
        .await?;
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                module_type_profile_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// One page of profiles, scoped by the caller's typed Inventory row predicate
    /// in the same `WHERE` as search, filter, ordering, the count and the
    /// empty-page fallback.
    pub async fn list_paginated(
        &self,
        search: Option<String>,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
        owner_ids: &[Uuid],
        visibility: &VisibilityPredicate,
    ) -> Result<(Vec<ModuleTypeProfile>, i64), AppError> {
        let visibility = (!visibility.is_always()).then_some(visibility);

        fn filters(
            q: &mut QueryBuilder<Postgres>,
            visibility: Option<&VisibilityPredicate>,
            search: Option<&str>,
            owner_ids: &[Uuid],
        ) {
            let mut where_state = WhereState::new();
            if let Some(predicate) = visibility {
                where_state.and(q);
                push_visibility_expr(q, predicate, &MODULE_TYPE_PROFILE_VISIBILITY_COLUMNS);
            }
            push_search_ilike(
                q,
                &mut where_state,
                &["t.name", "t.description", "t.comments"],
                search,
            );
            push_uuid_in(q, &mut where_state, "t.owner_id", owner_ids);
        }

        let mut query = QueryBuilder::new(MODULE_TYPE_PROFILE_SELECT_HEAD);
        query.push(", COUNT(*) OVER() AS total_count");
        query.push(MODULE_TYPE_PROFILE_SELECT_FROM);
        filters(&mut query, visibility, search.as_deref(), owner_ids);
        push_order_by(
            &mut query,
            MODULE_TYPE_PROFILE_COLUMNS,
            sort.as_ref(),
            "name",
        );
        query.push(", t.id");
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
            .map_err(|_| AppError::Database("Failed to list module type profiles".into()))?;

        let total = match rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|_| AppError::Database("Failed to read module type profile total".into()))?
        {
            Some(total) => total,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count = QueryBuilder::new("SELECT COUNT(*) FROM dcim_moduletypeprofile t");
                filters(&mut count, visibility, search.as_deref(), owner_ids);
                count
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|_| {
                        AppError::Database("Failed to count module type profiles".into())
                    })?
            }
        };
        let items = rows
            .iter()
            .map(ModuleTypeProfile::from_row)
            .collect::<Result<Vec<ModuleTypeProfile>, sqlx::Error>>()
            .map_err(|_| AppError::Database("Failed to list module type profiles".into()))?;
        Ok((items, total))
    }
}
