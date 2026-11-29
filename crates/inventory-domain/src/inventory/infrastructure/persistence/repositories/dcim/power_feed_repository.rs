//! Power feed repository — typed read scope and transaction-bound writers over
//! `dcim_powerfeed`.
//!
//! `dcim.powerfeed` is a registered coarse public type: its closed projection is
//! the row identity plus the `object_type` discriminator, so no typed facet is
//! invented here. The response exposes no Power Panel, Rack or Tenant name, so
//! this repository resolves no label and claims no connection-target ceiling for
//! those references: each is a coarse Inventory `Read` on the persisted row.
//!
//! The public payload is a full replacement. Create and update write every
//! payload column; an omitted optional value takes the endpoint's existing
//! default. The stored `custom_field_data` and `tags` of another owner survive
//! untouched.

use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::closed_reference_projection;
use crate::inventory::domain::PowerFeed;
use crate::inventory::domain::content_type;
use crate::shared::list_query::{
    FilterKind, ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_string_in,
    push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a power-feed row.
pub const POWER_FEED_CONTENT_TYPE: &str = "dcim.powerfeed";

/// The Power Panel every power feed is attached to. It is the feed's ground
/// reference, so a create or a changed `power_panel_id` always decides it.
const POWER_FEED_POWER_PANEL_CONTENT_TYPE: &str = "dcim.powerpanel";

/// The optional Rack a power feed is attached to.
const POWER_FEED_RACK_CONTENT_TYPE: &str = "dcim.rack";

/// The optional Tenant a power feed belongs to.
const POWER_FEED_TENANT_CONTENT_TYPE: &str = "tenancy.tenant";

/// The row predicate of `dcim.powerfeed`. The class is a registered coarse public
/// type with empty declared keys, so a stored constraint naming another facet is
/// unrepresentable here and compiles to "no row", never to an invented column.
const POWER_FEED_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "pf.id",
    object_type: "'dcim.powerfeed'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn power_feed_policy_attributes() -> Value {
    json!({"object_type": POWER_FEED_CONTENT_TYPE})
}

pub const POWER_FEED_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "pf.name", "inventory.powerFeeds.columns.name"),
    ListColumn::enum_filter(
        "status",
        "pf.status",
        "pf.status",
        "inventory.powerFeeds.columns.status",
    ),
    ListColumn::enum_filter(
        "type",
        "pf.type",
        "pf.type",
        "inventory.powerFeeds.columns.type",
    ),
    ListColumn::enum_filter(
        "supply",
        "pf.supply",
        "pf.supply",
        "inventory.powerFeeds.columns.supply",
    ),
    ListColumn::enum_filter(
        "phase",
        "pf.phase",
        "pf.phase",
        "inventory.powerFeeds.columns.phase",
    ),
    ListColumn::sortable(
        "voltage",
        "pf.voltage",
        "inventory.powerFeeds.columns.voltage",
    ),
    ListColumn::sortable(
        "amperage",
        "pf.amperage",
        "inventory.powerFeeds.columns.amperage",
    ),
    ListColumn::sortable(
        "max_utilization",
        "pf.max_utilization",
        "inventory.powerFeeds.columns.maxUtilization",
    ),
    ListColumn::sortable(
        "available_power",
        "pf.available_power",
        "inventory.powerFeeds.columns.availablePower",
    ),
    ListColumn::fk_filter(
        "power_panel_id",
        "pf.power_panel_id",
        "power_panel_id",
        "pf.power_panel_id",
        "powerPanels",
        "inventory.powerFeeds.columns.powerPanel",
    ),
    ListColumn::fk_filter(
        "rack_id",
        "pf.rack_id",
        "rack_id",
        "pf.rack_id",
        "racks",
        "inventory.powerFeeds.columns.rack",
    ),
    ListColumn::enum_filter(
        "mark_connected",
        "pf.mark_connected",
        "pf.mark_connected::text",
        "inventory.powerFeeds.columns.markConnected",
    ),
    ListColumn::sortable(
        "description",
        "pf.description",
        "inventory.powerFeeds.columns.description",
    ),
    ListColumn::sortable(
        "comments",
        "pf.comments",
        "inventory.powerFeeds.columns.comments",
    ),
    ListColumn::fk_filter(
        "tenant_id",
        "pf.tenant_id",
        "tenant_id",
        "pf.tenant_id",
        "tenants",
        "inventory.powerFeeds.columns.tenant",
    ),
];

/// Selection, paging and ordering of one power-feed page.
#[derive(Debug, Clone, Default)]
pub struct PowerFeedFilter {
    pub search: Option<String>,
    pub status: Vec<String>,
    pub r#type: Vec<String>,
    pub supply: Vec<String>,
    pub phase: Vec<String>,
    pub power_panel_id: Vec<Uuid>,
    pub rack_id: Vec<Uuid>,
    pub mark_connected: Vec<String>,
    pub tenant_id: Vec<Uuid>,
    pub sort: Option<SortSpec>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row.
    pub visibility: Option<VisibilityPredicate>,
}

impl PowerFeedFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some()
            || self.search.is_some()
            || !self.status.is_empty()
            || !self.r#type.is_empty()
            || !self.supply.is_empty()
            || !self.phase.is_empty()
            || !self.power_panel_id.is_empty()
            || !self.rack_id.is_empty()
            || !self.mark_connected.is_empty()
            || !self.tenant_id.is_empty()
    }
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait PowerFeedRepository: Send + Sync {
    /// The one power-feed detail read: the caller's typed Inventory row predicate
    /// decides the row.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<PowerFeed>, AppError>;
    async fn list(
        &self,
        filter: PowerFeedFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<PowerFeed>, i64), AppError>;
    /// Insert one feed, decided by the canonical authorizer on the candidate row
    /// and on the Power Panel, Rack and Tenant it attaches. Each call owns its
    /// transaction, so a per-item bulk loop keeps the partial-success contract.
    async fn create(
        &self,
        item: &PowerFeed,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<PowerFeed, AppError>;
    /// Replace every payload column of the locked row from `item`; `item.id`
    /// names the row. `None` means the row does not exist.
    async fn update(
        &self,
        item: &PowerFeed,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<PowerFeed>, AppError>;
    /// Delete the requested row. `false` means the row did not exist.
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<bool, AppError>;
}

/// The one row projection shared by the list candidate set, the detail read and
/// the writer's stored echo.
const POWER_FEED_SELECT_HEAD: &str = r#"
            SELECT pf.id,
                   pf.name,
                   pf.status,
                   pf.type,
                   pf.supply,
                   pf.phase,
                   pf.voltage,
                   pf.amperage,
                   pf.max_utilization,
                   pf.available_power,
                   pf.power_panel_id,
                   pf.rack_id,
                   pf.mark_connected,
                   pf.description,
                   pf.comments,
                   pf.tenant_id,
                   pf.custom_field_data
            "#;

const POWER_FEED_SELECT_FROM: &str = r#"
            FROM dcim_powerfeed pf
            "#;

/// Authorize one persisted reference row for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator.
async fn authorize_power_feed_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &'static str,
    field: &str,
    id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token(token)
        .ok_or_else(|| AppError::Internal(format!("unregistered power-feed reference {token}")))?;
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
pub struct SqlxPowerFeedRepository {
    pool: PgPool,
}

impl SqlxPowerFeedRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. A power feed stores but never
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
        builder.push(POWER_FEED_SELECT_HEAD);
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count\n            ");
        }
        builder.push(POWER_FEED_SELECT_FROM);
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<PowerFeed>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE pf.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &POWER_FEED_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load dcim_powerfeed: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the update/delete decisions are made on. The locked
    /// preimage is the only authority for whether a reference actually changed.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<PowerFeed>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT pf.id,
                   pf.name,
                   pf.status,
                   pf.type,
                   pf.supply,
                   pf.phase,
                   pf.voltage,
                   pf.amperage,
                   pf.max_utilization,
                   pf.available_power,
                   pf.power_panel_id,
                   pf.rack_id,
                   pf.mark_connected,
                   pf.description,
                   pf.comments,
                   pf.tenant_id,
                   pf.custom_field_data
            FROM dcim_powerfeed pf
            WHERE pf.id = $1
            FOR UPDATE OF pf
            "#,
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock dcim_powerfeed: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction. No preflight
    /// scope is restated: the mutation decision is the writer's authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<PowerFeed>, AppError> {
        Self::load(transaction.as_mut(), id, None).await
    }

    async fn insert_row(connection: &mut PgConnection, item: &PowerFeed) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO dcim_powerfeed (
                id, custom_field_data, name, status, type, supply, phase, voltage, amperage,
                max_utilization, available_power, power_panel_id, rack_id, mark_connected,
                description, comments, tenant_id
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
            "#,
        )
        .bind(item.id)
        .bind(&item.name)
        .bind(&item.status)
        .bind(&item.r#type)
        .bind(&item.supply)
        .bind(&item.phase)
        .bind(item.voltage)
        .bind(item.amperage)
        .bind(item.max_utilization)
        .bind(item.available_power)
        .bind(item.power_panel_id)
        .bind(item.rack_id)
        .bind(item.mark_connected)
        .bind(&item.description)
        .bind(&item.comments)
        .bind(item.tenant_id)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create dcim_powerfeed: {}", e)))?;
        Ok(())
    }

    /// The reference decisions of one write. The required Power Panel is decided
    /// on every create and only when the payload moves it; the optional Rack and
    /// Tenant follow the same rule against the locked preimage, so an update that
    /// keeps a reference needs no second `Read` of it.
    async fn authorize_changed_references(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        original: Option<&PowerFeed>,
        item: &PowerFeed,
    ) -> Result<(), AppError> {
        if original.is_none_or(|row| row.power_panel_id != item.power_panel_id) {
            authorize_power_feed_reference(
                transaction,
                authorize,
                POWER_FEED_POWER_PANEL_CONTENT_TYPE,
                "power_panel_id",
                item.power_panel_id,
            )
            .await?;
        }
        if let Some(rack_id) = item.rack_id
            && original.and_then(|row| row.rack_id) != Some(rack_id)
        {
            authorize_power_feed_reference(
                transaction,
                authorize,
                POWER_FEED_RACK_CONTENT_TYPE,
                "rack_id",
                rack_id,
            )
            .await?;
        }
        if let Some(tenant_id) = item.tenant_id
            && original.and_then(|row| row.tenant_id) != Some(tenant_id)
        {
            authorize_power_feed_reference(
                transaction,
                authorize,
                POWER_FEED_TENANT_CONTENT_TYPE,
                "tenant_id",
                tenant_id,
            )
            .await?;
        }
        Ok(())
    }

    /// One create unit: candidate decision, the insert, the replay and the stored
    /// echo on the caller's own transaction.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        item: &PowerFeed,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<PowerFeed, AppError> {
        // The object decision precedes the references, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                power_feed_policy_attributes(),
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
                power_feed_policy_attributes(),
            )
            .await?;
        Self::authorize_changed_references(transaction, authorize, None, item).await?;

        Self::stored_row(transaction, item.id)
            .await?
            .ok_or_else(|| AppError::Database("Created power feed disappeared".to_string()))
    }

    fn parse_row(row: &PgRow) -> Result<PowerFeed, AppError> {
        Ok(PowerFeed {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerfeed id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerfeed name: {}", e))
            })?,
            status: row.try_get("status").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerfeed status: {}", e))
            })?,
            r#type: row.try_get("type").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerfeed type: {}", e))
            })?,
            supply: row.try_get("supply").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerfeed supply: {}", e))
            })?,
            phase: row.try_get("phase").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerfeed phase: {}", e))
            })?,
            voltage: row.try_get("voltage").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerfeed voltage: {}", e))
            })?,
            amperage: row.try_get("amperage").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerfeed amperage: {}", e))
            })?,
            max_utilization: row.try_get("max_utilization").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_powerfeed max_utilization: {}",
                    e
                ))
            })?,
            available_power: row.try_get("available_power").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_powerfeed available_power: {}",
                    e
                ))
            })?,
            power_panel_id: row.try_get("power_panel_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_powerfeed power_panel_id: {}",
                    e
                ))
            })?,
            rack_id: row.try_get("rack_id").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerfeed rack_id: {}", e))
            })?,
            mark_connected: row.try_get("mark_connected").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_powerfeed mark_connected: {}",
                    e
                ))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerfeed description: {}", e))
            })?,
            comments: row.try_get("comments").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerfeed comments: {}", e))
            })?,
            tenant_id: row.try_get("tenant_id").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerfeed tenant_id: {}", e))
            })?,
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
        })
    }

    fn filter_sql(param: &str, kind: FilterKind) -> Option<&'static str> {
        POWER_FEED_COLUMNS.iter().find_map(|column| {
            let filter = column.filter?;
            (filter.param == param && filter.kind == kind).then_some(filter.sql)
        })
    }

    fn push_list_filters(builder: &mut QueryBuilder<Postgres>, filter: &PowerFeedFilter) {
        if !filter.has_row_filter() {
            return;
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &POWER_FEED_VISIBILITY_COLUMNS);
        }
        if let Some(sql) = Self::filter_sql("status", FilterKind::String) {
            push_string_in(builder, &mut where_state, sql, &filter.status);
        }
        if let Some(sql) = Self::filter_sql("type", FilterKind::String) {
            push_string_in(builder, &mut where_state, sql, &filter.r#type);
        }
        if let Some(sql) = Self::filter_sql("supply", FilterKind::String) {
            push_string_in(builder, &mut where_state, sql, &filter.supply);
        }
        if let Some(sql) = Self::filter_sql("phase", FilterKind::String) {
            push_string_in(builder, &mut where_state, sql, &filter.phase);
        }
        if let Some(sql) = Self::filter_sql("power_panel_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.power_panel_id);
        }
        if let Some(sql) = Self::filter_sql("rack_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.rack_id);
        }
        if let Some(sql) = Self::filter_sql("mark_connected", FilterKind::String) {
            push_string_in(builder, &mut where_state, sql, &filter.mark_connected);
        }
        if let Some(sql) = Self::filter_sql("tenant_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.tenant_id);
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "pf.name",
                "pf.status",
                "pf.type",
                "pf.supply",
                "pf.phase",
                "pf.description",
                "pf.comments",
            ],
            filter.search.as_deref(),
        );
    }

    async fn count_filtered(&self, filter: &PowerFeedFilter) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_powerfeed pf");
        Self::push_list_filters(&mut builder, filter);
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count dcim_powerfeeds: {}", e)))
    }
}

impl PowerFeedRepository for SqlxPowerFeedRepository {
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<PowerFeed>, AppError> {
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
        filter: PowerFeedFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<PowerFeed>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, true);
        Self::push_list_filters(&mut builder, &filter);
        push_order_by(
            &mut builder,
            POWER_FEED_COLUMNS,
            filter.sort.as_ref(),
            "pf.name",
        );
        builder.push(", pf.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows =
            builder.build().fetch_all(&self.pool).await.map_err(|e| {
                AppError::Database(format!("Failed to list dcim_powerfeeds: {}", e))
            })?;

        let total = rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| {
                AppError::Database(format!("Failed to read dcim_powerfeed total_count: {}", e))
            })?;
        let total = match total {
            Some(total) => total,
            None => self.count_filtered(&filter).await?,
        };

        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<PowerFeed>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        item: &PowerFeed,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<PowerFeed, AppError> {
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
        item: &PowerFeed,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<PowerFeed>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, item.id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row. Update needs its own
        // action only: a reference the payload keeps unchanged is not decided
        // again below.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                item.id,
                power_feed_policy_attributes(),
            )
            .await?;
        Self::authorize_changed_references(&mut transaction, authorize, Some(&existing), item)
            .await?;

        sqlx::query(
            r#"
            UPDATE dcim_powerfeed
            SET name = $2, status = $3, type = $4, supply = $5, phase = $6, voltage = $7,
                amperage = $8, max_utilization = $9, available_power = $10, power_panel_id = $11,
                rack_id = $12, mark_connected = $13, description = $14, comments = $15,
                tenant_id = $16
            WHERE id = $1
            "#,
        )
        .bind(item.id)
        .bind(&item.name)
        .bind(&item.status)
        .bind(&item.r#type)
        .bind(&item.supply)
        .bind(&item.phase)
        .bind(item.voltage)
        .bind(item.amperage)
        .bind(item.max_utilization)
        .bind(item.available_power)
        .bind(item.power_panel_id)
        .bind(item.rack_id)
        .bind(item.mark_connected)
        .bind(&item.description)
        .bind(&item.comments)
        .bind(item.tenant_id)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update dcim_powerfeed: {}", e)))?;

        // Replay immediately before commit; the write may have waited on a row
        // lock after the first decisions.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                item.id,
                power_feed_policy_attributes(),
            )
            .await?;
        // A reference that differed from the locked preimage was decided before
        // the UPDATE. A later wait can outlive that grant, so the same changed
        // Power Panel, Rack and Tenant are rechecked on this transaction; an
        // unchanged reference takes no second Read.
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
                power_feed_policy_attributes(),
            )
            .await?;
        let present = Self::lock_preimage(&mut transaction, id).await?.is_some();
        if present {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                "dcim_powerfeed",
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
                power_feed_policy_attributes(),
            )
            .await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(present)
    }
}
