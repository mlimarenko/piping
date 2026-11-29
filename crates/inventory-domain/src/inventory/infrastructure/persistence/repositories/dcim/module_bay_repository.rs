//! Module bay repository — typed read scope and transaction-bound writers over
//! `dcim_modulebay`.
//!
//! `dcim.modulebay` is a registered coarse public type: its closed projection is
//! the row identity plus the `object_type` discriminator, so no typed facet is
//! invented here. The response exposes structural ids only (Device, Module,
//! parent bay, bay types, the occupying Module), so this repository adds no
//! referenced label projection.
//!
//! Occupancy, compatibility and the nested-set projections remain owned by the
//! `dcim_module_graph_after_write` trigger, reached through the same hardware
//! graph lock every writer takes first.
//!
//! NOTE: `dcim_modulebay` HAS the piping envelope columns (`external_id`,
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
    ListColumn, SortSpec, WhereState, filter_column, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a module-bay row.
pub const MODULE_BAY_CONTENT_TYPE: &str = "dcim.modulebay";

/// The Device a module bay belongs to.
const MODULE_BAY_DEVICE_CONTENT_TYPE: &str = "dcim.device";

/// The optional Module that contains a module bay.
const MODULE_BAY_MODULE_CONTENT_TYPE: &str = "dcim.module";

/// The compatibility categories a module bay attaches.
const MODULE_BAY_TYPE_CONTENT_TYPE: &str = "dcim.modulebaytype";

/// The row predicate of `dcim.modulebay`. The class is a registered coarse
/// public type with empty declared keys, so a stored constraint naming another
/// facet is unrepresentable here and compiles to "no row", never to an invented
/// column.
const MODULE_BAY_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "dcim_modulebay.id",
    object_type: "'dcim.modulebay'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn module_bay_policy_attributes() -> Value {
    json!({"object_type": MODULE_BAY_CONTENT_TYPE})
}

pub const MODULE_BAY_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "device_id",
        "device_id",
        "device_id",
        "device_id",
        "devices",
        "inventory.moduleBays.columns.device",
    ),
    ListColumn::fk_filter(
        "module_id",
        "module_id",
        "module_id",
        "module_id",
        "modules",
        "inventory.moduleBays.columns.module",
    ),
    ListColumn::sortable("name", "name", "inventory.moduleBays.columns.name"),
    ListColumn::sortable("label", "label", "inventory.moduleBays.columns.label"),
    ListColumn::sortable(
        "position",
        "position",
        "inventory.moduleBays.columns.position",
    ),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.moduleBays.columns.description",
    ),
];

/// Representation of a `dcim_modulebay` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct ModuleBayRecord {
    pub id: Uuid,
    pub device_id: Uuid,
    /// The containing module, not the module occupying the bay.
    pub module_id: Option<Uuid>,
    pub parent_id: Option<Uuid>,
    pub enabled: bool,
    pub module_bay_types: Vec<Uuid>,
    pub occupied: bool,
    pub installed_module: Option<InstalledModule>,
    pub is_module_compatible: bool,
    pub name: String,
    pub label: String,
    /// Physical position identifier within the device (e.g. `"1"`, `"A"`).
    pub position: String,
    pub description: String,
    pub custom_fields: Option<serde_json::Value>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct InstalledModule {
    pub id: Uuid,
    pub module_type_id: Uuid,
    pub status: String,
    pub serial: String,
}

macro_rules! module_bay_projection { () => { "dcim_modulebay.*, ARRAY(SELECT modulebaytype_id FROM dcim_modulebay_module_bay_types WHERE modulebay_id=dcim_modulebay.id ORDER BY modulebaytype_id) AS module_bay_types, (SELECT jsonb_build_object('id',m.id,'module_type_id',m.module_type_id,'status',m.status,'serial',m.serial) FROM dcim_module m WHERE m.module_bay_id=dcim_modulebay.id) AS installed_module, COALESCE((SELECT dcim_module_bay_compatible(dcim_modulebay.id,m.module_type_id) FROM dcim_module m WHERE m.module_bay_id=dcim_modulebay.id),true) AS is_module_compatible" }; }

/// Input for creating a new `dcim_modulebay` row.
#[derive(Debug, Clone)]
pub struct NewModuleBay {
    pub id: Uuid,
    pub device_id: Uuid,
    pub module_id: Option<Uuid>,
    pub name: String,
    pub label: Option<String>,
    pub position: Option<String>,
    pub description: Option<String>,
    pub enabled: bool,
    pub module_bay_types: Option<Option<Vec<Uuid>>>,
}

/// Fields that may be updated on an existing `dcim_modulebay` row.
#[derive(Debug, Clone)]
pub struct UpdateModuleBay {
    pub name: Option<String>,
    pub label: Option<String>,
    pub position: Option<String>,
    pub description: Option<String>,
    pub enabled: Option<bool>,
    pub module_bay_types: Option<Option<Vec<Uuid>>>,
}

/// Result of a bulk-create operation.
#[derive(Debug, Clone)]
pub struct BulkModuleBayResult {
    pub created: Vec<ModuleBayRecord>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ModuleBayFilter {
    pub device_id: Vec<Uuid>,
    pub module_id: Vec<Uuid>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    /// The caller's typed Inventory row predicate. Applied by the page query and
    /// by the empty-page count fallback, so a total never counts a hidden row.
    pub visibility: Option<VisibilityPredicate>,
}

impl ModuleBayFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some()
            || self.search.is_some()
            || !self.device_id.is_empty()
            || !self.module_id.is_empty()
    }
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ModuleBayRepository: Send + Sync {
    /// The one module-bay detail read: the caller's typed Inventory row predicate
    /// decides the row.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ModuleBayRecord>, AppError>;
    async fn list(
        &self,
        filter: ModuleBayFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<ModuleBayRecord>, i64), AppError>;
    /// Insert one bay, decided by the canonical authorizer on the candidate row,
    /// its Device and Module, and the bay types it attaches.
    async fn create(
        &self,
        new_bay: &NewModuleBay,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ModuleBayRecord, AppError>;
    /// Apply the payload's own columns to the locked row.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateModuleBay,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ModuleBayRecord>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewModuleBay],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkModuleBayResult, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxModuleBayRepository {
    pool: PgPool,
}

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
        .ok_or_else(|| AppError::Internal(format!("unregistered module-bay reference {token}")))?;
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

/// A supplied `module_bay_types` set replaces the owner's edges; an array equal
/// to the locked preimage is not a change and must not re-read its members.
fn module_bay_types_patch(
    patch: &Option<Option<Vec<Uuid>>>,
    preimage: &[Uuid],
) -> Option<Option<Vec<Uuid>>> {
    match patch {
        Some(Some(ids)) => {
            let mut sorted = ids.clone();
            sorted.sort_unstable();
            if sorted == preimage {
                None
            } else {
                patch.clone()
            }
        }
        other => other.clone(),
    }
}

impl SqlxModuleBayRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph a module bay's trigger writes
    /// through. The public payload carries no tags and no custom fields, so this
    /// repository takes no field-catalog lock.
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
    ) -> Result<Option<ModuleBayRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(concat!(
            "SELECT ",
            module_bay_projection!(),
            " FROM dcim_modulebay"
        ));
        builder.push(" WHERE dcim_modulebay.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &MODULE_BAY_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load module_bay: {}", e)))?;
        row.as_ref().map(Self::parse_row).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored values an omission keeps and for deciding
    /// whether a supplied `module_bay_types` array is a change.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ModuleBayRecord>, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            module_bay_projection!(),
            " FROM dcim_modulebay WHERE dcim_modulebay.id=$1 FOR UPDATE OF dcim_modulebay"
        ))
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock module_bay: {}", e)))?;
        row.as_ref().map(Self::parse_row).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction. No preflight
    /// scope is restated and no row predicate is claimed — the mutation decision
    /// is the writer's authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ModuleBayRecord>, AppError> {
        Self::load(transaction.as_mut(), id, None).await
    }

    /// The one insert owner shared by the single and bulk writers. It writes the
    /// bay columns and then the compatibility-category edges through the shared
    /// membership owner, which read-authorizes only the newly attached categories
    /// first; the create replay decides the same set after the insert waits.
    async fn insert_row(
        transaction: &mut Transaction<'_, Postgres>,
        item: &NewModuleBay,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        sqlx::query("INSERT INTO dcim_modulebay (id,custom_field_data,device_id,module_id,name,label,position,description,level,lft,rght,tree_id,enabled) VALUES ($1,'{}',$2,$3,$4,$5,$6,$7,0,0,0,0,$8)")
            .bind(item.id).bind(item.device_id).bind(item.module_id).bind(&item.name)
            .bind(item.label.as_deref().unwrap_or("")).bind(item.position.as_deref().unwrap_or(""))
            .bind(item.description.as_deref().unwrap_or("")).bind(item.enabled)
            .execute(&mut **transaction).await.map_err(classify_sqlx_error_owned)?;
        super::module_bay_membership::replace(
            transaction,
            super::module_bay_membership::ModuleBayCategoryOwner::Bay,
            item.id,
            &[],
            item.module_bay_types.as_ref(),
            authorize,
        )
        .await?;
        Ok(())
    }

    /// The candidate decision of one create: the object identity, the Device and
    /// Module it attaches, and every compatibility category it gains. The single
    /// writer and each bulk savepoint call it before the insert, and the bulk
    /// batch replays it for every inserted candidate immediately before the owning
    /// commit.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        new_bay: &NewModuleBay,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the references, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_bay.id,
                module_bay_policy_attributes(),
            )
            .await?;
        // A create has no preimage: every reference is newly attached.
        authorize_reference(
            transaction,
            authorize,
            MODULE_BAY_DEVICE_CONTENT_TYPE,
            "device_id",
            new_bay.device_id,
        )
        .await?;
        if let Some(module_id) = new_bay.module_id {
            authorize_reference(
                transaction,
                authorize,
                MODULE_BAY_MODULE_CONTENT_TYPE,
                "module_id",
                module_id,
            )
            .await?;
        }
        if let Some(Some(ids)) = new_bay.module_bay_types.as_ref() {
            let unique: std::collections::BTreeSet<Uuid> = ids.iter().copied().collect();
            for bay_type_id in unique {
                authorize_reference(
                    transaction,
                    authorize,
                    MODULE_BAY_TYPE_CONTENT_TYPE,
                    "module_bay_types",
                    bay_type_id,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// One create unit: candidate decision, the insert, the replay and the stored
    /// echo. The single writer wraps it in its own transaction; the bulk writer
    /// wraps each item in a savepoint of the batch transaction.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        item: &NewModuleBay,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ModuleBayRecord, AppError> {
        Self::authorize_create_candidate(transaction, item, authorize).await?;

        Self::insert_row(transaction, item, authorize).await?;

        // The insert and the graph trigger's waits can outlive the first
        // decisions; replay the stored identity and the attached references
        // before the savepoint is released.
        Self::authorize_create_candidate(transaction, item, authorize).await?;

        Self::stored_row(transaction, item.id)
            .await?
            .ok_or_else(|| AppError::Database("Created module bay disappeared".into()))
    }

    fn parse_row(row: &PgRow) -> Result<ModuleBayRecord, AppError> {
        Ok(ModuleBayRecord {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read module_bay id: {}", e)))?,
            device_id: row.try_get("device_id").map_err(|e| {
                AppError::Database(format!("Failed to read module_bay device_id: {}", e))
            })?,
            module_id: row.try_get::<Option<Uuid>, _>("module_id").map_err(|e| {
                AppError::Database(format!("Failed to read module_bay module_id: {}", e))
            })?,
            parent_id: row.try_get("parent_id")?,
            enabled: row.try_get("enabled")?,
            module_bay_types: row.try_get("module_bay_types")?,
            occupied: row
                .try_get::<Option<serde_json::Value>, _>("installed_module")?
                .is_some(),
            installed_module: row
                .try_get::<Option<serde_json::Value>, _>("installed_module")?
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| {
                    AppError::Internal(format!("Invalid installed module projection: {e}"))
                })?,
            is_module_compatible: row.try_get("is_module_compatible")?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read module_bay name: {}", e))
            })?,
            label: row.try_get("label").map_err(|e| {
                AppError::Database(format!("Failed to read module_bay label: {}", e))
            })?,
            position: row.try_get("position").map_err(|e| {
                AppError::Database(format!("Failed to read module_bay position: {}", e))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!("Failed to read module_bay description: {}", e))
            })?,
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .map_err(classify_sqlx_error_owned)?,
        })
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        filter: &ModuleBayFilter,
    ) -> Result<(), AppError> {
        if !filter.has_row_filter() {
            return Ok(());
        }
        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &MODULE_BAY_VISIBILITY_COLUMNS);
        }
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(MODULE_BAY_COLUMNS, "module bay", "device_id")?.sql,
            &filter.device_id,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(MODULE_BAY_COLUMNS, "module bay", "module_id")?.sql,
            &filter.module_id,
        );
        push_search_ilike(
            builder,
            &mut where_state,
            &["name", "label", "position", "description"],
            filter.search.as_deref(),
        );
        Ok(())
    }

    async fn count_filtered(&self, filter: &ModuleBayFilter) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::new("SELECT COUNT(*) FROM dcim_modulebay");
        Self::push_list_filters(&mut builder, filter)?;
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count module_bays: {}", e)))
    }
}

impl ModuleBayRepository for SqlxModuleBayRepository {
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ModuleBayRecord>, AppError> {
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
        filter: ModuleBayFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<ModuleBayRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::new(concat!(
            "SELECT ",
            module_bay_projection!(),
            ", COUNT(*) OVER() AS total_count FROM dcim_modulebay"
        ));
        Self::push_list_filters(&mut builder, &filter)?;
        push_order_by(
            &mut builder,
            MODULE_BAY_COLUMNS,
            filter.sort.as_ref(),
            "name",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list module_bays: {}", e)))?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read module_bay total_count: {}", e))
            })?,
            None => self.count_filtered(&filter).await?,
        };

        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<ModuleBayRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_bay: &NewModuleBay,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ModuleBayRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record = Self::create_in_transaction(&mut transaction, new_bay, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateModuleBay,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ModuleBayRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The device graph lock precedes owner reads; a metadata patch never reads
        // a stale row and overwrites an intervening update.
        let Some(existing) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row, never on a standalone
        // read of it.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                module_bay_policy_attributes(),
            )
            .await?;

        sqlx::query(
            r#"
            UPDATE dcim_modulebay
            SET name = COALESCE($2,name), label = COALESCE($3,label), position = COALESCE($4,position), description = COALESCE($5,description), enabled=COALESCE($6,enabled)
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&changes.name)
        .bind(&changes.label)
        .bind(&changes.position)
        .bind(&changes.description)
        .bind(changes.enabled)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update module_bay: {}", e)))?;

        // Only a supplied array that differs from the locked preimage attaches new
        // categories; an unchanged relation is not re-read.
        let patch = module_bay_types_patch(&changes.module_bay_types, &existing.module_bay_types);
        let new_bay_types = super::module_bay_membership::replace(
            &mut transaction,
            super::module_bay_membership::ModuleBayCategoryOwner::Bay,
            id,
            &existing.module_bay_types,
            patch.as_ref(),
            authorize,
        )
        .await?;

        // Replay the exact newly attached categories, then the object decision,
        // immediately before commit; the write may have waited on a row or graph
        // lock.
        if let Some(new_bay_types) = &new_bay_types {
            new_bay_types.replay(&mut transaction, authorize).await?;
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                module_bay_policy_attributes(),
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
        items: &[NewModuleBay],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkModuleBayResult, AppError> {
        let mut inserted = Vec::new();
        let mut errors = Vec::new();

        // One batch transaction and one graph lock, with one savepoint per item: a
        // refused or failed item rolls back alone while the others still commit.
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
                    // rendered before a later wait is returned as current.
                    inserted.push(record.id);
                }
                Err(error) => {
                    savepoint.rollback().await.map_err(|rollback_error| {
                        AppError::Database(format!(
                            "Failed to roll back savepoint: {rollback_error}"
                        ))
                    })?;
                    let message = match error {
                        AppError::Validation(message) | AppError::Conflict(message) => message,
                        _ => "Module bay could not be created".into(),
                    };
                    errors.push(format!(
                        "Failed to insert module_bay '{}': {}",
                        item.name, message
                    ));
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's reference lock, so the current authority of the
        // whole batch must be re-decided after that wait.
        let persisted: Vec<&NewModuleBay> = items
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
                        AppError::Database("Bulk-created module bay disappeared".into())
                    })?,
            );
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk module_bay insert: {}", e))
        })?;

        Ok(BulkModuleBayResult { created, errors })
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
                module_bay_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove; a missing row keeps
        // the established idempotent 204 contract.
        if Self::lock_preimage(&mut transaction, id).await?.is_some() {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                "dcim_modulebay",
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
                module_bay_policy_attributes(),
            )
            .await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(())
    }
}
