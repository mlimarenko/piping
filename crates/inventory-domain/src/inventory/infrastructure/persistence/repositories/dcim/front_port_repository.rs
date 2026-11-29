//! Front port repository — typed read scope and transaction-bound writers over
//! `dcim_frontport`.
//!
//! `dcim.frontport` is a registered coarse public type: its closed projection is
//! the row identity plus the `object_type` discriminator, so no typed facet is
//! invented here. The response exposes no Device or Module name, so this
//! repository resolves no label and claims no connection-target ceiling for the
//! host reference.
//!
//! NOTE: `dcim_frontport` HAS the piping envelope columns (`external_id`,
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
    FilterKind, ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_string_in,
    push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a front-port row.
pub const FRONT_PORT_CONTENT_TYPE: &str = "dcim.frontport";

/// The Device every front port is attached to. It is a connection-target host,
/// but the front-port response exposes no Device name, so only its coarse
/// Inventory `Read` is required.
const FRONT_PORT_DEVICE_CONTENT_TYPE: &str = "dcim.device";

/// The optional Module a front port sits in: a coarse public Inventory class.
const FRONT_PORT_MODULE_CONTENT_TYPE: &str = "dcim.module";

/// The row predicate of `dcim.frontport`. The class is a registered coarse
/// public type with empty declared keys, so a stored constraint naming another
/// facet is unrepresentable here and compiles to "no row", never to an invented
/// column.
const FRONT_PORT_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "fp.id",
    object_type: "'dcim.frontport'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn front_port_policy_attributes() -> Value {
    json!({"object_type": FRONT_PORT_CONTENT_TYPE})
}

pub const FRONT_PORT_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "device_id",
        "fp.device_id",
        "device_id",
        "fp.device_id",
        "devices",
        "inventory.frontPorts.columns.device",
    ),
    ListColumn::fk_filter(
        "module_id",
        "fp.module_id",
        "module_id",
        "fp.module_id",
        "modules",
        "inventory.frontPorts.columns.module",
    ),
    ListColumn::sortable("name", "fp.name", "inventory.frontPorts.columns.name"),
    ListColumn::sortable("label", "fp.label", "inventory.frontPorts.columns.label"),
    ListColumn::sortable(
        "description",
        "fp.description",
        "inventory.frontPorts.columns.description",
    ),
    ListColumn::enum_filter(
        "type",
        "fp.type",
        "type",
        "inventory.frontPorts.columns.type",
    ),
    ListColumn::sortable("color", "fp.color", "inventory.frontPorts.columns.color"),
    ListColumn::sortable(
        "positions",
        "fp.positions",
        "inventory.frontPorts.columns.positions",
    ),
    ListColumn::enum_filter(
        "mark_connected",
        "fp.mark_connected",
        "fp.mark_connected::text",
        "inventory.frontPorts.columns.markConnected",
    ),
    ListColumn::fk_filter(
        "cable_id",
        "fp.cable_id",
        "cable_id",
        "fp.cable_id",
        "cables",
        "inventory.frontPorts.columns.cable",
    ),
];

/// Representation of a `dcim_frontport` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct FrontPortRecord {
    pub id: Uuid,
    pub device_id: Uuid,
    pub module_id: Option<Uuid>,
    pub name: String,
    pub label: String,
    pub description: String,
    /// Stored as `type` in the DB; trailing underscore avoids Rust keyword clash.
    pub type_: String,
    /// Six-character hex colour code (no leading `#`); empty string when unset.
    pub color: String,
    /// Number of rear-port positions this front port maps to.
    pub positions: i16,
    pub mark_connected: bool,
    pub cable_id: Option<Uuid>,
    pub custom_fields: Option<Value>,
}

/// Input for creating a new `dcim_frontport` row.
#[derive(Debug, Clone)]
pub struct NewFrontPort {
    pub id: Uuid,
    pub device_id: Uuid,
    pub module_id: Option<Uuid>,
    pub name: String,
    pub label: Option<String>,
    pub description: Option<String>,
    pub type_: Option<String>,
    pub color: Option<String>,
    /// Number of rear-port positions; defaults to 1 when not provided.
    pub positions: Option<i16>,
    pub mark_connected: Option<bool>,
}

/// Fields that may be updated on an existing `dcim_frontport` row. The host and
/// the module are immutable, so they are absent.
#[derive(Debug, Clone)]
pub struct UpdateFrontPort {
    pub name: Option<String>,
    pub label: Option<String>,
    pub description: Option<String>,
    pub type_: Option<String>,
    pub color: Option<String>,
    pub positions: Option<i16>,
    pub mark_connected: Option<bool>,
}

/// Result of a bulk-create operation.
#[derive(Debug, Clone)]
pub struct BulkFrontPortResult {
    pub created: Vec<FrontPortRecord>,
    pub errors: Vec<String>,
}

/// Selection, paging and ordering of one front-port page.
#[derive(Debug, Clone, Default)]
pub struct FrontPortFilter {
    pub device_id: Vec<Uuid>,
    pub module_id: Vec<Uuid>,
    pub type_: Vec<String>,
    pub mark_connected: Vec<String>,
    pub cable_id: Vec<Uuid>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row.
    pub visibility: Option<VisibilityPredicate>,
}

impl FrontPortFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some()
            || self.search.is_some()
            || !self.device_id.is_empty()
            || !self.module_id.is_empty()
            || !self.type_.is_empty()
            || !self.mark_connected.is_empty()
            || !self.cable_id.is_empty()
    }
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait FrontPortRepository: Send + Sync {
    /// The one front-port detail read: the caller's typed Inventory row
    /// predicate decides the row.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<FrontPortRecord>, AppError>;
    async fn list(
        &self,
        filter: FrontPortFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<FrontPortRecord>, i64), AppError>;
    /// Insert one port, decided by the canonical authorizer on the candidate row
    /// and on the Device and Module it attaches.
    async fn create(
        &self,
        new_port: &NewFrontPort,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<FrontPortRecord, AppError>;
    /// Apply the payload's own columns to the locked row.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateFrontPort,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<FrontPortRecord>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewFrontPort],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkFrontPortResult, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// The one row projection shared by the list candidate set, the detail read and
/// the writer's stored echo.
const FRONT_PORT_SELECT_HEAD: &str = r#"
            SELECT fp.id,
                   fp.device_id,
                   fp.module_id,
                   fp.name,
                   fp.label,
                   fp.description,
                   fp.type,
                   fp.color,
                   fp.positions,
                   fp.mark_connected,
                   fp.cable_id,
                   fp.custom_field_data
            "#;

const FRONT_PORT_SELECT_FROM: &str = r#"
            FROM dcim_frontport fp
            "#;

/// Authorize one persisted reference row for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator.
async fn authorize_front_port_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &'static str,
    field: &str,
    id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token(token)
        .ok_or_else(|| AppError::Internal(format!("unregistered front-port reference {token}")))?;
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
pub struct SqlxFrontPortRepository {
    pool: PgPool,
}

impl SqlxFrontPortRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. A front port stores but never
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
        builder.push(FRONT_PORT_SELECT_HEAD);
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count\n            ");
        }
        builder.push(FRONT_PORT_SELECT_FROM);
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<FrontPortRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE fp.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &FRONT_PORT_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load front_port: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored values an omission keeps.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<FrontPortRecord>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT fp.id,
                   fp.device_id,
                   fp.module_id,
                   fp.name,
                   fp.label,
                   fp.description,
                   fp.type,
                   fp.color,
                   fp.positions,
                   fp.mark_connected,
                   fp.cable_id,
                   fp.custom_field_data
            FROM dcim_frontport fp
            WHERE fp.id = $1
            FOR UPDATE OF fp
            "#,
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock front_port: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction. No preflight
    /// scope is restated and no row predicate is claimed — the mutation decision
    /// is the writer's authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<FrontPortRecord>, AppError> {
        Self::load(transaction.as_mut(), id, None).await
    }

    /// The one insert owner shared by the single and bulk writers.
    async fn insert_row(
        connection: &mut PgConnection,
        new_port: &NewFrontPort,
    ) -> Result<(), AppError> {
        let label = new_port.label.clone().unwrap_or_default();
        let description = new_port.description.clone().unwrap_or_default();
        let type_ = new_port.type_.clone().unwrap_or_default();
        let color = new_port.color.clone().unwrap_or_default();
        let positions = new_port.positions.unwrap_or(1);
        let mark_connected = new_port.mark_connected.unwrap_or(false);

        sqlx::query(
            r#"
            INSERT INTO dcim_frontport (
                id, custom_field_data, device_id, module_id, name, label,
                description, type, color, positions, mark_connected
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, $8, $9, $10)
            "#,
        )
        .bind(new_port.id)
        .bind(new_port.device_id)
        .bind(new_port.module_id)
        .bind(&new_port.name)
        .bind(&label)
        .bind(&description)
        .bind(&type_)
        .bind(&color)
        .bind(positions)
        .bind(mark_connected)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create front_port: {}", e)))?;
        Ok(())
    }

    /// The candidate decision of one create: the object identity and the newly
    /// attached Device and Module. The single writer and each bulk savepoint call
    /// it before the insert, and the bulk batch replays it for every inserted
    /// candidate immediately before the owning commit.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        new_port: &NewFrontPort,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the references, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_port.id,
                front_port_policy_attributes(),
            )
            .await?;
        // A create has no preimage: every reference is newly attached.
        authorize_front_port_reference(
            transaction,
            authorize,
            FRONT_PORT_DEVICE_CONTENT_TYPE,
            "device_id",
            new_port.device_id,
        )
        .await?;
        if let Some(module_id) = new_port.module_id {
            authorize_front_port_reference(
                transaction,
                authorize,
                FRONT_PORT_MODULE_CONTENT_TYPE,
                "module_id",
                module_id,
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
        new_port: &NewFrontPort,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<FrontPortRecord, AppError> {
        Self::authorize_create_candidate(transaction, new_port, authorize).await?;

        Self::insert_row(transaction.as_mut(), new_port).await?;

        // The insert and its FK waits can outlive the first decisions; replay the
        // stored identity and the attached references before the savepoint is
        // released.
        Self::authorize_create_candidate(transaction, new_port, authorize).await?;

        Self::stored_row(transaction, new_port.id)
            .await?
            .ok_or_else(|| AppError::Database("Created front port disappeared".to_string()))
    }

    fn parse_row(row: &PgRow) -> Result<FrontPortRecord, AppError> {
        Ok(FrontPortRecord {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read front_port id: {}", e)))?,
            device_id: row.try_get("device_id").map_err(|e| {
                AppError::Database(format!("Failed to read front_port device_id: {}", e))
            })?,
            module_id: row.try_get::<Option<Uuid>, _>("module_id").map_err(|e| {
                AppError::Database(format!("Failed to read front_port module_id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read front_port name: {}", e))
            })?,
            label: row.try_get("label").map_err(|e| {
                AppError::Database(format!("Failed to read front_port label: {}", e))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!("Failed to read front_port description: {}", e))
            })?,
            type_: row.try_get::<String, _>("type").map_err(|e| {
                AppError::Database(format!("Failed to read front_port type: {}", e))
            })?,
            color: row.try_get::<String, _>("color").map_err(|e| {
                AppError::Database(format!("Failed to read front_port color: {}", e))
            })?,
            positions: row.try_get("positions").map_err(|e| {
                AppError::Database(format!("Failed to read front_port positions: {}", e))
            })?,
            mark_connected: row.try_get("mark_connected").map_err(|e| {
                AppError::Database(format!("Failed to read front_port mark_connected: {}", e))
            })?,
            cable_id: row.try_get::<Option<Uuid>, _>("cable_id").ok().flatten(),
            custom_fields: row
                .try_get::<Option<Value>, _>("custom_field_data")
                .ok()
                .flatten(),
        })
    }

    fn filter_sql(param: &str, kind: FilterKind) -> Option<&'static str> {
        FRONT_PORT_COLUMNS.iter().find_map(|column| {
            let filter = column.filter?;
            (filter.param == param && filter.kind == kind).then_some(filter.sql)
        })
    }

    fn push_list_filters(builder: &mut QueryBuilder<Postgres>, filter: &FrontPortFilter) {
        if !filter.has_row_filter() {
            return;
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &FRONT_PORT_VISIBILITY_COLUMNS);
        }
        if let Some(sql) = Self::filter_sql("device_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.device_id);
        }
        if let Some(sql) = Self::filter_sql("module_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.module_id);
        }
        if let Some(sql) = Self::filter_sql("type", FilterKind::String) {
            push_string_in(builder, &mut where_state, sql, &filter.type_);
        }
        if let Some(sql) = Self::filter_sql("mark_connected", FilterKind::String) {
            push_string_in(builder, &mut where_state, sql, &filter.mark_connected);
        }
        if let Some(sql) = Self::filter_sql("cable_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.cable_id);
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "fp.name",
                "fp.label",
                "fp.description",
                "fp.type",
                "fp.color",
                "fp.positions",
                "fp.mark_connected",
            ],
            filter.search.as_deref(),
        );
    }

    async fn count_filtered(&self, filter: &FrontPortFilter) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_frontport fp");
        Self::push_list_filters(&mut builder, filter);
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count front_ports: {}", e)))
    }
}

impl FrontPortRepository for SqlxFrontPortRepository {
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<FrontPortRecord>, AppError> {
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
        filter: FrontPortFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<FrontPortRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, true);
        Self::push_list_filters(&mut builder, &filter);
        push_order_by(
            &mut builder,
            FRONT_PORT_COLUMNS,
            filter.sort.as_ref(),
            "fp.name",
        );
        builder.push(", fp.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list front_ports: {}", e)))?;

        let total = rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| {
                AppError::Database(format!("Failed to read front_port total_count: {}", e))
            })?;
        let total = match total {
            Some(total) => total,
            None => self.count_filtered(&filter).await?,
        };

        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<FrontPortRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_port: &NewFrontPort,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<FrontPortRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record = Self::create_in_transaction(&mut transaction, new_port, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateFrontPort,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<FrontPortRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row. Update needs its own
        // action only: the payload has no host or module field and no authorable
        // reference, so no standalone port read is claimed.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                front_port_policy_attributes(),
            )
            .await?;

        let name = changes.name.clone().unwrap_or(existing.name);
        let label = changes.label.clone().unwrap_or(existing.label);
        let description = changes.description.clone().unwrap_or(existing.description);
        let type_ = changes.type_.clone().unwrap_or(existing.type_);
        let color = changes.color.clone().unwrap_or(existing.color);
        let positions = changes.positions.unwrap_or(existing.positions);
        let mark_connected = changes.mark_connected.unwrap_or(existing.mark_connected);

        sqlx::query(
            r#"
            UPDATE dcim_frontport
            SET name = $2, label = $3, description = $4, type = $5,
                color = $6, positions = $7, mark_connected = $8
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(&label)
        .bind(&description)
        .bind(&type_)
        .bind(&color)
        .bind(positions)
        .bind(mark_connected)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update front_port: {}", e)))?;

        // Replay immediately before commit; the write may have waited on a row
        // lock.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                front_port_policy_attributes(),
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
        items: &[NewFrontPort],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkFrontPortResult, AppError> {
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
                        "Failed to insert front_port '{}': {}",
                        item.name, error
                    ));
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's reference lock, so the current authority of the
        // whole batch must be re-decided after that wait. A failure here rolls back
        // the owning transaction instead of persisting a stale decision.
        let persisted: Vec<&NewFrontPort> = items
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
                        AppError::Database("Bulk-created front port disappeared".to_string())
                    })?,
            );
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk front_port insert: {}", e))
        })?;

        Ok(BulkFrontPortResult { created, errors })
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
                front_port_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove; a missing row keeps
        // the established idempotent 204 contract.
        if Self::lock_preimage(&mut transaction, id).await?.is_some() {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                "dcim_frontport",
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
                front_port_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
