//! Rack-reservation repository — typed read scope and transaction-bound writers
//! over `dcim_rackreservation`.
//!
//! `dcim.rackreservation` is a registered coarse public type: its closed
//! projection is the row identity plus the `object_type` discriminator, so no
//! typed facet is invented here.
//!
//! References:
//!
//! - `rack_id` → `dcim.rack` (required) and `tenant_id` → `tenancy.tenant`
//!   (optional) are locked `FOR SHARE` and decided with `Action::Read` through
//!   the registry's closed projection.
//! - `user_id` is a ground special reference. It points at an `identity_user`
//!   row, carries no foreign key and has no registered content type, so no
//!   `users.user` token is invented here, the content-type registry and the
//!   authorizer stay unchanged, and no inventory read predicate is compiled for
//!   it. The writer locks the identity row `FOR SHARE` by id and a missing row is
//!   a validation error. The reply's `user_name` is rendered from that locked
//!   row as `COALESCE(NULLIF(username, ''), email)` by the stored echo on the
//!   writer transaction, and the read path `LEFT JOIN`s the identity row so a
//!   policy-hidden reservation cannot disappear for an unrelated reason and an
//!   orphan `user_id` still yields the reservation with a NULL `user_name`.

use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::closed_reference_projection;
use crate::inventory::domain::RackReservation;
use crate::inventory::domain::content_type;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, filter_column, push_order_by, push_search_ilike,
    push_string_in, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a rack-reservation row.
pub const RACK_RESERVATION_CONTENT_TYPE: &str = "dcim.rackreservation";

/// The Rack every reservation is placed in: a required Inventory reference.
const RACK_RESERVATION_RACK_CONTENT_TYPE: &str = "dcim.rack";

/// The optional Tenant a reservation belongs to: an optional Inventory reference.
const RACK_RESERVATION_TENANT_CONTENT_TYPE: &str = "tenancy.tenant";

/// The row predicate of `dcim.rackreservation`. The class is a registered coarse
/// public type with empty declared keys, so a stored constraint naming another
/// facet is unrepresentable here and compiles to "no row", never to an invented
/// column.
const RACK_RESERVATION_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "rr.id",
    object_type: "'dcim.rackreservation'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn rack_reservation_policy_attributes() -> Value {
    json!({"object_type": RACK_RESERVATION_CONTENT_TYPE})
}

pub const RACK_RESERVATION_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "units",
        "rr.units",
        "inventory.rackReservations.columns.units",
    ),
    ListColumn::fk_filter(
        "rack_id",
        "rr.rack_id",
        "rack_id",
        "rr.rack_id",
        "racks",
        "inventory.rackReservations.columns.rack",
    ),
    ListColumn::fk_filter(
        "user_id",
        "rr.user_id",
        "user_id",
        "rr.user_id",
        "users",
        "inventory.rackReservations.columns.user",
    ),
    ListColumn::enum_filter(
        "status",
        "rr.status",
        "rr.status",
        "inventory.rackReservations.columns.status",
    ),
    ListColumn::fk_filter(
        "tenant_id",
        "rr.tenant_id",
        "tenant_id",
        "rr.tenant_id",
        "tenants",
        "inventory.rackReservations.columns.tenant",
    ),
    ListColumn::sortable(
        "description",
        "rr.description",
        "inventory.rackReservations.columns.description",
    ),
    ListColumn::sortable(
        "comments",
        "rr.comments",
        "inventory.rackReservations.columns.comments",
    ),
];

/// Rack-reservation list selection. Empty vectors mean "no filter"; non-empty
/// vectors emit parameterized `IN` predicates against the repository-local
/// `RACK_RESERVATION_COLUMNS` metadata.
#[derive(Debug, Clone, Default)]
pub struct RackReservationFilter {
    pub search: Option<String>,
    pub rack_id: Vec<Uuid>,
    pub user_id: Vec<Uuid>,
    pub status: Vec<String>,
    pub tenant_id: Vec<Uuid>,
    pub sort: Option<SortSpec>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row.
    pub visibility: Option<VisibilityPredicate>,
}

impl RackReservationFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some()
            || self.search.is_some()
            || !self.rack_id.is_empty()
            || !self.user_id.is_empty()
            || !self.status.is_empty()
            || !self.tenant_id.is_empty()
    }
}

/// Input for creating one `dcim_rackreservation` row. The public payload is a
/// full replacement: every field here is written, and an omitted description or
/// comment arrives as the empty string.
#[derive(Debug, Clone)]
pub struct NewRackReservation {
    pub id: Uuid,
    pub units: Vec<i16>,
    pub rack_id: Uuid,
    pub user_id: Uuid,
    pub status: String,
    pub tenant_id: Option<Uuid>,
    pub description: String,
    pub comments: String,
}

/// The full-replacement payload of an existing `dcim_rackreservation` row.
#[derive(Debug, Clone)]
pub struct UpdateRackReservation {
    pub units: Vec<i16>,
    pub rack_id: Uuid,
    pub user_id: Uuid,
    pub status: String,
    pub tenant_id: Option<Uuid>,
    pub description: String,
    pub comments: String,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait RackReservationRepository: Send + Sync {
    /// The one rack-reservation detail read: the caller's typed Inventory row
    /// predicate decides the row.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<RackReservation>, AppError>;
    async fn list(
        &self,
        filter: RackReservationFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<RackReservation>, i64), AppError>;
    /// Insert one reservation, decided by the canonical authorizer on the
    /// candidate row and on the Rack and Tenant it references.
    async fn create(
        &self,
        new_item: &NewRackReservation,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<RackReservation, AppError>;
    /// Replace the payload's columns on the locked row. `Ok(None)` means the row
    /// does not exist.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateRackReservation,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<RackReservation>, AppError>;
    /// Delete one reservation under its own action and the shared guard.
    /// `Ok(false)` means the row does not exist.
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<bool, AppError>;
}

/// The one row projection shared by the list candidate set, the detail read and
/// the writer's stored echo. The identity join is a `LEFT JOIN`: the label is an
/// optional decoration, never a reason for the reservation to exist.
const RACK_RESERVATION_SELECT_HEAD: &str = r#"
            SELECT rr.id,
                   rr.units,
                   rr.rack_id,
                   rr.user_id,
                   COALESCE(NULLIF(iu.username, ''), iu.email) AS user_name,
                   rr.status,
                   rr.tenant_id,
                   rr.description,
                   rr.comments,
                   rr.custom_field_data
            "#;

const RACK_RESERVATION_SELECT_FROM: &str = r#"
            FROM dcim_rackreservation rr
            LEFT JOIN identity_user iu ON iu.id = rr.user_id
            "#;

/// Authorize one persisted reference row for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator.
async fn authorize_rack_reservation_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &'static str,
    field: &str,
    id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token(token).ok_or_else(|| {
        AppError::Internal(format!("unregistered rack-reservation reference {token}"))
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

/// Lock the referenced admin identity row. `user_id` is a ground special
/// reference: it has no registered content type, so it takes no policy decision
/// and no cross-resource authorizer method; the lock keeps the row that names the
/// reservation stable until commit. A missing row is a validation error.
async fn lock_rack_reservation_user(
    transaction: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
) -> Result<(), AppError> {
    let label: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(NULLIF(username, ''), email) FROM identity_user WHERE id = $1 FOR SHARE",
    )
    .bind(user_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(classify_sqlx_error_owned)?;
    if label.is_none() {
        return Err(AppError::Validation("user_id does not exist".to_string()));
    }
    Ok(())
}

#[derive(Clone)]
pub struct SqlxRackReservationRepository {
    pool: PgPool,
}

impl SqlxRackReservationRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. A rack reservation stores but never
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
        builder.push(RACK_RESERVATION_SELECT_HEAD);
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count\n            ");
        }
        builder.push(RACK_RESERVATION_SELECT_FROM);
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate; `None` is the writer's own stored echo.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<RackReservation>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE rr.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(
                &mut builder,
                predicate,
                &RACK_RESERVATION_VISIBILITY_COLUMNS,
            );
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to load dcim_rackreservation: {}", e))
            })?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the references the incoming payload is compared
    /// against, so it is read without the identity join.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<RackReservation>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT rr.id,
                   rr.units,
                   rr.rack_id,
                   rr.user_id,
                   NULL::text AS user_name,
                   rr.status,
                   rr.tenant_id,
                   rr.description,
                   rr.comments,
                   rr.custom_field_data
            FROM dcim_rackreservation rr
            WHERE rr.id = $1
            FOR UPDATE OF rr
            "#,
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock dcim_rackreservation: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction. No preflight
    /// scope is restated and no row predicate is claimed — the mutation decision
    /// is the writer's authority. The `user_name` label comes from the identity
    /// row this transaction holds `FOR SHARE`.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<RackReservation>, AppError> {
        Self::load(transaction.as_mut(), id, None).await
    }

    /// The one insert owner shared by the single and bulk writers.
    async fn insert_row(
        connection: &mut PgConnection,
        new_item: &NewRackReservation,
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO dcim_rackreservation (
                id, custom_field_data, units, rack_id, user_id, status, tenant_id,
                description, comments
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, $8)
            "#,
        )
        .bind(new_item.id)
        .bind(&new_item.units)
        .bind(new_item.rack_id)
        .bind(new_item.user_id)
        .bind(&new_item.status)
        .bind(new_item.tenant_id)
        .bind(&new_item.description)
        .bind(&new_item.comments)
        .execute(connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create dcim_rackreservation: {}", e)))?;
        Ok(())
    }

    /// The candidate decision of one create: the object identity first, then the
    /// Rack and Tenant it attaches, then the ground special user reference. The
    /// single writer calls it before the insert and again immediately before
    /// commit, so a reference wait cannot leave a stale decision behind.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        new_item: &NewRackReservation,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the references, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_item.id,
                rack_reservation_policy_attributes(),
            )
            .await?;
        // A create has no preimage: every reference is newly attached.
        authorize_rack_reservation_reference(
            transaction,
            authorize,
            RACK_RESERVATION_RACK_CONTENT_TYPE,
            "rack_id",
            new_item.rack_id,
        )
        .await?;
        if let Some(tenant_id) = new_item.tenant_id {
            authorize_rack_reservation_reference(
                transaction,
                authorize,
                RACK_RESERVATION_TENANT_CONTENT_TYPE,
                "tenant_id",
                tenant_id,
            )
            .await?;
        }
        lock_rack_reservation_user(transaction, new_item.user_id).await
    }

    /// One create unit: candidate decision, the insert, the replay and the stored
    /// echo. The route's per-item bulk loop reaches this through [`Self::create`],
    /// so every item commits on its own transaction.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        new_item: &NewRackReservation,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<RackReservation, AppError> {
        Self::authorize_create_candidate(transaction, new_item, authorize).await?;

        Self::insert_row(transaction.as_mut(), new_item).await?;

        // The insert and its FK waits can outlive the first decisions; replay the
        // stored identity, the attached references and the user lock immediately
        // before commit.
        Self::authorize_create_candidate(transaction, new_item, authorize).await?;

        Self::stored_row(transaction, new_item.id)
            .await?
            .ok_or_else(|| AppError::Database("Created rack reservation disappeared".to_string()))
    }

    fn parse_row(row: &PgRow) -> Result<RackReservation, AppError> {
        Ok(RackReservation {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_rackreservation id: {}", e))
            })?,
            units: row.try_get("units").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_rackreservation units: {}", e))
            })?,
            rack_id: row.try_get("rack_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_rackreservation rack_id: {}",
                    e
                ))
            })?,
            user_id: row.try_get("user_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_rackreservation user_id: {}",
                    e
                ))
            })?,
            user_name: row.try_get::<Option<String>, _>("user_name").ok().flatten(),
            status: row.try_get("status").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_rackreservation status: {}", e))
            })?,
            tenant_id: row.try_get("tenant_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_rackreservation tenant_id: {}",
                    e
                ))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_rackreservation description: {}",
                    e
                ))
            })?,
            comments: row.try_get("comments").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_rackreservation comments: {}",
                    e
                ))
            })?,
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
        })
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        filter: &RackReservationFilter,
    ) -> Result<(), AppError> {
        if !filter.has_row_filter() {
            return Ok(());
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &RACK_RESERVATION_VISIBILITY_COLUMNS);
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &["rr.units", "rr.status", "rr.description", "rr.comments"],
            filter.search.as_deref(),
        );
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(RACK_RESERVATION_COLUMNS, "rack reservation", "rack_id")?.sql,
            &filter.rack_id,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(RACK_RESERVATION_COLUMNS, "rack reservation", "user_id")?.sql,
            &filter.user_id,
        );
        push_string_in(
            builder,
            &mut where_state,
            filter_column(RACK_RESERVATION_COLUMNS, "rack reservation", "status")?.sql,
            &filter.status,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(RACK_RESERVATION_COLUMNS, "rack reservation", "tenant_id")?.sql,
            &filter.tenant_id,
        );

        Ok(())
    }

    /// The empty-page total. No filter or facet reads `user_name`, so the count
    /// needs neither the identity join nor a second owner of the row scope: it
    /// applies the same filters, the same predicate included.
    async fn count_filtered(&self, filter: &RackReservationFilter) -> Result<i64, AppError> {
        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_rackreservation rr");
        Self::push_list_filters(&mut builder, filter)?;
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to count dcim_rackreservations: {}", e))
            })
    }
}

impl RackReservationRepository for SqlxRackReservationRepository {
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<RackReservation>, AppError> {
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
        filter: RackReservationFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<RackReservation>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, true);
        Self::push_list_filters(&mut builder, &filter)?;
        push_order_by(
            &mut builder,
            RACK_RESERVATION_COLUMNS,
            filter.sort.as_ref(),
            "rr.id",
        );
        builder.push(", rr.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!("Failed to list dcim_rackreservations: {}", e))
        })?;

        let total = rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_rackreservation total_count: {}",
                    e
                ))
            })?;
        let total = match total {
            Some(total) => total,
            None => self.count_filtered(&filter).await?,
        };

        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<RackReservation>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_item: &NewRackReservation,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<RackReservation, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record = Self::create_in_transaction(&mut transaction, new_item, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateRackReservation,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<RackReservation>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row. Update needs its own
        // action only; no standalone reservation read is claimed.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                rack_reservation_policy_attributes(),
            )
            .await?;

        // The payload replaces every column. Only a reference the payload actually
        // changes gets its reference decision: the one it keeps was decided when
        // it was attached and is still held by this transaction's row lock.
        if changes.rack_id != existing.rack_id {
            authorize_rack_reservation_reference(
                &mut transaction,
                authorize,
                RACK_RESERVATION_RACK_CONTENT_TYPE,
                "rack_id",
                changes.rack_id,
            )
            .await?;
        }
        if changes.tenant_id != existing.tenant_id {
            if let Some(tenant_id) = changes.tenant_id {
                authorize_rack_reservation_reference(
                    &mut transaction,
                    authorize,
                    RACK_RESERVATION_TENANT_CONTENT_TYPE,
                    "tenant_id",
                    tenant_id,
                )
                .await?;
            }
        }
        if changes.user_id != existing.user_id {
            lock_rack_reservation_user(&mut transaction, changes.user_id).await?;
        }

        sqlx::query(
            r#"
            UPDATE dcim_rackreservation
            SET units = $2, rack_id = $3, user_id = $4, status = $5, tenant_id = $6,
                description = $7, comments = $8
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&changes.units)
        .bind(changes.rack_id)
        .bind(changes.user_id)
        .bind(&changes.status)
        .bind(changes.tenant_id)
        .bind(&changes.description)
        .bind(&changes.comments)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update dcim_rackreservation: {}", e)))?;

        // Replay immediately before commit; the write may have waited on a row
        // lock after the first decisions.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                rack_reservation_policy_attributes(),
            )
            .await?;
        // A Rack or Tenant that differed from the locked preimage was decided
        // before the UPDATE. A later wait can outlive that grant, so exactly those
        // changed references are rechecked on this transaction. An unchanged
        // reference takes no second Read, and the identity user is an existence
        // lock rather than a policy class.
        if changes.rack_id != existing.rack_id {
            authorize_rack_reservation_reference(
                &mut transaction,
                authorize,
                RACK_RESERVATION_RACK_CONTENT_TYPE,
                "rack_id",
                changes.rack_id,
            )
            .await?;
        }
        if changes.tenant_id != existing.tenant_id {
            if let Some(tenant_id) = changes.tenant_id {
                authorize_rack_reservation_reference(
                    &mut transaction,
                    authorize,
                    RACK_RESERVATION_TENANT_CONTENT_TYPE,
                    "tenant_id",
                    tenant_id,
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
                rack_reservation_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove. This family keeps
        // its established 404 for a missing row.
        let locked: Option<Uuid> = sqlx::query_scalar(
            "SELECT rr.id FROM dcim_rackreservation rr WHERE rr.id = $1 FOR UPDATE OF rr",
        )
        .bind(id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        if locked.is_none() {
            transaction
                .rollback()
                .await
                .map_err(classify_sqlx_error_owned)?;
            return Ok(false);
        }

        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_rackreservation",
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
                rack_reservation_policy_attributes(),
            )
            .await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(true)
    }
}
