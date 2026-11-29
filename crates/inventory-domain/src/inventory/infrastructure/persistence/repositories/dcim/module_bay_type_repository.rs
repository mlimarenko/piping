use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::{
    Acquire, PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction, postgres::PgRow,
};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::closed_reference_projection;
use crate::inventory::domain::content_type;
use crate::inventory::domain::dcim::module_bay_type::ModuleBayType;
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a module bay type row.
pub const MODULE_BAY_TYPE_CONTENT_TYPE: &str = "dcim.modulebaytype";

/// The optional Manufacturer a module bay type is attributed to: a coarse
/// public Inventory class.
const MODULE_BAY_TYPE_MANUFACTURER_CONTENT_TYPE: &str = "dcim.manufacturer";

/// The optional owner label. `users.owner` is an admin-owned label model, so its
/// closed projection carries the discriminator only and the existing coarse
/// Inventory `Read` decision on the owner id is preserved.
const MODULE_BAY_TYPE_OWNER_CONTENT_TYPE: &str = "users.owner";

/// The row predicate of `dcim.modulebaytype`. The class is a registered coarse
/// public type with empty declared keys, so a stored constraint naming another
/// facet is unrepresentable here and compiles to "no row", never to an invented
/// column.
const MODULE_BAY_TYPE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'dcim.modulebaytype'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn module_bay_type_policy_attributes() -> Value {
    json!({ "object_type": MODULE_BAY_TYPE_CONTENT_TYPE })
}

pub const MODULE_BAY_TYPE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "name", "inventory.resources.fields.name"),
    ListColumn::sortable("slug", "slug", "inventory.resources.fields.slug"),
    ListColumn::sortable("color", "color", "inventory.resources.fields.color"),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.resources.fields.description",
    ),
    ListColumn::fk_filter(
        "manufacturer_id",
        "manufacturer_id",
        "manufacturer_id",
        "manufacturer_id",
        "manufacturers",
        "inventory.resources.fields.manufacturer",
    ),
];

/// The one row projection shared by the list candidate set, the detail read and
/// the writer's stored echo.
const MODULE_BAY_TYPE_SELECT_HEAD: &str = r#"
            SELECT t.id,
                   t.name,
                   t.slug,
                   t.manufacturer_id,
                   t.color,
                   t.description,
                   t.comments,
                   t.owner_id,
                   t.tags,
                   t.custom_field_data,
                   t.created,
                   t.last_updated,
                   t.external_id,
                   t.piping_synced_at
            "#;

const MODULE_BAY_TYPE_SELECT_FROM: &str = r#"
            FROM dcim_modulebaytype t
            "#;

#[derive(Debug, Clone)]
pub struct NewModuleBayType {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub manufacturer_id: Option<Uuid>,
    pub color: String,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
    pub custom_fields: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateModuleBayType {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub manufacturer_id: Option<Option<Uuid>>,
    pub color: Option<String>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub owner_id: Option<Option<Uuid>>,
    pub tags: Option<Vec<String>>,
    pub custom_fields: Option<serde_json::Value>,
}

#[derive(Clone)]
pub struct SqlxModuleBayTypeRepository {
    pool: PgPool,
    secret_intents: Arc<SecretFieldIntentService<SqlxSecretRepository>>,
}

impl SqlxModuleBayTypeRepository {
    pub fn new(pool: PgPool) -> Self {
        let secret_intents = Arc::new(SecretFieldIntentService::new(Arc::new(
            SqlxSecretRepository::new(pool.clone()),
        )));
        Self {
            pool,
            secret_intents,
        }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, the hardware graph and the custom-field catalog. A module
    /// bay type writes `tags` and `custom_field_data` from the public payload, so
    /// it takes the field-catalog lock.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    fn parse(row: &PgRow) -> Result<ModuleBayType, AppError> {
        Ok(ModuleBayType {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            slug: row.try_get("slug")?,
            manufacturer_id: row.try_get("manufacturer_id")?,
            color: row.try_get("color")?,
            description: row.try_get("description")?,
            comments: row.try_get("comments")?,
            owner_id: row.try_get("owner_id")?,
            tags: row.try_get("tags")?,
            custom_fields: row.try_get("custom_field_data")?,
            created: row.try_get("created")?,
            last_updated: row.try_get("last_updated")?,
            external_id: row.try_get("external_id")?,
            piping_synced_at: row.try_get("piping_synced_at")?,
        })
    }

    fn push_projection(builder: &mut QueryBuilder<Postgres>, with_total: bool) {
        builder.push(MODULE_BAY_TYPE_SELECT_HEAD);
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count\n            ");
        }
        builder.push(MODULE_BAY_TYPE_SELECT_FROM);
    }

    /// One row under the caller's typed Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ModuleBayType>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE t.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &MODULE_BAY_TYPE_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load module bay type: {}", e)))?;
        row.map(|row| Self::parse(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored values an omission keeps.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ModuleBayType>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder
            .push(" WHERE t.id = ")
            .push_bind(id)
            .push(" FOR UPDATE OF t");
        let row = builder
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock module bay type: {}", e)))?;
        row.map(|row| Self::parse(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction. No preflight
    /// scope is restated and no row predicate is claimed — the mutation decision
    /// is the writer's authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ModuleBayType>, AppError> {
        Self::load(transaction.as_mut(), id, None).await
    }

    /// Read-authorize one supplied reference row on its own persisted identity,
    /// locked `FOR SHARE` first so authority is decided on the row that will
    /// actually be referenced. Only the registry's closed projection reaches the
    /// evaluator.
    async fn authorize_reference(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &'static str,
        field: &str,
        id: Uuid,
    ) -> Result<(), AppError> {
        let definition = content_type::by_token(token).ok_or_else(|| {
            AppError::Internal(format!("unregistered module bay type reference {token}"))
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
                closed_reference_projection(token, &row)?,
            )
            .await
    }

    /// The candidate decision of one create: the object identity and the newly
    /// attached Manufacturer and owner. The single writer and each bulk savepoint
    /// call it before the insert, and the bulk batch replays it for every
    /// inserted candidate immediately before the owning commit.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        item: &NewModuleBayType,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the references, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                module_bay_type_policy_attributes(),
            )
            .await?;
        // A create has no preimage: every supplied reference is newly attached.
        if let Some(manufacturer_id) = item.manufacturer_id {
            Self::authorize_reference(
                transaction,
                authorize,
                MODULE_BAY_TYPE_MANUFACTURER_CONTENT_TYPE,
                "manufacturer_id",
                manufacturer_id,
            )
            .await?;
        }
        if let Some(owner_id) = item.owner_id {
            Self::authorize_reference(
                transaction,
                authorize,
                MODULE_BAY_TYPE_OWNER_CONTENT_TYPE,
                "owner_id",
                owner_id,
            )
            .await?;
        }
        Ok(())
    }

    /// Authorize only the references the payload actually changes, compared with
    /// the locked preimage. An unchanged reference is never re-read.
    async fn authorize_changed_references(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        previous: &ModuleBayType,
        changes: &UpdateModuleBayType,
    ) -> Result<(), AppError> {
        if let Some(manufacturer_id) = changes.manufacturer_id.flatten()
            && previous.manufacturer_id != Some(manufacturer_id)
        {
            Self::authorize_reference(
                transaction,
                authorize,
                MODULE_BAY_TYPE_MANUFACTURER_CONTENT_TYPE,
                "manufacturer_id",
                manufacturer_id,
            )
            .await?;
        }
        if let Some(owner_id) = changes.owner_id.flatten()
            && previous.owner_id != Some(owner_id)
        {
            Self::authorize_reference(
                transaction,
                authorize,
                MODULE_BAY_TYPE_OWNER_CONTENT_TYPE,
                "owner_id",
                owner_id,
            )
            .await?;
        }
        Ok(())
    }

    /// One create unit: candidate decision, the insert with its secret intents,
    /// the replay and the stored echo. The single writer wraps it in its own
    /// transaction; the bulk writer wraps each item in a savepoint of the batch
    /// transaction.
    async fn create_in_transaction(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        item: &NewModuleBayType,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ModuleBayType, AppError> {
        validate(
            Some(&item.name),
            Some(&item.slug),
            Some(&item.color),
            item.description.as_deref(),
            item.custom_fields.as_ref(),
        )?;
        lock_field_intent_batch(transaction, &inputs).await?;
        Self::authorize_create_candidate(transaction, item, authorize).await?;

        self.insert(transaction, item, inputs).await?;

        // The insert and its FK waits can outlive the first decisions; replay the
        // stored identity and the attached references before the savepoint is
        // released.
        Self::authorize_create_candidate(transaction, item, authorize).await?;
        Self::stored_row(transaction, item.id)
            .await?
            .ok_or_else(|| AppError::Database("Created module bay type disappeared".to_string()))
    }

    /// Load one module bay type under the caller's row predicate.
    pub async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ModuleBayType>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(
            &mut connection,
            id,
            (!visibility.is_always()).then_some(visibility),
        )
        .await
    }

    /// One page of module bay types, scoped by the caller's typed Inventory row
    /// predicate in the same `WHERE` as search, filter, ordering, the count and
    /// the empty-page fallback.
    pub async fn list(
        &self,
        manufacturers: &[Uuid],
        search: Option<String>,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
        visibility: &VisibilityPredicate,
    ) -> Result<(Vec<ModuleBayType>, i64), AppError> {
        let visibility = (!visibility.is_always()).then_some(visibility);

        fn filters(
            q: &mut QueryBuilder<Postgres>,
            manufacturers: &[Uuid],
            search: Option<&str>,
            visibility: Option<&VisibilityPredicate>,
        ) {
            let mut state = WhereState::new();
            if let Some(predicate) = visibility {
                state.and(q);
                push_visibility_expr(q, predicate, &MODULE_BAY_TYPE_VISIBILITY_COLUMNS);
            }
            push_uuid_in(q, &mut state, "t.manufacturer_id", manufacturers);
            push_search_ilike(
                q,
                &mut state,
                &["t.name", "t.slug", "t.description", "t.comments"],
                search,
            );
        }

        let mut query = QueryBuilder::new("");
        Self::push_projection(&mut query, true);
        filters(&mut query, manufacturers, search.as_deref(), visibility);
        push_order_by(&mut query, MODULE_BAY_TYPE_COLUMNS, sort.as_ref(), "name");
        query.push(", t.id");
        query
            .push(" LIMIT ")
            .push_bind(i64::from(clamp_limit(limit)))
            .push(" OFFSET ")
            .push_bind(i64::from(clamp_offset(offset)));
        let rows =
            query.build().fetch_all(&self.pool).await.map_err(|e| {
                AppError::Database(format!("Failed to list module bay types: {}", e))
            })?;

        let total = match rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| {
                AppError::Database(format!("Failed to read module bay type total_count: {}", e))
            })? {
            Some(total) => total,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count = QueryBuilder::new("SELECT COUNT(*) FROM dcim_modulebaytype t");
                filters(&mut count, manufacturers, search.as_deref(), visibility);
                count
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|e| {
                        AppError::Database(format!("Failed to count module bay types: {}", e))
                    })?
            }
        };

        let items = rows
            .iter()
            .map(Self::parse)
            .collect::<Result<Vec<ModuleBayType>, AppError>>()?;
        Ok((items, total))
    }

    pub async fn create(
        &self,
        item: &NewModuleBayType,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ModuleBayType, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record = self
            .create_in_transaction(&mut transaction, item, inputs, authorize)
            .await?;
        transaction.commit().await?;
        Ok(record)
    }

    pub async fn bulk_create(
        &self,
        items: Vec<(NewModuleBayType, Vec<ApplySecretFieldIntentInput>)>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Vec<Result<ModuleBayType, AppError>>, AppError> {
        let mut results = Vec::with_capacity(items.len());
        let mut persisted = Vec::new();

        // One batch transaction and one graph lock, with one savepoint per item: a
        // refused or failed item rolls back alone while the others still commit.
        let mut transaction = self.begin_mutation().await?;
        super::super::bulk_insert::prepare(&mut transaction).await?;

        for (item, inputs) in items {
            let mut savepoint = transaction.begin().await.map_err(|error| {
                AppError::Database(format!("Failed to open savepoint: {error}"))
            })?;
            match self
                .create_in_transaction(&mut savepoint, &item, inputs, authorize)
                .await
            {
                Ok(record) => {
                    savepoint.commit().await.map_err(|error| {
                        AppError::Database(format!("Failed to release savepoint: {error}"))
                    })?;
                    // The echo is rebuilt after the final replay below, so no value
                    // rendered before a later wait is returned as current.
                    results.push(Ok(record));
                    persisted.push(item);
                }
                Err(error) => {
                    savepoint.rollback().await.map_err(|rollback_error| {
                        AppError::Database(format!(
                            "Failed to roll back savepoint: {rollback_error}"
                        ))
                    })?;
                    results.push(Err(error));
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's reference lock, so the current authority of the
        // whole batch must be re-decided after that wait. A failure here rolls back
        // the owning transaction instead of persisting a stale decision.
        for item in &persisted {
            Self::authorize_create_candidate(&mut transaction, item, authorize).await?;
        }
        for result in &mut results {
            if let Ok(record) = result {
                *record = Self::stored_row(&mut transaction, record.id)
                    .await?
                    .ok_or_else(|| {
                        AppError::Database("Bulk-created module bay type disappeared".to_string())
                    })?;
            }
        }

        transaction.commit().await?;
        Ok(results)
    }

    pub async fn update(
        &self,
        id: Uuid,
        item: &UpdateModuleBayType,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ModuleBayType>, AppError> {
        validate(
            item.name.as_deref(),
            item.slug.as_deref(),
            item.color.as_deref(),
            item.description.as_deref(),
            item.custom_fields.as_ref(),
        )?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        let Some(previous) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // Update needs its own action only: the payload has no authorable
        // reference that is not compared with the locked preimage below.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                module_bay_type_policy_attributes(),
            )
            .await?;
        Self::authorize_changed_references(&mut transaction, authorize, &previous, item).await?;
        let row = sqlx::query("UPDATE dcim_modulebaytype SET name=COALESCE($2,name),slug=COALESCE($3,slug),manufacturer_id=CASE WHEN $4 THEN $5 ELSE manufacturer_id END,color=COALESCE($6,color),description=COALESCE($7,description),comments=COALESCE($8,comments),owner_id=CASE WHEN $9 THEN $10 ELSE owner_id END,tags=COALESCE($11,tags),custom_field_data=custom_field_data || COALESCE($12,'{}'::jsonb),last_updated=NOW() WHERE id=$1 RETURNING id")
            .bind(id).bind(&item.name).bind(&item.slug).bind(item.manufacturer_id.is_some()).bind(item.manufacturer_id.flatten())
            .bind(&item.color).bind(&item.description).bind(&item.comments).bind(item.owner_id.is_some()).bind(item.owner_id.flatten())
            .bind(&item.tags).bind(&item.custom_fields).fetch_optional(&mut *transaction).await.map_err(classify_sqlx_error_owned)?;
        let Some(_) = row else {
            return Ok(None);
        };
        self.secret_intents
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        // Replay immediately before commit; the write may have waited on a row
        // lock.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                module_bay_type_policy_attributes(),
            )
            .await?;
        let stored = Self::stored_row(&mut transaction, id).await?;
        transaction.commit().await?;
        Ok(stored)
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
                module_bay_type_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove.
        if Self::lock_preimage(&mut transaction, id).await?.is_none() {
            return Err(AppError::NotFound("Module bay type not found".into()));
        }
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_modulebaytype",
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
                module_bay_type_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn insert(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        item: &NewModuleBayType,
        inputs: Vec<ApplySecretFieldIntentInput>,
    ) -> Result<(), AppError> {
        sqlx::query("INSERT INTO dcim_modulebaytype (id,name,slug,manufacturer_id,color,description,comments,owner_id,tags,custom_field_data,created,last_updated) VALUES ($1,$2,$3,$4,$5,COALESCE($6,''),COALESCE($7,''),$8,$9,COALESCE($10,'{}'::jsonb),NOW(),NOW())")
            .bind(item.id).bind(&item.name).bind(&item.slug).bind(item.manufacturer_id).bind(&item.color)
            .bind(&item.description).bind(&item.comments).bind(item.owner_id).bind(&item.tags).bind(&item.custom_fields)
            .execute(&mut **tx).await.map_err(classify_sqlx_error_owned)?;
        self.secret_intents
            .apply_intents_in_transaction(tx, inputs)
            .await?;
        Ok(())
    }
}

pub fn validate(
    name: Option<&str>,
    slug: Option<&str>,
    color: Option<&str>,
    description: Option<&str>,
    custom_fields: Option<&serde_json::Value>,
) -> Result<(), AppError> {
    for (field, value) in [("name", name), ("slug", slug)] {
        if value.is_some_and(|v| v.trim().is_empty() || v.chars().count() > 100) {
            return Err(AppError::Validation(format!(
                "{field} must contain 1 to 100 characters"
            )));
        }
    }
    if slug.is_some_and(|v| {
        !v.bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    }) {
        return Err(AppError::Validation(
            "slug must contain only ASCII letters, digits, hyphens or underscores".into(),
        ));
    }
    if color.is_some_and(|v| {
        !v.is_empty() && (v.len() != 6 || !v.bytes().all(|c| c.is_ascii_hexdigit()))
    }) {
        return Err(AppError::Validation(
            "color must be blank or six hexadecimal digits".into(),
        ));
    }
    if description.is_some_and(|v| v.chars().count() > 200) {
        return Err(AppError::Validation(
            "description must be at most 200 characters".into(),
        ));
    }
    if custom_fields.is_some_and(|v| !v.is_object()) {
        return Err(AppError::Validation(
            "custom_fields must be an object".into(),
        ));
    }
    Ok(())
}
