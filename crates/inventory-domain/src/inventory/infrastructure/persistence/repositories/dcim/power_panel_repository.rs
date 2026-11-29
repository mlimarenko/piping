//! Power panel repository — typed read scope and transaction-bound writers over
//! `dcim_powerpanel`.
//!
//! `dcim.powerpanel` is a registered coarse public type: its closed projection is
//! the row identity plus the `object_type` discriminator, so no typed facet is
//! invented here. The response exposes no Site or Location name, so this
//! repository resolves no label and claims no connection-target ceiling for the
//! site/location references: each is a coarse Inventory `Read` on the persisted
//! row.
//!
//! The public payload is a full replacement. Create and update write `name`,
//! `site_id`, `location_id`, `description` and `comments`; the stored
//! `custom_field_data` and `tags` of another owner survive untouched.

use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::closed_reference_projection;
use crate::inventory::domain::PowerPanel;
use crate::inventory::domain::content_type;
use crate::shared::list_query::{
    FilterKind, ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a power-panel row.
pub const POWER_PANEL_CONTENT_TYPE: &str = "dcim.powerpanel";

/// The Site every power panel belongs to.
const POWER_PANEL_SITE_CONTENT_TYPE: &str = "dcim.site";

/// The optional Location a power panel sits in.
const POWER_PANEL_LOCATION_CONTENT_TYPE: &str = "dcim.location";

/// The row predicate of `dcim.powerpanel`. The class is a registered coarse
/// public type with empty declared keys, so a stored constraint naming another
/// facet is unrepresentable here and compiles to "no row", never to an invented
/// column.
const POWER_PANEL_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "pp.id",
    object_type: "'dcim.powerpanel'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn power_panel_policy_attributes() -> Value {
    json!({"object_type": POWER_PANEL_CONTENT_TYPE})
}

pub const POWER_PANEL_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "pp.name", "inventory.powerPanels.columns.name"),
    ListColumn::fk_filter(
        "site_id",
        "pp.site_id",
        "site_id",
        "pp.site_id",
        "sites",
        "inventory.powerPanels.columns.site",
    ),
    ListColumn::fk_filter(
        "location_id",
        "pp.location_id",
        "location_id",
        "pp.location_id",
        "locations",
        "inventory.powerPanels.columns.location",
    ),
    ListColumn::sortable(
        "description",
        "pp.description",
        "inventory.powerPanels.columns.description",
    ),
    ListColumn::sortable(
        "comments",
        "pp.comments",
        "inventory.powerPanels.columns.comments",
    ),
];

/// Selection, paging and ordering of one power-panel page.
#[derive(Debug, Clone, Default)]
pub struct PowerPanelFilter {
    pub search: Option<String>,
    pub site_id: Vec<Uuid>,
    pub location_id: Vec<Uuid>,
    pub sort: Option<SortSpec>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row.
    pub visibility: Option<VisibilityPredicate>,
}

impl PowerPanelFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some()
            || self.search.is_some()
            || !self.site_id.is_empty()
            || !self.location_id.is_empty()
    }
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait PowerPanelRepository: Send + Sync {
    /// The one power-panel detail read: the caller's typed Inventory row
    /// predicate decides the row.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<PowerPanel>, AppError>;
    async fn list(
        &self,
        filter: PowerPanelFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<PowerPanel>, i64), AppError>;
    /// Insert one panel, decided by the canonical authorizer on the candidate row
    /// and on the Site and Location it attaches. Each call owns its transaction,
    /// so a per-item bulk loop keeps the partial-success contract.
    async fn create(
        &self,
        item: &PowerPanel,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<PowerPanel, AppError>;
    /// Replace every payload column of the locked row from `item`; `item.id`
    /// names the row. `None` means the row does not exist.
    async fn update(
        &self,
        item: &PowerPanel,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<PowerPanel>, AppError>;
    /// Delete the requested row. `false` means the row did not exist.
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<bool, AppError>;
}

/// The one row projection shared by the list candidate set, the detail read and
/// the writer's stored echo.
const POWER_PANEL_SELECT_HEAD: &str = r#"
            SELECT pp.id,
                   pp.name,
                   pp.site_id,
                   pp.location_id,
                   pp.description,
                   pp.comments,
                   pp.custom_field_data
            "#;

const POWER_PANEL_SELECT_FROM: &str = r#"
            FROM dcim_powerpanel pp
            "#;

/// Authorize one persisted reference row for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator.
async fn authorize_power_panel_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &'static str,
    field: &str,
    id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token(token)
        .ok_or_else(|| AppError::Internal(format!("unregistered power-panel reference {token}")))?;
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
pub struct SqlxPowerPanelRepository {
    pool: PgPool,
}

impl SqlxPowerPanelRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. A power panel stores but never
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
        builder.push(POWER_PANEL_SELECT_HEAD);
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count\n            ");
        }
        builder.push(POWER_PANEL_SELECT_FROM);
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<PowerPanel>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE pp.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &POWER_PANEL_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load dcim_powerpanel: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the update/delete decisions are made on.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<PowerPanel>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT pp.id,
                   pp.name,
                   pp.site_id,
                   pp.location_id,
                   pp.description,
                   pp.comments,
                   pp.custom_field_data
            FROM dcim_powerpanel pp
            WHERE pp.id = $1
            FOR UPDATE OF pp
            "#,
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock dcim_powerpanel: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction. No preflight
    /// scope is restated: the mutation decision is the writer's authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<PowerPanel>, AppError> {
        Self::load(transaction.as_mut(), id, None).await
    }

    async fn insert_row(connection: &mut PgConnection, item: &PowerPanel) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO dcim_powerpanel (
                id, custom_field_data, name, site_id, location_id, description, comments
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6)
            "#,
        )
        .bind(item.id)
        .bind(&item.name)
        .bind(item.site_id)
        .bind(item.location_id)
        .bind(&item.description)
        .bind(&item.comments)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create dcim_powerpanel: {}", e)))?;
        Ok(())
    }

    /// The candidate decision of one write: the object identity and the Site and
    /// Location the candidate attaches. A reference equal to the locked preimage
    /// value is not decided again, so a metadata-only update needs no new right.
    async fn authorize_changed_references(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        original: Option<&PowerPanel>,
        item: &PowerPanel,
    ) -> Result<(), AppError> {
        if original.is_none_or(|row| row.site_id != item.site_id) {
            authorize_power_panel_reference(
                transaction,
                authorize,
                POWER_PANEL_SITE_CONTENT_TYPE,
                "site_id",
                item.site_id,
            )
            .await?;
        }
        if let Some(location_id) = item.location_id
            && original.and_then(|row| row.location_id) != Some(location_id)
        {
            authorize_power_panel_reference(
                transaction,
                authorize,
                POWER_PANEL_LOCATION_CONTENT_TYPE,
                "location_id",
                location_id,
            )
            .await?;
        }
        Ok(())
    }

    /// One create unit: candidate decision, the insert, the replay and the stored
    /// echo on the caller's own transaction.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        item: &PowerPanel,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<PowerPanel, AppError> {
        // The object decision precedes the references, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                power_panel_policy_attributes(),
            )
            .await?;
        Self::authorize_changed_references(transaction, authorize, None, item).await?;

        Self::insert_row(transaction.as_mut(), item).await?;

        // The insert and its FK waits can outlive the first decisions; replay the
        // stored identity and the attached references before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                power_panel_policy_attributes(),
            )
            .await?;
        Self::authorize_changed_references(transaction, authorize, None, item).await?;

        Self::stored_row(transaction, item.id)
            .await?
            .ok_or_else(|| AppError::Database("Created power panel disappeared".to_string()))
    }

    fn parse_row(row: &PgRow) -> Result<PowerPanel, AppError> {
        Ok(PowerPanel {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerpanel id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerpanel name: {}", e))
            })?,
            site_id: row.try_get("site_id").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerpanel site_id: {}", e))
            })?,
            location_id: row.try_get("location_id").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerpanel location_id: {}", e))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerpanel description: {}", e))
            })?,
            comments: row.try_get("comments").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerpanel comments: {}", e))
            })?,
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
        })
    }

    fn filter_sql(param: &str, kind: FilterKind) -> Option<&'static str> {
        POWER_PANEL_COLUMNS.iter().find_map(|column| {
            let filter = column.filter?;
            (filter.param == param && filter.kind == kind).then_some(filter.sql)
        })
    }

    fn push_list_filters(builder: &mut QueryBuilder<Postgres>, filter: &PowerPanelFilter) {
        if !filter.has_row_filter() {
            return;
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &POWER_PANEL_VISIBILITY_COLUMNS);
        }
        if let Some(sql) = Self::filter_sql("site_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.site_id);
        }
        if let Some(sql) = Self::filter_sql("location_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.location_id);
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &["pp.name", "pp.description", "pp.comments"],
            filter.search.as_deref(),
        );
    }

    async fn count_filtered(&self, filter: &PowerPanelFilter) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_powerpanel pp");
        Self::push_list_filters(&mut builder, filter);
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count dcim_powerpanels: {}", e)))
    }
}

impl PowerPanelRepository for SqlxPowerPanelRepository {
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<PowerPanel>, AppError> {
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
        filter: PowerPanelFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<PowerPanel>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, true);
        Self::push_list_filters(&mut builder, &filter);
        push_order_by(
            &mut builder,
            POWER_PANEL_COLUMNS,
            filter.sort.as_ref(),
            "pp.name",
        );
        builder.push(", pp.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows =
            builder.build().fetch_all(&self.pool).await.map_err(|e| {
                AppError::Database(format!("Failed to list dcim_powerpanels: {}", e))
            })?;

        let total = rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerpanel total_count: {}", e))
            })?;
        let total = match total {
            Some(total) => total,
            None => self.count_filtered(&filter).await?,
        };

        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<PowerPanel>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        item: &PowerPanel,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<PowerPanel, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record = Self::create_in_transaction(&mut transaction, item, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        item: &PowerPanel,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<PowerPanel>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, item.id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row. Update needs its own
        // action only: the payload carries no authorable reference that was not
        // already decided as a changed one below.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                item.id,
                power_panel_policy_attributes(),
            )
            .await?;
        Self::authorize_changed_references(&mut transaction, authorize, Some(&existing), item)
            .await?;

        sqlx::query(
            r#"
            UPDATE dcim_powerpanel
            SET name = $2, site_id = $3, location_id = $4, description = $5, comments = $6
            WHERE id = $1
            "#,
        )
        .bind(item.id)
        .bind(&item.name)
        .bind(item.site_id)
        .bind(item.location_id)
        .bind(&item.description)
        .bind(&item.comments)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update dcim_powerpanel: {}", e)))?;

        // Replay immediately before commit; the write may have waited on a row
        // lock after the first decisions.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                item.id,
                power_panel_policy_attributes(),
            )
            .await?;
        // A reference that differed from the locked preimage was decided before
        // the UPDATE. A later wait can outlive that grant, so the same changed
        // Site and Location are rechecked on this transaction; an unchanged
        // reference takes no second Read.
        Self::authorize_changed_references(&mut transaction, authorize, Some(&existing), item)
            .await?;

        let record = Self::stored_row(&mut transaction, item.id).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<bool, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // Delete authority is decided on the requested identity inside the write
        // transaction, before the shared guard scans the graph.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                power_panel_policy_attributes(),
            )
            .await?;
        let present = Self::lock_preimage(&mut transaction, id).await?.is_some();
        if present {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                "dcim_powerpanel",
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
                power_panel_policy_attributes(),
            )
            .await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(present)
    }
}
