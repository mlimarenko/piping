//! Rack type repository — scoped reads and the canonical rack-type writer.
//!
//! The collection read is filtered by the caller's typed Inventory row
//! predicate and the hydrated manufacturer label is only rendered for a
//! Manufacturer row the caller may read. Writes run in one READ COMMITTED
//! transaction that authorizes the locked original and the effective candidate,
//! checks a newly attached manufacturer reference on the same locked connection,
//! and replays every decision after the write.
//!
//! Runtime sqlx only (`sqlx::query` + `.bind`) so the crate type-checks and the
//! contract verifies via `cargo check` without a database.

use std::collections::HashSet;

use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Transaction};
use uuid::Uuid;

use super::manufacturer_repository::{MANUFACTURER_CONTENT_TYPE, manufacturer_policy_projection};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_string_in,
    push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

/// Canonical content-type token of a rack type row.
pub const RACK_TYPE_CONTENT_TYPE: &str = "dcim.racktype";

pub const RACK_TYPE_LIST_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "external_id",
        "rt.external_id",
        "inventory.rackTypes.columns.externalId",
    ),
    // The sort key is the rendered label, not the joined column: a manufacturer
    // the caller may not read contributes `NULL`, so ordering never compares a
    // name the caller cannot see.
    ListColumn::fk_filter(
        "manufacturer",
        "manufacturer_name",
        "manufacturer_id",
        "rt.manufacturer_id",
        "manufacturers",
        "inventory.rackTypes.columns.manufacturer",
    ),
    ListColumn::sortable("model", "rt.model", "inventory.rackTypes.columns.model"),
    ListColumn::sortable("slug", "rt.slug", "inventory.rackTypes.columns.slug"),
    ListColumn::enum_filter(
        "form_factor",
        "rt.form_factor",
        "rt.form_factor",
        "inventory.rackTypes.columns.formFactor",
    ),
    ListColumn::sortable("width", "rt.width", "inventory.rackTypes.columns.width"),
    ListColumn::sortable(
        "u_height",
        "rt.u_height",
        "inventory.rackTypes.columns.uHeight",
    ),
    ListColumn::sortable(
        "starting_unit",
        "rt.starting_unit",
        "inventory.rackTypes.columns.startingUnit",
    ),
    ListColumn::enum_filter(
        "desc_units",
        "rt.desc_units",
        "rt.desc_units::text",
        "inventory.rackTypes.columns.descUnits",
    ),
    ListColumn::sortable(
        "outer_width",
        "rt.outer_width",
        "inventory.rackTypes.columns.outerWidth",
    ),
    ListColumn::sortable(
        "outer_depth",
        "rt.outer_depth",
        "inventory.rackTypes.columns.outerDepth",
    ),
    ListColumn::sortable(
        "outer_height",
        "rt.outer_height",
        "inventory.rackTypes.columns.outerHeight",
    ),
    ListColumn::enum_filter(
        "outer_unit",
        "rt.outer_unit",
        "rt.outer_unit",
        "inventory.rackTypes.columns.outerUnit",
    ),
    ListColumn::sortable(
        "mounting_depth",
        "rt.mounting_depth",
        "inventory.rackTypes.columns.mountingDepth",
    ),
    ListColumn::sortable("weight", "rt.weight", "inventory.rackTypes.columns.weight"),
    ListColumn::sortable(
        "max_weight",
        "rt.max_weight",
        "inventory.rackTypes.columns.maxWeight",
    ),
    ListColumn::enum_filter(
        "weight_unit",
        "rt.weight_unit",
        "rt.weight_unit",
        "inventory.rackTypes.columns.weightUnit",
    ),
    ListColumn::sortable(
        "description",
        "rt.description",
        "inventory.rackTypes.columns.description",
    ),
    ListColumn::sortable("tags", "rt.tags", "inventory.rackTypes.columns.tags"),
    ListColumn::sortable(
        "piping_synced_at",
        "rt.piping_synced_at",
        "inventory.rackTypes.columns.syncedAt",
    ),
];

/// The one `dcim_racktype` column list. Every query aliases the row as `rt` and
/// the `weight::float8`/`cooling_capacity::float8` casts are load-bearing —
/// NUMERIC does not decode into f64.
macro_rules! rack_type_columns {
    () => {
        r#"
    rt.id, rt.external_id, rt.manufacturer_id, rt.model, rt.slug, rt.form_factor,
    rt.width, rt.u_height, rt.starting_unit, rt.desc_units, rt.outer_width,
    rt.outer_depth, rt.outer_height, rt.outer_unit, rt.mounting_depth,
    rt.cooling_capability, rt.cooling_capacity::float8 AS cooling_capacity,
    rt.weight::float8 AS weight, rt.max_weight, rt.weight_unit, rt.description,
    rt.owner_id, rt.tags, rt.custom_field_data, rt.piping_synced_at
"#
    };
}

/// Representation of a `dcim_racktype` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct RackTypeRecord {
    pub cooling_capability: Option<String>,
    pub cooling_capacity: Option<f64>,
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub manufacturer_id: Uuid,
    pub model: String,
    pub slug: String,
    pub form_factor: String,
    pub width: Option<i16>,
    pub u_height: Option<i16>,
    pub starting_unit: Option<i16>,
    pub desc_units: bool,
    pub outer_width: Option<i16>,
    pub outer_depth: Option<i16>,
    pub outer_height: Option<i16>,
    pub outer_unit: Option<String>,
    pub mounting_depth: Option<i16>,
    pub weight: Option<f64>,
    pub max_weight: Option<i32>,
    pub weight_unit: Option<String>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
    /// Stored metadata this REST resource does not publish. It is read so a
    /// payload write can prove it leaves the column alone.
    pub custom_fields: Option<serde_json::Value>,
    pub piping_synced_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Hydrated list row for `dcim_racktype` — includes the manufacturer name
/// resolved via LEFT JOIN for the collection list endpoint. The name is `None`
/// when the caller may not read that manufacturer; the structural id stays.
#[derive(Debug, Clone)]
pub struct RackTypeListItem {
    pub record: RackTypeRecord,
    pub manufacturer_name: Option<String>,
}

/// Input for creating a new `dcim_racktype` row.
#[derive(Debug, Clone)]
pub struct NewRackType {
    pub cooling_capability: Option<String>,
    pub cooling_capacity: Option<f64>,
    pub id: Uuid,
    pub manufacturer_id: Uuid,
    pub model: String,
    pub slug: String,
    pub form_factor: String,
    pub width: i16,
    pub u_height: i16,
    pub starting_unit: i16,
    pub desc_units: bool,
    pub outer_width: Option<i16>,
    pub outer_depth: Option<i16>,
    pub outer_height: Option<i16>,
    pub outer_unit: Option<String>,
    pub mounting_depth: Option<i16>,
    pub weight: Option<f64>,
    pub max_weight: Option<i32>,
    pub weight_unit: Option<String>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
}

/// Fields that may be updated on an existing `dcim_racktype` row.
///
/// `None` means "leave the stored value". `cooling_capability` and
/// `cooling_capacity` are double options: the outer `None` omits the field, the
/// inner `None` clears it — the explicit nullable patch of this resource.
#[derive(Debug, Clone)]
pub struct UpdateRackType {
    pub cooling_capability: Option<Option<String>>,
    pub cooling_capacity: Option<Option<f64>>,
    pub manufacturer_id: Option<Uuid>,
    pub model: Option<String>,
    pub slug: Option<String>,
    pub form_factor: Option<String>,
    pub width: Option<i16>,
    pub u_height: Option<i16>,
    pub starting_unit: Option<i16>,
    pub desc_units: Option<bool>,
    pub outer_width: Option<i16>,
    pub outer_depth: Option<i16>,
    pub outer_height: Option<i16>,
    pub outer_unit: Option<String>,
    pub mounting_depth: Option<i16>,
    pub weight: Option<f64>,
    pub max_weight: Option<i32>,
    pub weight_unit: Option<String>,
    pub description: Option<String>,
}

/// The filtered candidate set of one rack-type read. The caller's typed row
/// predicate participates, so the page, its total and an empty page all describe
/// the same visible set.
#[derive(Debug, Default)]
pub struct RackTypeFilter {
    pub search: Option<String>,
    pub manufacturer_id: Vec<Uuid>,
    pub form_factor: Vec<String>,
    pub desc_units: Vec<String>,
    pub outer_unit: Vec<String>,
    pub weight_unit: Vec<String>,
    pub sort: Option<SortSpec>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait RackTypeRepository: Send + Sync {
    /// The one rack-type read. `visibility` is the caller's typed Inventory row
    /// predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<RackTypeRecord>, AppError>;
    /// Hydrated collection read. `manufacturer_visibility` scopes the joined
    /// label: a manufacturer the caller cannot read contributes no name, while
    /// its structural id and the rack-type row stay visible.
    async fn list_hydrated(
        &self,
        filter: RackTypeFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        visibility: Option<&VisibilityPredicate>,
        manufacturer_visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<RackTypeListItem>, i64), AppError>;
    /// Insert one rack type, decided by the canonical authorizer on the candidate
    /// row and on its actual manufacturer reference.
    async fn create(
        &self,
        new_type: &NewRackType,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<RackTypeRecord, AppError>;
    /// Replace the payload's own columns on the locked row. Tags, the owner, the
    /// custom fields and the import metadata belong to other owners and are never
    /// reset here.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateRackType,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<RackTypeRecord>, AppError>;
    /// Atomic-authorization bulk insert: every concrete candidate and every
    /// actual manufacturer reference is decided before the first insert in the
    /// same transaction. A refusal rolls the whole batch back; an insert conflict
    /// keeps the existing per-item error contract.
    async fn bulk_create(
        &self,
        items: &[NewRackType],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<RackTypeRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxRackTypeRepository {
    pool: PgPool,
}

impl SqlxRackTypeRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Parse one `rack_type_columns!` row. The projection is shared by every
    /// caller and the float8 casts are load-bearing: NUMERIC does not decode
    /// into f64, so under the old `.ok()` reads weight was always None.
    fn parse_row(row: &PgRow) -> Result<RackTypeRecord, AppError> {
        Ok(RackTypeRecord {
            cooling_capability: col(row, "cooling_capability")?,
            cooling_capacity: col(row, "cooling_capacity")?,
            id: col(row, "id")?,
            external_id: col(row, "external_id")?,
            manufacturer_id: col(row, "manufacturer_id")?,
            model: col(row, "model")?,
            slug: col(row, "slug")?,
            form_factor: col(row, "form_factor")?,
            width: col(row, "width")?,
            u_height: col(row, "u_height")?,
            starting_unit: col(row, "starting_unit")?,
            desc_units: col(row, "desc_units")?,
            outer_width: col(row, "outer_width")?,
            outer_depth: col(row, "outer_depth")?,
            outer_height: col(row, "outer_height")?,
            outer_unit: col(row, "outer_unit")?,
            mounting_depth: col(row, "mounting_depth")?,
            weight: col(row, "weight")?,
            max_weight: col(row, "max_weight")?,
            weight_unit: col(row, "weight_unit")?,
            description: col(row, "description")?,
            owner_id: col(row, "owner_id")?,
            tags: col(row, "tags")?,
            custom_fields: col(row, "custom_field_data")?,
            piping_synced_at: col(row, "piping_synced_at")?,
        })
    }

    fn rack_type_definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(RACK_TYPE_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("Rack type content type is not registered".into()))
    }

    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        builder.push("EXISTS (SELECT 1 FROM dcim_racktype t WHERE t.id = rt.id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::rack_type_definition()?),
        );
        builder.push(")");
        Ok(())
    }

    /// The exact policy projection: `dcim.racktype` is a registered coarse
    /// public type, so its closed projection is the `object_type` discriminator
    /// and the registry declares no additional attribute keys. The locked
    /// original and the effective candidate project identically.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": RACK_TYPE_CONTENT_TYPE })
    }

    /// The one canonical rack-type write transaction. Isolation and the shared
    /// membership/graph locks match every other native Inventory writer, so the
    /// request decides against authority that is current when its row and
    /// reference locks are granted.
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

    /// Lock and existence-check one actual manufacturer reference, then decide
    /// `Read` on its canonical persisted projection. The lock keeps the target
    /// row alive until commit.
    async fn authorize_manufacturer_reference(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        manufacturer_id: Uuid,
    ) -> Result<(), AppError> {
        let exists: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM dcim_manufacturer WHERE id = $1 FOR SHARE")
                .bind(manufacturer_id)
                .fetch_optional(&mut **transaction)
                .await
                .map_err(crate::errors::classify_sqlx_error_owned)?;
        if exists.is_none() {
            return Err(AppError::Validation(
                "manufacturer_id reference does not exist".to_string(),
            ));
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Read,
                manufacturer_id,
                manufacturer_policy_projection(),
            )
            .await
    }

    async fn locked_original(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<RackTypeRecord>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(rack_type_columns!());
        query
            .push(" FROM dcim_racktype rt WHERE rt.id = ")
            .push_bind(id)
            .push(" FOR UPDATE");
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock rack_type: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<RackTypeRecord, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(rack_type_columns!());
        query
            .push(" FROM dcim_racktype rt WHERE rt.id = ")
            .push_bind(id);
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to reload rack_type: {}", e)))?
            .ok_or_else(|| AppError::NotFound("Rack type not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Push the hydrated manufacturer label. A manufacturer the caller may not
    /// read contributes no label while its structural `manufacturer_id` and the
    /// rack-type row stay visible; the rendered column is also the sort key. The
    /// predicate is rendered by the shared canonical visibility owner under its
    /// `t` alias, so the scoped manufacturer is a correlated `EXISTS`.
    fn push_manufacturer_label(
        builder: &mut QueryBuilder<Postgres>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let Some(predicate) = visibility else {
            builder.push("m.name AS manufacturer_name");
            return Ok(());
        };
        let definition = content_type::by_token(MANUFACTURER_CONTENT_TYPE).ok_or_else(|| {
            AppError::Internal("Manufacturer content type is not registered".into())
        })?;
        builder
            .push("CASE WHEN EXISTS (SELECT 1 FROM dcim_manufacturer t WHERE t.id = rt.manufacturer_id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(") THEN m.name ELSE NULL END AS manufacturer_name");
        Ok(())
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        filter: &RackTypeFilter,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "rt.external_id",
                "rt.model",
                "rt.slug",
                "rt.form_factor",
                "rt.description",
                "rt.tags",
            ],
            filter.search.as_deref(),
        );
        push_uuid_in(
            builder,
            &mut where_state,
            "rt.manufacturer_id",
            &filter.manufacturer_id,
        );
        push_string_in(
            builder,
            &mut where_state,
            "rt.form_factor",
            &filter.form_factor,
        );
        push_string_in(
            builder,
            &mut where_state,
            "rt.desc_units::text",
            &filter.desc_units,
        );
        push_string_in(
            builder,
            &mut where_state,
            "rt.outer_unit",
            &filter.outer_unit,
        );
        push_string_in(
            builder,
            &mut where_state,
            "rt.weight_unit",
            &filter.weight_unit,
        );
        if let Some(predicate) = visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }
}

impl RackTypeRepository for SqlxRackTypeRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<RackTypeRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(rack_type_columns!());
        builder
            .push(" FROM dcim_racktype rt WHERE rt.id = ")
            .push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load rack_type: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_hydrated(
        &self,
        filter: RackTypeFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        visibility: Option<&VisibilityPredicate>,
        manufacturer_visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<RackTypeListItem>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(rack_type_columns!());
        builder.push(", ");
        Self::push_manufacturer_label(&mut builder, manufacturer_visibility)?;
        builder.push(
            ", COUNT(*) OVER() AS total_count \
             FROM dcim_racktype rt \
             LEFT JOIN dcim_manufacturer m ON m.id = rt.manufacturer_id ",
        );
        Self::push_list_filters(&mut builder, &filter, visibility)?;
        push_order_by(
            &mut builder,
            RACK_TYPE_LIST_COLUMNS,
            filter.sort.as_ref(),
            "rt.model",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list rack_types: {}", e)))?;

        let total: i64 = match rows.first() {
            Some(row) => col(row, "total_count")?,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count =
                    QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_racktype rt");
                Self::push_list_filters(&mut count, &filter, visibility)?;
                count
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|e| AppError::Database(format!("Failed to count rack_types: {}", e)))?
            }
        };
        let items = rows
            .iter()
            .map(|row| {
                Ok(RackTypeListItem {
                    record: Self::parse_row(row)?,
                    manufacturer_name: col(row, "manufacturer_name")?,
                })
            })
            .collect::<Result<Vec<RackTypeListItem>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_type: &NewRackType,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<RackTypeRecord, AppError> {
        // A create candidate is the whole row, so its cooling state is already
        // the effective one.
        crate::inventory::domain::dcim::cooling::validate_rack_cooling(
            new_type.cooling_capability.as_deref(),
            new_type.cooling_capacity,
        )?;
        let mut transaction = self.begin_mutation().await?;
        // The attached manufacturer is an actual reference decision of this
        // candidate, so it is decided before any row exists.
        Self::authorize_manufacturer_reference(
            &mut transaction,
            authorize,
            new_type.manufacturer_id,
        )
        .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_type.id,
                Self::projection(),
            )
            .await?;
        let description = new_type.description.clone().unwrap_or_default();
        sqlx::query(
            r#"
            INSERT INTO dcim_racktype (
                id, custom_field_data, manufacturer_id, model, slug, form_factor,
                width, u_height, starting_unit, desc_units, outer_width, outer_depth,
                outer_height, outer_unit, mounting_depth, weight, max_weight,
                weight_unit, description, comments, rack_count, owner_id, tags, cooling_capability, cooling_capacity
            )
            VALUES (
                $1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13,
                $14, $15, $16, $17, $18, '', 0, $19, '{}', $20, $21
            )
            "#,
        )
        .bind(new_type.id)
        .bind(new_type.manufacturer_id)
        .bind(&new_type.model)
        .bind(&new_type.slug)
        .bind(&new_type.form_factor)
        .bind(new_type.width)
        .bind(new_type.u_height)
        .bind(new_type.starting_unit)
        .bind(new_type.desc_units)
        .bind(new_type.outer_width)
        .bind(new_type.outer_depth)
        .bind(new_type.outer_height)
        .bind(new_type.outer_unit.as_deref())
        .bind(new_type.mounting_depth)
        .bind(new_type.weight)
        .bind(new_type.max_weight)
        .bind(new_type.weight_unit.as_deref())
        .bind(&description)
        .bind(new_type.owner_id)
        .bind(&new_type.cooling_capability)
        .bind(new_type.cooling_capacity)
        .execute(&mut *transaction)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
        // The insert and its FK/trigger waits can outlive the first decision;
        // replay the attached reference and the stored row's authority.
        Self::authorize_manufacturer_reference(
            &mut transaction,
            authorize,
            new_type.manufacturer_id,
        )
        .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_type.id,
                Self::projection(),
            )
            .await?;
        let stored = Self::stored_row(&mut transaction, new_type.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateRackType,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<RackTypeRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(original) = Self::locked_original(&mut transaction, id).await? else {
            return Ok(None);
        };
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        // The patch and the stored row together are the effective cooling state,
        // so the codec validates that state under the row lock instead of the
        // stale payload-only copy the route parsed.
        let cooling_capability = changes
            .cooling_capability
            .clone()
            .unwrap_or_else(|| original.cooling_capability.clone());
        let cooling_capacity = changes
            .cooling_capacity
            .unwrap_or(original.cooling_capacity);
        crate::inventory::domain::dcim::cooling::validate_rack_cooling(
            cooling_capability.as_deref(),
            cooling_capacity,
        )?;

        let manufacturer_id = changes.manufacturer_id.unwrap_or(original.manufacturer_id);
        let model = changes
            .model
            .clone()
            .unwrap_or_else(|| original.model.clone());
        let slug = changes
            .slug
            .clone()
            .unwrap_or_else(|| original.slug.clone());
        let form_factor = changes
            .form_factor
            .clone()
            .unwrap_or_else(|| original.form_factor.clone());
        let width = changes.width.or(original.width);
        let u_height = changes.u_height.or(original.u_height);
        let starting_unit = changes.starting_unit.or(original.starting_unit);
        let desc_units = changes.desc_units.unwrap_or(original.desc_units);
        let outer_width = if changes.outer_width.is_some() {
            changes.outer_width
        } else {
            original.outer_width
        };
        let outer_depth = if changes.outer_depth.is_some() {
            changes.outer_depth
        } else {
            original.outer_depth
        };
        let outer_height = if changes.outer_height.is_some() {
            changes.outer_height
        } else {
            original.outer_height
        };
        let outer_unit = if changes.outer_unit.is_some() {
            changes.outer_unit.clone()
        } else {
            original.outer_unit.clone()
        };
        let mounting_depth = if changes.mounting_depth.is_some() {
            changes.mounting_depth
        } else {
            original.mounting_depth
        };
        let weight = if changes.weight.is_some() {
            changes.weight
        } else {
            original.weight
        };
        let max_weight = if changes.max_weight.is_some() {
            changes.max_weight
        } else {
            original.max_weight
        };
        let weight_unit = if changes.weight_unit.is_some() {
            changes.weight_unit.clone()
        } else {
            original.weight_unit.clone()
        };
        let description = if changes.description.is_some() {
            changes.description.clone()
        } else {
            original.description.clone()
        };

        // Only a newly attached manufacturer is an actual reference decision:
        // the stored value the payload does not change needs no new right.
        let attaches_manufacturer = manufacturer_id != original.manufacturer_id;
        if attaches_manufacturer {
            Self::authorize_manufacturer_reference(&mut transaction, authorize, manufacturer_id)
                .await?;
        }
        // The payload edits only its own columns. Tags, the owner, the custom
        // fields and the import metadata belong to other owners and are never
        // reset here.
        let result = sqlx::query(
            r#"
            UPDATE dcim_racktype
            SET manufacturer_id = $2, model = $3, slug = $4, form_factor = $5,
                width = $6, u_height = $7, starting_unit = $8, desc_units = $9,
                outer_width = $10, outer_depth = $11, outer_height = $12,
                outer_unit = $13, mounting_depth = $14, weight = $15,
                max_weight = $16, weight_unit = $17, description = $18,
                cooling_capability = CASE WHEN $19 THEN $20 ELSE cooling_capability END,
                cooling_capacity = CASE WHEN $21 THEN $22 ELSE cooling_capacity END
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(manufacturer_id)
        .bind(&model)
        .bind(&slug)
        .bind(&form_factor)
        .bind(width)
        .bind(u_height)
        .bind(starting_unit)
        .bind(desc_units)
        .bind(outer_width)
        .bind(outer_depth)
        .bind(outer_height)
        .bind(outer_unit.as_deref())
        .bind(mounting_depth)
        .bind(weight)
        .bind(max_weight)
        .bind(weight_unit.as_deref())
        .bind(description.clone().unwrap_or_default())
        .bind(changes.cooling_capability.is_some())
        .bind(cooling_capability.as_deref())
        .bind(changes.cooling_capacity.is_some())
        .bind(cooling_capacity)
        .execute(&mut *transaction)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Rack type not found".to_string()));
        }
        // Replay the effective row and any attached reference immediately before
        // commit; the update may have waited on a trigger or row lock.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        if attaches_manufacturer {
            Self::authorize_manufacturer_reference(&mut transaction, authorize, manufacturer_id)
                .await?;
        }
        let stored = Self::stored_row(&mut transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn bulk_create(
        &self,
        items: &[NewRackType],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<RackTypeRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        super::super::bulk_insert::prepare(&mut transaction).await?;
        // Every concrete candidate and every actual manufacturer reference is
        // decided in this transaction before the first insert. A refusal aborts
        // the batch; insert conflicts keep the per-item error contract.
        for item in items {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    item.id,
                    Self::projection(),
                )
                .await?;
            Self::authorize_manufacturer_reference(
                &mut transaction,
                authorize,
                item.manufacturer_id,
            )
            .await?;
        }
        let result = super::super::bulk_insert::execute_in_transaction(
            &mut transaction,
            items,
            |connection, item| {
                Box::pin(async move {
                    // A cooling state outside the codec stays a per-item error,
                    // as before: the sibling candidates are still attempted.
                    crate::inventory::domain::dcim::cooling::validate_rack_cooling(
                        item.cooling_capability.as_deref(),
                        item.cooling_capacity,
                    )
                    .map_err(|error| error.to_string())?;
                    let description = item.description.clone().unwrap_or_default();
                    sqlx::query(
                        r#"
                INSERT INTO dcim_racktype (
                    id, custom_field_data, manufacturer_id, model, slug, form_factor,
                    width, u_height, starting_unit, desc_units, outer_width, outer_depth,
                    outer_height, outer_unit, mounting_depth, weight, max_weight,
                    weight_unit, description, comments, rack_count, owner_id, tags, cooling_capability, cooling_capacity
                )
                VALUES (
                    $1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13,
                    $14, $15, $16, $17, $18, '', 0, $19, '{}', $20, $21
                )
                "#,
                    )
                    .bind(item.id)
                    .bind(item.manufacturer_id)
                    .bind(&item.model)
                    .bind(&item.slug)
                    .bind(&item.form_factor)
                    .bind(item.width)
                    .bind(item.u_height)
                    .bind(item.starting_unit)
                    .bind(item.desc_units)
                    .bind(item.outer_width)
                    .bind(item.outer_depth)
                    .bind(item.outer_height)
                    .bind(item.outer_unit.as_deref())
                    .bind(item.mounting_depth)
                    .bind(item.weight)
                    .bind(item.max_weight)
                    .bind(item.weight_unit.as_deref())
                    .bind(&description)
                    .bind(item.owner_id)
                    .bind(&item.cooling_capability)
                    .bind(item.cooling_capacity)
                    .execute(connection)
                    .await
                    .map_err(|error| {
                        format!("Failed to insert rack_type '{}': {error}", item.model)
                    })?;

                    Ok(RackTypeRecord {
                        cooling_capability: item.cooling_capability.clone(),
                        cooling_capacity: item.cooling_capacity,
                        id: item.id,
                        external_id: None,
                        manufacturer_id: item.manufacturer_id,
                        model: item.model.clone(),
                        slug: item.slug.clone(),
                        form_factor: item.form_factor.clone(),
                        width: Some(item.width),
                        u_height: Some(item.u_height),
                        starting_unit: Some(item.starting_unit),
                        desc_units: item.desc_units,
                        outer_width: item.outer_width,
                        outer_depth: item.outer_depth,
                        outer_height: item.outer_height,
                        outer_unit: item.outer_unit.clone(),
                        mounting_depth: item.mounting_depth,
                        weight: item.weight,
                        max_weight: item.max_weight,
                        weight_unit: item.weight_unit.clone(),
                        description: Some(description),
                        owner_id: item.owner_id,
                        tags: Vec::new(),
                        custom_fields: None,
                        piping_synced_at: None,
                    })
                })
            },
        )
        .await?;
        // Replay every decision of the candidates this transaction will commit:
        // a candidate rejected by its own savepoint inserted nothing.
        let created_ids: HashSet<Uuid> = result.created.iter().map(|record| record.id).collect();
        for item in items {
            if !created_ids.contains(&item.id) {
                continue;
            }
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    item.id,
                    Self::projection(),
                )
                .await?;
            Self::authorize_manufacturer_reference(
                &mut transaction,
                authorize,
                item.manufacturer_id,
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
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        // The DELETE contract reports a missing row instead of answering 204 for
        // an object that does not exist, so no decision is taken on nothing.
        if Self::locked_original(&mut transaction, id).await?.is_none() {
            return Err(AppError::NotFound("Rack type not found".to_string()));
        }
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_racktype",
            id,
        )
        .await?;
        // The guard scans and locks referencing rows after the first decision;
        // re-authorize the same identity immediately before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
