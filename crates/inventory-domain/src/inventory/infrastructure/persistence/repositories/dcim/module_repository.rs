//! Module repository — typed read scope and transaction-bound writers over
//! `dcim_module`.
//!
//! `dcim.module` is a registered coarse public type: its closed projection is the
//! row identity plus the `object_type` discriminator, so no typed facet is
//! invented here. The list projection joins the bay and type rows for their
//! display names, while the single-object payload keeps the structural ids only
//! and therefore claims no referenced label projection.
//!
//! NOTE: `dcim_module` HAS the piping envelope columns (`external_id`,
//! `piping_synced_at`, `tags`), but this repository neither reads nor
//! writes them — as with the other half of the inventory repositories.
//! Nothing populates `external_id` anywhere today, so this is an
//! unfinished envelope rather than a data-loss path; wire it up here when
//! the sync engine actually starts writing it.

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
    ListColumn, SortSpec, WhereState, filter_column, push_order_by, push_search_ilike,
    push_string_in, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a module row.
pub const MODULE_CONTENT_TYPE: &str = "dcim.module";

/// The Device a module is installed on.
const MODULE_DEVICE_CONTENT_TYPE: &str = "dcim.device";

/// The module bay a module occupies.
const MODULE_BAY_CONTENT_TYPE: &str = "dcim.modulebay";

/// The module type a module instantiates.
const MODULE_TYPE_CONTENT_TYPE: &str = "dcim.moduletype";

/// The row predicate of `dcim.module`. The class is a registered coarse public
/// type with empty declared keys, so a stored constraint naming another facet is
/// unrepresentable here and compiles to "no row", never to an invented column.
const MODULE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "module_rows.id",
    object_type: "'dcim.module'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn module_policy_attributes() -> Value {
    json!({"object_type": MODULE_CONTENT_TYPE})
}

pub const MODULE_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "device_id",
        "device_id",
        "device_id",
        "device_id",
        "devices",
        "inventory.modules.columns.device",
    ),
    ListColumn::fk_filter(
        "module_bay_id",
        "module_bay_id",
        "module_bay_id",
        "module_bay_id",
        "moduleBays",
        "inventory.modules.columns.moduleBay",
    ),
    ListColumn::fk_filter(
        "module_type_id",
        "module_type_id",
        "module_type_id",
        "module_type_id",
        "moduleTypes",
        "inventory.modules.columns.moduleType",
    ),
    ListColumn::enum_filter(
        "status",
        "status",
        "status",
        "inventory.modules.columns.status",
    ),
    ListColumn::sortable("serial", "serial", "inventory.modules.columns.serial"),
    ListColumn::sortable(
        "asset_tag",
        "asset_tag",
        "inventory.modules.columns.assetTag",
    ),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.modules.columns.description",
    ),
];

/// Representation of a `dcim_module` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct ModuleRecord {
    pub id: Uuid,
    pub device_id: Uuid,
    pub module_bay_id: Uuid,
    pub module_bay_name: Option<String>,
    pub module_type_id: Uuid,
    pub module_type_name: Option<String>,
    pub status: String,
    pub serial: String,
    pub asset_tag: Option<String>,
    pub description: String,
    pub custom_fields: Option<serde_json::Value>,
    pub is_bay_compatible: bool,
}

/// Input for creating a new `dcim_module` row.
#[derive(Debug, Clone)]
pub struct NewModule {
    pub id: Uuid,
    pub device_id: Uuid,
    pub module_bay_id: Uuid,
    pub module_type_id: Uuid,
    pub status: Option<String>,
    pub serial: Option<String>,
    pub asset_tag: Option<String>,
    pub description: Option<String>,
}

/// Fields that may be updated on an existing `dcim_module` row.
#[derive(Debug, Clone)]
pub struct UpdateModule {
    pub status: Option<String>,
    pub serial: Option<String>,
    pub asset_tag: Option<Option<String>>,
    pub description: Option<String>,
}

/// Result of a bulk-create operation.
#[derive(Debug, Clone)]
pub struct BulkModuleResult {
    pub created: Vec<ModuleRecord>,
    pub errors: Vec<String>,
}

/// Module list filter. Empty vectors mean "no filter"; non-empty vectors emit
/// parameterized `IN` predicates against the repository-local `MODULE_COLUMNS`
/// metadata.
#[derive(Debug, Clone, Default)]
pub struct ModuleFilter {
    pub search: Option<String>,
    pub device_id: Vec<Uuid>,
    pub module_bay_id: Vec<Uuid>,
    pub module_type_id: Vec<Uuid>,
    pub status: Vec<String>,
    pub sort: Option<SortSpec>,
    /// The caller's typed Inventory row predicate. Applied by the page query and
    /// by the empty-page count fallback, so a total never counts a hidden row.
    pub visibility: Option<VisibilityPredicate>,
}

impl ModuleFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some()
            || self.search.is_some()
            || !self.device_id.is_empty()
            || !self.module_bay_id.is_empty()
            || !self.module_type_id.is_empty()
            || !self.status.is_empty()
    }
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ModuleRepository: Send + Sync {
    /// The one module detail read: the caller's typed Inventory row predicate
    /// decides the row.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ModuleRecord>, AppError>;
    async fn list(
        &self,
        filter: ModuleFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<ModuleRecord>, i64), AppError>;
    /// Insert one module, decided by the canonical authorizer on the candidate row
    /// and on the Device, module bay and module type it attaches.
    async fn create(
        &self,
        new_module: &NewModule,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ModuleRecord, AppError>;
    /// Apply the payload's own columns to the locked row.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateModule,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ModuleRecord>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewModule],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkModuleResult, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// The one single-object projection, shared by the detail read, the locked
/// preimage and the writer's stored echo. The bay and type display names stay
/// absent from this payload.
const MODULE_SELECT_HEAD: &str = r#"
            SELECT module_rows.id,
                   module_rows.device_id,
                   module_rows.module_bay_id,
                   NULL::text AS module_bay_name,
                   module_rows.module_type_id,
                   NULL::text AS module_type_name,
                   module_rows.status,
                   module_rows.serial,
                   module_rows.asset_tag,
                   module_rows.description,
                   module_rows.custom_field_data,
                   dcim_module_bay_compatible(module_rows.module_bay_id,module_rows.module_type_id) AS is_bay_compatible
            FROM dcim_module module_rows
            "#;

/// Authorize one persisted reference row for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator.
async fn authorize_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &'static str,
    field: &str,
    id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token(token)
        .ok_or_else(|| AppError::Internal(format!("unregistered module reference {token}")))?;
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

#[derive(Clone)]
pub struct SqlxModuleRepository {
    pool: PgPool,
}

impl SqlxModuleRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. A module stores but never writes
    /// `tags` or `custom_field_data` from the public payload, so it takes no
    /// field-catalog lock.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ModuleRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(MODULE_SELECT_HEAD);
        builder.push(" WHERE module_rows.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &MODULE_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load module: {}", e)))?;
        row.as_ref().map(Self::parse_row).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored values an omission keeps.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ModuleRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(MODULE_SELECT_HEAD);
        builder
            .push(" WHERE module_rows.id = ")
            .push_bind(id)
            .push(" FOR UPDATE OF module_rows");
        let row = builder
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock module: {}", e)))?;
        row.as_ref().map(Self::parse_row).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction. No preflight
    /// scope is restated and no row predicate is claimed — the mutation decision
    /// is the writer's authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ModuleRecord>, AppError> {
        Self::load(transaction.as_mut(), id, None).await
    }

    /// The one insert owner shared by the single and bulk writers. The graph
    /// trigger's component counters are rebuilt inside the same unit.
    async fn insert_row(
        transaction: &mut Transaction<'_, Postgres>,
        item: &NewModule,
        status: &str,
        serial: &str,
        description: &str,
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO dcim_module (
                id, custom_field_data, device_id, module_bay_id, module_type_id,
                status, serial, asset_tag, description, comments
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, $8, '')
            "#,
        )
        .bind(item.id)
        .bind(item.device_id)
        .bind(item.module_bay_id)
        .bind(item.module_type_id)
        .bind(status)
        .bind(serial)
        .bind(&item.asset_tag)
        .bind(description)
        .execute(&mut **transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        super::hardware_graph::recount_device_components(transaction, &[item.device_id]).await
    }

    /// The candidate decision of one create: the object identity and the newly
    /// attached Device, module bay and module type. The single writer and each
    /// bulk savepoint call it before the insert, and the bulk batch replays it for
    /// every inserted candidate immediately before the owning commit.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        new_module: &NewModule,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the references, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_module.id,
                module_policy_attributes(),
            )
            .await?;
        // A create has no preimage: every reference is newly attached.
        authorize_reference(
            transaction,
            authorize,
            MODULE_DEVICE_CONTENT_TYPE,
            "device_id",
            new_module.device_id,
        )
        .await?;
        authorize_reference(
            transaction,
            authorize,
            MODULE_BAY_CONTENT_TYPE,
            "module_bay_id",
            new_module.module_bay_id,
        )
        .await?;
        authorize_reference(
            transaction,
            authorize,
            MODULE_TYPE_CONTENT_TYPE,
            "module_type_id",
            new_module.module_type_id,
        )
        .await
    }

    /// One create unit: candidate decision, the insert, the recount, the replay
    /// and the stored echo. The single writer wraps it in its own transaction; the
    /// bulk writer wraps each item in a savepoint of the batch transaction.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        item: &NewModule,
        status: &str,
        serial: &str,
        description: &str,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ModuleRecord, AppError> {
        Self::authorize_create_candidate(transaction, item, authorize).await?;

        Self::insert_row(transaction, item, status, serial, description).await?;

        // The insert, the counters and their FK waits can outlive the first
        // decisions; replay the stored identity and the attached references before
        // the savepoint is released.
        Self::authorize_create_candidate(transaction, item, authorize).await?;

        Self::stored_row(transaction, item.id)
            .await?
            .ok_or_else(|| AppError::Database("Created module disappeared".into()))
    }

    fn parse_row(row: &PgRow) -> Result<ModuleRecord, AppError> {
        Ok(ModuleRecord {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read module id: {}", e)))?,
            device_id: row.try_get("device_id").map_err(|e| {
                AppError::Database(format!("Failed to read module device_id: {}", e))
            })?,
            module_bay_id: row.try_get("module_bay_id").map_err(|e| {
                AppError::Database(format!("Failed to read module module_bay_id: {}", e))
            })?,
            module_bay_name: row
                .try_get::<Option<String>, _>("module_bay_name")
                .map_err(classify_sqlx_error_owned)?,
            module_type_id: row.try_get("module_type_id").map_err(|e| {
                AppError::Database(format!("Failed to read module module_type_id: {}", e))
            })?,
            module_type_name: row
                .try_get::<Option<String>, _>("module_type_name")
                .map_err(classify_sqlx_error_owned)?,
            status: row
                .try_get("status")
                .map_err(|e| AppError::Database(format!("Failed to read module status: {}", e)))?,
            serial: row
                .try_get("serial")
                .map_err(|e| AppError::Database(format!("Failed to read module serial: {}", e)))?,
            asset_tag: row.try_get::<Option<String>, _>("asset_tag")?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!("Failed to read module description: {}", e))
            })?,
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .map_err(classify_sqlx_error_owned)?,
            is_bay_compatible: row.try_get("is_bay_compatible")?,
        })
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<sqlx::Postgres>,
        filter: &ModuleFilter,
    ) -> Result<(), AppError> {
        if !filter.has_row_filter() {
            return Ok(());
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &MODULE_VISIBILITY_COLUMNS);
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &["serial", "asset_tag", "status", "description"],
            filter.search.as_deref(),
        );

        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(MODULE_COLUMNS, "module", "device_id")?.sql,
            &filter.device_id,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(MODULE_COLUMNS, "module", "module_bay_id")?.sql,
            &filter.module_bay_id,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(MODULE_COLUMNS, "module", "module_type_id")?.sql,
            &filter.module_type_id,
        );
        push_string_in(
            builder,
            &mut where_state,
            filter_column(MODULE_COLUMNS, "module", "status")?.sql,
            &filter.status,
        );

        Ok(())
    }

    async fn count_filtered(&self, filter: &ModuleFilter) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::new("SELECT COUNT(*) FROM dcim_module module_rows");
        Self::push_list_filters(&mut builder, filter)?;
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count modules: {}", e)))
    }
}

impl ModuleRepository for SqlxModuleRepository {
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ModuleRecord>, AppError> {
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
        filter: ModuleFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<ModuleRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::new(
            "
            SELECT id, device_id, module_bay_id, module_bay_name, module_type_id,
                   module_type_name, status, serial, asset_tag, description, custom_field_data,
                   dcim_module_bay_compatible(module_bay_id,module_type_id) AS is_bay_compatible,
                   COUNT(*) OVER() AS total_count
            FROM (
                SELECT m.id, m.device_id, m.module_bay_id, mb.name AS module_bay_name,
                       m.module_type_id, mt.model AS module_type_name, m.status,
                       m.serial, m.asset_tag, m.description, m.custom_field_data
                FROM dcim_module m
                JOIN dcim_modulebay mb ON mb.id = m.module_bay_id
                JOIN dcim_moduletype mt ON mt.id = m.module_type_id
            ) module_rows
            ",
        );
        Self::push_list_filters(&mut builder, &filter)?;
        push_order_by(&mut builder, MODULE_COLUMNS, filter.sort.as_ref(), "id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list modules: {}", e)))?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read module total_count: {}", e))
            })?,
            None => self.count_filtered(&filter).await?,
        };

        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<ModuleRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_module: &NewModule,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ModuleRecord, AppError> {
        let status = new_module
            .status
            .clone()
            .unwrap_or_else(|| "active".to_string());
        let serial = new_module.serial.clone().unwrap_or_default();
        let description = new_module.description.clone().unwrap_or_default();

        let mut transaction = self.begin_mutation().await?;
        let record = Self::create_in_transaction(
            &mut transaction,
            new_module,
            &status,
            &serial,
            &description,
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
        changes: &UpdateModule,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ModuleRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The locked preimage is the only row this decision, this merge and this
        // echo read.
        let Some(_existing) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // Update needs its own action only: the payload has no authorable
        // reference, so no standalone module read is claimed.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                module_policy_attributes(),
            )
            .await?;

        sqlx::query(
            r#"
            UPDATE dcim_module
            SET status = COALESCE($2,status), serial = COALESCE($3,serial), asset_tag = CASE WHEN $4 THEN $5 ELSE asset_tag END, description = COALESCE($6,description)
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&changes.status)
        .bind(&changes.serial)
        .bind(changes.asset_tag.is_some())
        .bind(changes.asset_tag.as_ref().and_then(|v| v.as_deref()))
        .bind(&changes.description)
        .execute(&mut *transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;

        // Replay immediately before commit; the write may have waited on a row or
        // graph lock.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                module_policy_attributes(),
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
        items: &[NewModule],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkModuleResult, AppError> {
        let mut inserted = Vec::new();
        let mut errors = Vec::new();

        // One batch transaction and one graph lock, with one savepoint per item: a
        // refused or failed item rolls back alone while the others still commit.
        let mut transaction = self.begin_mutation().await?;
        super::super::bulk_insert::prepare(&mut transaction).await?;

        for item in items {
            let status = item.status.clone().unwrap_or_else(|| "active".to_string());
            let serial = item.serial.clone().unwrap_or_default();
            let description = item.description.clone().unwrap_or_default();

            let mut savepoint = transaction.begin().await.map_err(|error| {
                AppError::Database(format!("Failed to open savepoint: {error}"))
            })?;
            match Self::create_in_transaction(
                &mut savepoint,
                item,
                &status,
                &serial,
                &description,
                authorize,
            )
            .await
            {
                Ok(record) => {
                    savepoint.commit().await.map_err(|error| {
                        AppError::Database(format!("Failed to release savepoint: {error}"))
                    })?;
                    // The echo is rebuilt after the final replay below, so no value
                    // rendered before a later wait is returned as current.
                    inserted.push(record.id);
                }
                Err(error) => {
                    savepoint.rollback().await.map_err(|rollback_error| {
                        AppError::Database(format!(
                            "Failed to roll back savepoint: {rollback_error}"
                        ))
                    })?;
                    errors.push(match error {
                        AppError::Validation(message) | AppError::Conflict(message) => message,
                        _ => "Module could not be created".into(),
                    });
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's reference lock, so the current authority of the
        // whole batch must be re-decided after that wait.
        let persisted: Vec<&NewModule> = items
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
                    .ok_or_else(|| AppError::Database("Bulk-created module disappeared".into()))?,
            );
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk module insert: {}", e))
        })?;

        Ok(BulkModuleResult { created, errors })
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
                module_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove; a missing row keeps
        // the established idempotent 204 contract.
        if Self::lock_preimage(&mut transaction, id).await?.is_some() {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                "dcim_module",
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
                module_policy_attributes(),
            )
            .await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(())
    }
}
