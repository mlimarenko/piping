//! Device bay repository — typed read scope and transaction-bound writers over
//! `dcim_devicebay`.
//!
//! `dcim.devicebay` is a registered coarse public type: its closed projection is
//! the row identity plus the `object_type` discriminator, so no typed facet is
//! invented here. The response exposes no Device name, so this repository
//! resolves no label and claims no connection-target ceiling for the host or the
//! installed device.
//!
//! NOTE: `dcim_devicebay` HAS the piping envelope columns (`external_id`,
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
    FilterKind, ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a device-bay row.
pub const DEVICE_BAY_CONTENT_TYPE: &str = "dcim.devicebay";

/// The Device that owns the bay and the Device it may have installed. Neither is
/// a connection-target host of the response (the payload exposes ids only).
const DEVICE_BAY_DEVICE_CONTENT_TYPE: &str = "dcim.device";

/// The row predicate of `dcim.devicebay`. The class is a registered coarse
/// public type with empty declared keys, so a stored constraint naming another
/// facet is unrepresentable here and compiles to "no row", never to an invented
/// column.
const DEVICE_BAY_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "db.id",
    object_type: "'dcim.devicebay'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn device_bay_policy_attributes() -> Value {
    json!({"object_type": DEVICE_BAY_CONTENT_TYPE})
}

pub const DEVICE_BAY_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "device_id",
        "db.device_id",
        "device_id",
        "db.device_id",
        "devices",
        "inventory.deviceBays.columns.device",
    ),
    ListColumn::sortable("name", "db.name", "inventory.deviceBays.columns.name"),
    ListColumn::sortable("label", "db.label", "inventory.deviceBays.columns.label"),
    ListColumn::sortable(
        "description",
        "db.description",
        "inventory.deviceBays.columns.description",
    ),
    ListColumn::fk_filter(
        "installed_device_id",
        "db.installed_device_id",
        "installed_device_id",
        "db.installed_device_id",
        "devices",
        "inventory.deviceBays.columns.installedDevice",
    ),
];

/// Representation of a `dcim_devicebay` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct DeviceBayRecord {
    pub id: Uuid,
    pub device_id: Uuid,
    pub name: String,
    pub label: String,
    pub description: String,
    pub enabled: bool,
    pub installed_device_id: Option<Uuid>,
    pub custom_fields: Option<serde_json::Value>,
}

/// Input for creating a new `dcim_devicebay` row.
#[derive(Debug, Clone)]
pub struct NewDeviceBay {
    pub id: Uuid,
    pub device_id: Uuid,
    pub name: String,
    pub label: Option<String>,
    pub description: Option<String>,
    pub enabled: bool,
    pub installed_device_id: Option<Uuid>,
}

/// Fields that may be updated on an existing `dcim_devicebay` row.
///
/// `installed_device_id` keeps the payload's three-state contract: an absent
/// value keeps the locked preimage, an explicit `null` clears the installation
/// and an id replaces it.
#[derive(Debug, Clone)]
pub struct UpdateDeviceBay {
    pub name: Option<String>,
    pub label: Option<String>,
    pub description: Option<String>,
    pub enabled: Option<bool>,
    pub installed_device_id: Option<Option<Uuid>>,
}

/// Result of a bulk-create operation.
#[derive(Debug, Clone)]
pub struct BulkDeviceBayResult {
    pub created: Vec<DeviceBayRecord>,
    pub errors: Vec<String>,
}

/// Selection, paging and ordering of one device-bay page.
#[derive(Debug, Clone, Default)]
pub struct DeviceBayFilter {
    pub device_id: Vec<Uuid>,
    pub installed_device_id: Vec<Uuid>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row.
    pub visibility: Option<VisibilityPredicate>,
}

impl DeviceBayFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some()
            || self.search.is_some()
            || !self.device_id.is_empty()
            || !self.installed_device_id.is_empty()
    }
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait DeviceBayRepository: Send + Sync {
    /// The one device-bay detail read: the caller's typed Inventory row
    /// predicate decides the row.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<DeviceBayRecord>, AppError>;
    async fn list(
        &self,
        filter: DeviceBayFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<DeviceBayRecord>, i64), AppError>;
    /// Insert one bay, decided by the canonical authorizer on the candidate row
    /// and on the owning and installed Devices it attaches.
    async fn create(
        &self,
        new_bay: &NewDeviceBay,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<DeviceBayRecord, AppError>;
    /// Apply the payload's own columns to the locked row.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateDeviceBay,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<DeviceBayRecord>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewDeviceBay],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkDeviceBayResult, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// The one row projection shared by the list candidate set, the detail read and
/// the writer's stored echo.
const DEVICE_BAY_SELECT_HEAD: &str = r#"
            SELECT db.id,
                   db.device_id,
                   db.name,
                   db.label,
                   db.description,
                   db.enabled,
                   db.installed_device_id,
                   db.custom_field_data
            "#;

const DEVICE_BAY_SELECT_FROM: &str = r#"
            FROM dcim_devicebay db
            "#;

/// Authorize one persisted reference row for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator.
async fn authorize_device_bay_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &'static str,
    field: &str,
    id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token(token)
        .ok_or_else(|| AppError::Internal(format!("unregistered device-bay reference {token}")))?;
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
pub struct SqlxDeviceBayRepository {
    pool: PgPool,
}

impl SqlxDeviceBayRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. A device bay stores but never
    /// writes `tags` or `custom_field_data` from the public payload, so it takes
    /// no field-catalog lock.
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
        Ok(transaction)
    }

    fn push_projection(builder: &mut QueryBuilder<Postgres>, with_total: bool) {
        builder.push(DEVICE_BAY_SELECT_HEAD);
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count\n            ");
        }
        builder.push(DEVICE_BAY_SELECT_FROM);
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<DeviceBayRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE db.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &DEVICE_BAY_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load device_bay: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored values an omission keeps.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<DeviceBayRecord>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT db.id,
                   db.device_id,
                   db.name,
                   db.label,
                   db.description,
                   db.enabled,
                   db.installed_device_id,
                   db.custom_field_data
            FROM dcim_devicebay db
            WHERE db.id = $1
            FOR UPDATE OF db
            "#,
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock device_bay: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction. No preflight
    /// scope is restated and no row predicate is claimed — the mutation decision
    /// is the writer's authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<DeviceBayRecord>, AppError> {
        Self::load(transaction.as_mut(), id, None).await
    }

    /// The one insert owner shared by the single and bulk writers.
    async fn insert_row(
        connection: &mut PgConnection,
        new_bay: &NewDeviceBay,
    ) -> Result<(), AppError> {
        let label = new_bay.label.clone().unwrap_or_default();
        let description = new_bay.description.clone().unwrap_or_default();

        sqlx::query(
            r#"
            INSERT INTO dcim_devicebay (
                id, custom_field_data, device_id, name, label,
                description, installed_device_id, enabled
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, $7)
            "#,
        )
        .bind(new_bay.id)
        .bind(new_bay.device_id)
        .bind(&new_bay.name)
        .bind(&label)
        .bind(&description)
        .bind(new_bay.installed_device_id)
        .bind(new_bay.enabled)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create device_bay: {}", e)))?;
        Ok(())
    }

    /// The candidate decision of one create: the object identity, the owning
    /// Device and the optional installed Device. The single writer and each bulk
    /// savepoint call it before the insert, and the bulk batch replays it for
    /// every inserted candidate immediately before the owning commit.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        new_bay: &NewDeviceBay,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the references, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_bay.id,
                device_bay_policy_attributes(),
            )
            .await?;
        // A create has no preimage: every reference is newly attached.
        authorize_device_bay_reference(
            transaction,
            authorize,
            DEVICE_BAY_DEVICE_CONTENT_TYPE,
            "device_id",
            new_bay.device_id,
        )
        .await?;
        if let Some(installed_device_id) = new_bay.installed_device_id {
            authorize_device_bay_reference(
                transaction,
                authorize,
                DEVICE_BAY_DEVICE_CONTENT_TYPE,
                "installed_device_id",
                installed_device_id,
            )
            .await?;
        }
        Ok(())
    }

    /// One create unit: candidate decision, the insert, the replay and the stored
    /// echo. The single writer wraps it in its own transaction; the bulk writer
    /// wraps each item in a savepoint of the batch transaction.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        new_bay: &NewDeviceBay,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<DeviceBayRecord, AppError> {
        Self::authorize_create_candidate(transaction, new_bay, authorize).await?;

        Self::insert_row(transaction.as_mut(), new_bay).await?;

        // The insert and its FK waits can outlive the first decisions; replay the
        // stored identity and the attached references before the savepoint is
        // released.
        Self::authorize_create_candidate(transaction, new_bay, authorize).await?;

        Self::stored_row(transaction, new_bay.id)
            .await?
            .ok_or_else(|| AppError::Database("Created device bay disappeared".to_string()))
    }

    fn parse_row(row: &PgRow) -> Result<DeviceBayRecord, AppError> {
        Ok(DeviceBayRecord {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read device_bay id: {}", e)))?,
            device_id: row.try_get("device_id").map_err(|e| {
                AppError::Database(format!("Failed to read device_bay device_id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read device_bay name: {}", e))
            })?,
            label: row.try_get("label").map_err(|e| {
                AppError::Database(format!("Failed to read device_bay label: {}", e))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!("Failed to read device_bay description: {}", e))
            })?,
            enabled: row.try_get("enabled").map_err(|e| {
                AppError::Database(format!("Failed to read device_bay enabled: {}", e))
            })?,
            installed_device_id: row
                .try_get::<Option<Uuid>, _>("installed_device_id")
                .ok()
                .flatten(),
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
        })
    }

    fn filter_sql(param: &str, kind: FilterKind) -> Option<&'static str> {
        DEVICE_BAY_COLUMNS.iter().find_map(|column| {
            let filter = column.filter?;
            (filter.param == param && filter.kind == kind).then_some(filter.sql)
        })
    }

    fn push_list_filters(builder: &mut QueryBuilder<Postgres>, filter: &DeviceBayFilter) {
        if !filter.has_row_filter() {
            return;
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &DEVICE_BAY_VISIBILITY_COLUMNS);
        }
        if let Some(sql) = Self::filter_sql("device_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.device_id);
        }
        if let Some(sql) = Self::filter_sql("installed_device_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.installed_device_id);
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &["db.name", "db.label", "db.description"],
            filter.search.as_deref(),
        );
    }

    async fn count_filtered(&self, filter: &DeviceBayFilter) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_devicebay db");
        Self::push_list_filters(&mut builder, filter);
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count device_bays: {}", e)))
    }
}

impl DeviceBayRepository for SqlxDeviceBayRepository {
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<DeviceBayRecord>, AppError> {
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
        filter: DeviceBayFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<DeviceBayRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, true);
        Self::push_list_filters(&mut builder, &filter);
        push_order_by(
            &mut builder,
            DEVICE_BAY_COLUMNS,
            filter.sort.as_ref(),
            "db.name",
        );
        builder.push(", db.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list device_bays: {}", e)))?;

        let total = rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| {
                AppError::Database(format!("Failed to read device_bay total_count: {}", e))
            })?;
        let total = match total {
            Some(total) => total,
            None => self.count_filtered(&filter).await?,
        };

        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<DeviceBayRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_bay: &NewDeviceBay,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<DeviceBayRecord, AppError> {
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
        changes: &UpdateDeviceBay,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<DeviceBayRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row. Update needs its own
        // action only: the owning Device is immutable, so no standalone bay read
        // is claimed.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                device_bay_policy_attributes(),
            )
            .await?;

        let name = changes.name.clone().unwrap_or(existing.name);
        let label = changes.label.clone().unwrap_or(existing.label);
        let description = changes.description.clone().unwrap_or(existing.description);
        let enabled = changes.enabled.unwrap_or(existing.enabled);
        let installed_device_id = match changes.installed_device_id {
            Some(value) => value,
            None => existing.installed_device_id,
        };
        // Only an installation the payload actually changes is a new reference
        // decision; an unchanged one needs no second Device read.
        let installation_changed = installed_device_id != existing.installed_device_id;
        if installation_changed {
            if let Some(installed) = installed_device_id {
                authorize_device_bay_reference(
                    &mut transaction,
                    authorize,
                    DEVICE_BAY_DEVICE_CONTENT_TYPE,
                    "installed_device_id",
                    installed,
                )
                .await?;
            }
        }

        sqlx::query(
            r#"
            UPDATE dcim_devicebay
            SET name = $2, label = $3, description = $4, enabled = $5,
                installed_device_id = $6
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(&label)
        .bind(&description)
        .bind(enabled)
        .bind(installed_device_id)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update device_bay: {}", e)))?;

        // Replay immediately before commit; the write may have waited on a row
        // lock or the installation guard.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                device_bay_policy_attributes(),
            )
            .await?;
        if installation_changed {
            if let Some(installed) = installed_device_id {
                authorize_device_bay_reference(
                    &mut transaction,
                    authorize,
                    DEVICE_BAY_DEVICE_CONTENT_TYPE,
                    "installed_device_id",
                    installed,
                )
                .await?;
            }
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
        items: &[NewDeviceBay],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkDeviceBayResult, AppError> {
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
                    errors.push(format!(
                        "Failed to insert device_bay '{}': {}",
                        item.name, error
                    ));
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's reference lock, so the current authority of the
        // whole batch must be re-decided after that wait. A failure here rolls back
        // the owning transaction instead of persisting a stale decision.
        let persisted: Vec<&NewDeviceBay> = items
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
                        AppError::Database("Bulk-created device bay disappeared".to_string())
                    })?,
            );
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk device_bay insert: {}", e))
        })?;

        Ok(BulkDeviceBayResult { created, errors })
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
                device_bay_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove; a missing row keeps
        // the established idempotent 204 contract.
        if Self::lock_preimage(&mut transaction, id).await?.is_some() {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                "dcim_devicebay",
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
                device_bay_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
