//! Cable repository — typed read scope, the bundle label and transaction-bound
//! writers.
//!
//! `dcim.cable` is a registered coarse public type: its closed projection is the
//! row identity plus the `object_type` discriminator, so no typed facet is
//! invented here. `bundle_id` is a foreign key to `dcim_cablebundle`, whose public
//! label has its own `Read`: the row projection never selects the joined name, a
//! page renders it through the caller's per-type predicate, and a writer echo
//! decides it on its own transaction. A hidden bundle keeps its structural
//! `bundle_id` and renders a null `bundle_name`.

use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{Acquire, PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use super::hardware_graph::lock_hardware_graph;
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::{
    closed_reference_projection, current_reference_read,
};
use crate::inventory::domain::content_type;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_id_filter, push_order_by, push_search_ilike,
    push_string_in, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a cable row and the bundle class its label
/// belongs to.
const CABLE_CONTENT_TYPE: &str = "dcim.cable";
const CABLE_BUNDLE_CONTENT_TYPE: &str = "dcim.cablebundle";

/// The table the shared delete guard scans for inbound references.
const CABLE_TABLE: &str = "dcim_cable";

pub const CABLE_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "bundle",
        "b.name",
        "bundle_id",
        "t.bundle_id",
        "cableBundles",
        "inventory.resources.fields.bundle",
    ),
    ListColumn::enum_filter(
        "type",
        "t.type",
        "t.type",
        "inventory.resources.fields.type",
    ),
    ListColumn::enum_filter(
        "status",
        "t.status",
        "t.status",
        "inventory.resources.fields.status",
    ),
    ListColumn::sortable("label", "t.label", "inventory.resources.fields.label"),
    ListColumn::sortable("color", "t.color", "inventory.resources.fields.color"),
    ListColumn::sortable("length", "t.length", "inventory.resources.fields.length"),
    ListColumn::enum_filter(
        "length_unit",
        "t.length_unit",
        "t.length_unit",
        "inventory.resources.fields.lengthUnit",
    ),
];

/// The row predicate of `dcim.cable`. The class is a registered coarse public
/// type: only the identity and the `dcim.cable` discriminator are representable.
const CABLE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'dcim.cable'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn cable_policy_attributes() -> Value {
    serde_json::json!({"object_type": CABLE_CONTENT_TYPE})
}

/// Minimal representation of a `dcim_cable` row exposed by the REST API.
///
/// `bundle_name` is never selected from the row join: it is the bundle's own
/// public label, decided by a second scope.
#[derive(Debug, Clone)]
pub struct CableRecord {
    pub id: Uuid,
    pub bundle_id: Option<Uuid>,
    pub bundle_name: Option<String>,
    pub type_: Option<String>,
    pub status: String,
    pub label: Option<String>,
    pub color: Option<String>,
    pub length: Option<f64>,
    pub length_unit: Option<String>,
}

/// Input for creating a new `dcim_cable` row.
#[derive(Debug, Clone)]
pub struct NewCable {
    pub id: Uuid,
    pub bundle_id: Option<Uuid>,
    pub type_: Option<String>,
    pub status: Option<String>,
    pub label: Option<String>,
    pub color: Option<String>,
    pub length: Option<f64>,
    pub length_unit: Option<String>,
}

/// Fields that may be updated on an existing `dcim_cable` row.
#[derive(Debug, Clone)]
pub struct UpdateCable {
    pub bundle_id: Option<Option<Uuid>>,
    pub type_: Option<String>,
    pub status: Option<String>,
    pub label: Option<String>,
    pub color: Option<String>,
    pub length: Option<f64>,
    pub length_unit: Option<String>,
}

/// Result of a bulk-create operation.
#[derive(Debug, Clone)]
pub struct BulkCableResult {
    pub created: Vec<CableRecord>,
    pub errors: Vec<String>,
}

/// Selection, paging and ordering of one cable page.
#[derive(Debug, Clone, Default)]
pub struct CableFilter {
    pub bundle_id: Vec<Uuid>,
    pub ids: Option<Vec<Uuid>>,
    pub search: Option<String>,
    pub type_: Vec<String>,
    pub status: Vec<String>,
    pub length_unit: Vec<String>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row.
    pub visibility: Option<VisibilityPredicate>,
}

impl CableFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some()
            || self.ids.is_some()
            || !self.bundle_id.is_empty()
            || self.search.is_some()
            || !self.type_.is_empty()
            || !self.status.is_empty()
            || !self.length_unit.is_empty()
    }
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait CableRepository: Send + Sync {
    /// The one cable detail read: the caller's typed Inventory row predicate
    /// decides the row.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<CableRecord>, AppError>;
    async fn list(
        &self,
        filter: CableFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<CableRecord>, i64), AppError>;
    /// Insert one cable, decided by the canonical authorizer on the candidate row
    /// and on the bundle it attaches.
    async fn create(
        &self,
        new_cable: &NewCable,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CableRecord, AppError>;
    /// Apply the payload's own columns to the locked row.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateCable,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<CableRecord>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewCable],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkCableResult, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// The one row projection. `bundle_name` is deliberately absent: the bundle's
/// public label is decided by its own `Read`, never by the row join.
const CABLE_SELECT_HEAD: &str = r#"
            SELECT t.id,
                   t.type,
                   t.status,
                   t.label,
                   t.color,
                   t.length::float8 AS length,
                   t.length_unit,
                   t.bundle_id
            "#;

const CABLE_SELECT_FROM: &str = r#"
            FROM dcim_cable t
            LEFT JOIN dcim_cablebundle b ON b.id = t.bundle_id
            "#;

/// Authorize `Read` of the bundle a payload attaches, locked `FOR SHARE` first so
/// authority is decided on the row that will actually be referenced.
async fn authorize_bundle_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    bundle_id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token(CABLE_BUNDLE_CONTENT_TYPE).ok_or_else(|| {
        AppError::Internal(format!(
            "unregistered cable reference {CABLE_BUNDLE_CONTENT_TYPE}"
        ))
    })?;
    let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(definition.table)
        .push(" t WHERE t.id = ")
        .push_bind(bundle_id)
        .push(" FOR SHARE");
    let row: Option<Value> = query
        .build_query_scalar()
        .fetch_optional(&mut **transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let row = row.ok_or_else(|| AppError::Validation("bundle_id does not exist".to_string()))?;
    authorize
        .authorize(
            transaction.as_mut(),
            Action::Read,
            bundle_id,
            closed_reference_projection(CABLE_BUNDLE_CONTENT_TYPE, &row)?,
        )
        .await
}

#[derive(Clone)]
pub struct SqlxCableRepository {
    pool: PgPool,
}

impl SqlxCableRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn map_write_error(error: sqlx::Error) -> AppError {
        if error
            .as_database_error()
            .is_some_and(|e| e.is_foreign_key_violation())
        {
            AppError::Validation("Cable references a missing related record".to_string())
        } else {
            AppError::Database(format!("Failed to write cable: {error}"))
        }
    }

    fn normalize_color(value: Option<&str>) -> Result<String, AppError> {
        let trimmed = value.unwrap_or("").trim();
        if trimmed.is_empty() {
            return Ok(String::new());
        }

        let body = trimmed
            .strip_prefix('#')
            .unwrap_or(trimmed)
            .to_ascii_lowercase();
        let expanded = match body.len() {
            3 if body.chars().all(|c| c.is_ascii_hexdigit()) => {
                body.chars().flat_map(|c| [c, c]).collect::<String>()
            }
            6 if body.chars().all(|c| c.is_ascii_hexdigit()) => body,
            _ => {
                return Err(AppError::Validation(
                    "Cable color must be a 3- or 6-digit hex color".to_string(),
                ));
            }
        };
        Ok(expanded)
    }

    /// The canonical native write transaction: READ COMMITTED, native tag
    /// memberships, then the hardware graph. Cable terminations live on the
    /// component rows, so the graph owns every write that touches them.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    fn parse_row(row: &PgRow) -> Result<CableRecord, AppError> {
        Ok(CableRecord {
            bundle_id: row
                .try_get("bundle_id")
                .map_err(|e| AppError::Database(format!("Failed to read cable bundle_id: {e}")))?,
            bundle_name: None,
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read cable id: {}", e)))?,
            type_: row
                .try_get::<Option<String>, _>("type")
                .map_err(|e| AppError::Database(format!("Failed to read cable type: {}", e)))?,
            status: row
                .try_get("status")
                .map_err(|e| AppError::Database(format!("Failed to read cable status: {}", e)))?,
            label: row
                .try_get::<Option<String>, _>("label")
                .map_err(|e| AppError::Database(format!("Failed to read cable label: {}", e)))?,
            color: row
                .try_get::<Option<String>, _>("color")
                .map_err(|e| AppError::Database(format!("Failed to read cable color: {}", e)))?,
            length: row
                .try_get::<Option<f64>, _>("length")
                .map_err(|e| AppError::Database(format!("Failed to read cable length: {}", e)))?,
            length_unit: row
                .try_get::<Option<String>, _>("length_unit")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read cable length_unit: {}", e))
                })?,
        })
    }

    fn push_filters(builder: &mut QueryBuilder<Postgres>, filter: &CableFilter) {
        if !filter.has_row_filter() {
            return;
        }

        let mut where_state = WhereState::new();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &CABLE_VISIBILITY_COLUMNS);
        }
        push_uuid_in(builder, &mut where_state, "t.bundle_id", &filter.bundle_id);
        push_id_filter(builder, &mut where_state, "t.id", filter.ids.as_deref());
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "t.type",
                "t.status",
                "t.label",
                "t.color",
                "t.length",
                "t.length_unit",
            ],
            filter.search.as_deref(),
        );
        push_string_in(builder, &mut where_state, "t.type", &filter.type_);
        push_string_in(builder, &mut where_state, "t.status", &filter.status);
        push_string_in(
            builder,
            &mut where_state,
            "t.length_unit",
            &filter.length_unit,
        );
    }

    fn push_projection(builder: &mut QueryBuilder<Postgres>, with_total: bool) {
        builder.push(CABLE_SELECT_HEAD);
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count\n            ");
        }
        builder.push(CABLE_SELECT_FROM);
    }

    /// The empty-page total of one scoped and filtered cable page.
    async fn count_filtered(&self, filter: &CableFilter) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_cable t");
        Self::push_filters(&mut builder, filter);
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count cables: {}", e)))
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<CableRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE t.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &CABLE_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load cable: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the only
    /// authority for the stored values an omission keeps and for deciding whether
    /// the bundle actually changed.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<CableRecord>, AppError> {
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
            .map_err(|e| AppError::Database(format!("Failed to lock cable: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The current bundle label of one stored cable on the writer's own
    /// transaction: a refusal withholds the name, an absent bundle row is an
    /// absent name, and every other failure propagates.
    async fn stored_bundle_name(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        bundle_id: Option<Uuid>,
    ) -> Result<Option<String>, AppError> {
        let Some(bundle_id) = bundle_id else {
            return Ok(None);
        };
        Ok(current_reference_read(
            transaction.as_mut(),
            authorize,
            CABLE_BUNDLE_CONTENT_TYPE,
            bundle_id,
        )
        .await?
        .and_then(|bundle| bundle["name"].as_str().map(str::to_owned)))
    }

    /// The post-mutation read-back on the writer's own transaction: the stored row
    /// plus the current label decision of its bundle.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<CableRecord>, AppError> {
        let Some(mut record) = Self::load(transaction.as_mut(), id, None).await? else {
            return Ok(None);
        };
        record.bundle_name =
            Self::stored_bundle_name(transaction, authorize, record.bundle_id).await?;
        Ok(Some(record))
    }

    /// The candidate decision of one create: the object identity and the newly
    /// attached bundle reference.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        new_cable: &NewCable,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the reference, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_cable.id,
                cable_policy_attributes(),
            )
            .await?;
        if let Some(bundle_id) = new_cable.bundle_id {
            authorize_bundle_reference(transaction, authorize, bundle_id).await?;
        }
        Ok(())
    }

    async fn insert_row(
        connection: &mut PgConnection,
        new_cable: &NewCable,
    ) -> Result<(), AppError> {
        let status = new_cable
            .status
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("connected")
            .to_string();
        let label = new_cable.label.clone().unwrap_or_default();
        let color = Self::normalize_color(new_cable.color.as_deref())?;

        sqlx::query(
            r#"
            INSERT INTO dcim_cable (
                id, custom_field_data, type, status, label, color, length,
                length_unit, comments, description, profile, tags, bundle_id
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, '', '', '', '{}', $8)
            "#,
        )
        .bind(new_cable.id)
        .bind(new_cable.type_.as_deref())
        .bind(&status)
        .bind(&label)
        .bind(&color)
        .bind(new_cable.length)
        .bind(new_cable.length_unit.as_deref())
        .bind(new_cable.bundle_id)
        .execute(&mut *connection)
        .await
        .map_err(Self::map_write_error)?;
        Ok(())
    }

    /// One create unit: candidate decision, the insert, the replay and the stored
    /// echo. The bulk writer runs it inside one savepoint per item.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        new_cable: &NewCable,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CableRecord, AppError> {
        Self::authorize_create_candidate(transaction, new_cable, authorize).await?;
        Self::insert_row(transaction.as_mut(), new_cable).await?;
        // The insert and its FK waits can outlive the first decision; replay the
        // stored identity and the attached bundle before the commit.
        Self::authorize_create_candidate(transaction, new_cable, authorize).await?;
        Self::stored_row(transaction, new_cable.id, authorize)
            .await?
            .ok_or_else(|| AppError::Database("Created cable disappeared".to_string()))
    }
}

impl CableRepository for SqlxCableRepository {
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<CableRecord>, AppError> {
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
        filter: CableFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<CableRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, true);
        Self::push_filters(&mut builder, &filter);
        push_order_by(&mut builder, CABLE_COLUMNS, sort.as_ref(), "t.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list cables: {}", e)))?;

        let total = rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| AppError::Database(format!("Failed to read cable total_count: {}", e)))?;
        let total = match total {
            Some(total) => total,
            None => self.count_filtered(&filter).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_cable: &NewCable,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CableRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record = Self::create_in_transaction(&mut transaction, new_cable, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateCable,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<CableRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row. Update claims its own
        // action only: the payload restates the row's columns, so no standalone
        // cable read is claimed.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                cable_policy_attributes(),
            )
            .await?;

        let type_ = if changes.type_.is_some() {
            changes.type_.clone()
        } else {
            existing.type_
        };
        let status = changes.status.clone().unwrap_or(existing.status);
        let bundle_id = changes.bundle_id.unwrap_or(existing.bundle_id);
        let label = if changes.label.is_some() {
            changes.label.clone()
        } else {
            existing.label
        };
        let color = if let Some(color) = changes.color.as_deref() {
            Some(Self::normalize_color(Some(color))?)
        } else {
            existing.color
        };
        let length = if changes.length.is_some() {
            changes.length
        } else {
            existing.length
        };
        let length_unit = if changes.length_unit.is_some() {
            changes.length_unit.clone()
        } else {
            existing.length_unit
        };

        // Only a newly attached bundle needs its own Read; the stored one keeps the
        // right it was written with.
        let bundle_changed = bundle_id != existing.bundle_id;
        if bundle_changed && let Some(bundle_id) = bundle_id {
            authorize_bundle_reference(&mut transaction, authorize, bundle_id).await?;
        }

        sqlx::query(
            r#"
            UPDATE dcim_cable
            SET type = $2, status = $3, label = $4, color = $5, length = $6,
                length_unit = $7, bundle_id = $8
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(type_.as_deref())
        .bind(&status)
        .bind(label.as_deref())
        .bind(color.as_deref())
        .bind(length)
        .bind(length_unit.as_deref())
        .bind(bundle_id)
        .execute(&mut *transaction)
        .await
        .map_err(Self::map_write_error)?;

        // Replay immediately before commit; the write may have waited on a row
        // lock, a trigger or an index.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                cable_policy_attributes(),
            )
            .await?;
        if bundle_changed && let Some(bundle_id) = bundle_id {
            authorize_bundle_reference(&mut transaction, authorize, bundle_id).await?;
        }

        let record = Self::stored_row(&mut transaction, id, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn bulk_create(
        &self,
        items: &[NewCable],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkCableResult, AppError> {
        let mut errors = Vec::new();
        let mut inserted: Vec<Uuid> = Vec::new();

        // One batch transaction and one graph lock, with one savepoint per item: a
        // refused or failed item rolls back alone while the others still commit.
        // Constraints are made immediate so a bad reference surfaces inside its own
        // savepoint.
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
                    // The echo is rebuilt after the final replay below, so no label
                    // rendered before a later wait is returned as current.
                    inserted.push(record.id);
                }
                Err(error) => {
                    savepoint.rollback().await.map_err(|rollback_error| {
                        AppError::Database(format!(
                            "Failed to roll back savepoint: {rollback_error}"
                        ))
                    })?;
                    errors.push(format!("Failed to insert cable: {error}"));
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's reference lock, so the current authority of the
        // whole batch must be re-decided after that wait. A failure here rolls back
        // the owning transaction instead of persisting a stale decision.
        let persisted: Vec<&NewCable> = items
            .iter()
            .filter(|item| inserted.contains(&item.id))
            .collect();
        for item in &persisted {
            Self::authorize_create_candidate(&mut transaction, item, authorize).await?;
        }
        let mut created = Vec::with_capacity(persisted.len());
        for item in &persisted {
            created.push(
                Self::stored_row(&mut transaction, item.id, authorize)
                    .await?
                    .ok_or_else(|| {
                        AppError::Database("Bulk-created cable disappeared".to_string())
                    })?,
            );
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk cable insert: {}", e))
        })?;

        Ok(BulkCableResult { created, errors })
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
                cable_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove; a missing row keeps
        // the established idempotent contract.
        if Self::lock_preimage(&mut transaction, id).await?.is_some() {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                CABLE_TABLE,
                id,
            )
            .await?;
        }
        // The guard scans referencing rows after the first decision; replay the same
        // identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                cable_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_ui_hex_color_to_netbox_storage_format() {
        assert_eq!(
            SqlxCableRepository::normalize_color(Some("#155DFC")).unwrap(),
            "155dfc",
        );
        assert_eq!(
            SqlxCableRepository::normalize_color(Some("abc")).unwrap(),
            "aabbcc",
        );
        assert_eq!(SqlxCableRepository::normalize_color(None).unwrap(), "");
    }

    #[test]
    fn rejects_invalid_cable_color() {
        let error = SqlxCableRepository::normalize_color(Some("#12g")).unwrap_err();
        assert!(matches!(error, AppError::Validation(_)));
    }
}
