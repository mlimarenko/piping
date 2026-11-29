//! Virtual chassis repository — typed read scope, canonical owner label and
//! transaction-bound writers over `dcim_virtualchassis`.
//!
//! `dcim.virtualchassis` is a registered coarse public type: its closed
//! projection is the row identity plus the `object_type` discriminator, so no
//! typed facet is invented here. `owner_id` is a foreign key to `users_owner`,
//! not a user identity: the label is that owner's stored `name`, resolved by the
//! shared projection and rendered with the readable row, exactly as the accepted
//! L2VPN and VirtualDisk slices treat the same admin-owned label.
//!
//! `master_id` is a ground reference to `dcim_device` with no foreign key, so a
//! changed master is locked and existence-checked here. The response exposes no
//! Device name, so no connection-target ceiling is claimed for it.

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

/// The canonical content type of a virtual-chassis row.
pub const VIRTUAL_CHASSIS_CONTENT_TYPE: &str = "dcim.virtualchassis";

/// The Device a chassis names as its master. The response exposes no Device
/// name, so only its coarse Inventory `Read` is required.
const VIRTUAL_CHASSIS_MASTER_CONTENT_TYPE: &str = "dcim.device";

/// The row predicate of `dcim.virtualchassis`. The class is a registered coarse
/// public type with empty declared keys, so a stored constraint naming another
/// facet is unrepresentable here and compiles to "no row", never to an invented
/// column.
const VIRTUAL_CHASSIS_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "vc.id",
    object_type: "'dcim.virtualchassis'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn virtual_chassis_policy_attributes() -> Value {
    json!({"object_type": VIRTUAL_CHASSIS_CONTENT_TYPE})
}

pub const VIRTUAL_CHASSIS_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "vc.name", "inventory.virtualChassis.columns.name"),
    ListColumn::sortable(
        "domain",
        "vc.domain",
        "inventory.virtualChassis.columns.domain",
    ),
    ListColumn::fk_filter(
        "master_id",
        "vc.master_id",
        "master_id",
        "vc.master_id",
        "devices",
        "inventory.virtualChassis.columns.master",
    ),
    ListColumn::sortable(
        "description",
        "vc.description",
        "inventory.virtualChassis.columns.description",
    ),
    ListColumn::sortable(
        "comments",
        "vc.comments",
        "inventory.virtualChassis.columns.comments",
    ),
    ListColumn::sortable(
        "member_count",
        "vc.member_count",
        "inventory.virtualChassis.columns.memberCount",
    ),
    ListColumn::fk_filter(
        "owner_id",
        "vc.owner_id",
        "owner_id",
        "vc.owner_id",
        "users",
        "inventory.virtualChassis.columns.owner",
    ),
];

/// Representation of a `dcim_virtualchassis` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct VirtualChassisRecord {
    pub id: Uuid,
    pub name: String,
    pub domain: String,
    pub master_id: Option<Uuid>,
    pub description: String,
    pub comments: String,
    pub member_count: i64,
    pub custom_fields: Option<serde_json::Value>,
    pub owner_id: Option<Uuid>,
    pub owner_name: Option<String>,
}

/// Input for creating a new `dcim_virtualchassis` row.
///
/// `owner_id` is not authored: it is a foreign key maintained by import/sync, so
/// the public writer never states it and the insert leaves it at its default.
/// `member_count` is maintained by the chassis membership path, not here.
#[derive(Debug, Clone)]
pub struct NewVirtualChassis {
    pub id: Uuid,
    pub name: String,
    pub domain: String,
    pub master_id: Option<Uuid>,
    pub description: String,
    pub comments: String,
}

/// Fields that may be updated on an existing `dcim_virtualchassis` row.
///
/// `master_id` is compared against the locked preimage: an absent or `null`
/// payload value keeps the stored master (the DTO has no nullable-patch
/// deserializer) and an id replaces it.
#[derive(Debug, Clone)]
pub struct UpdateVirtualChassis {
    pub name: Option<String>,
    pub domain: Option<String>,
    pub master_id: Option<Option<Uuid>>,
    pub description: Option<String>,
    pub comments: Option<String>,
}

/// Result of a bulk-create operation.
#[derive(Debug, Clone)]
pub struct BulkVirtualChassisResult {
    pub created: Vec<VirtualChassisRecord>,
    pub errors: Vec<String>,
}

/// Selection, paging and ordering of one virtual-chassis page.
#[derive(Debug, Clone, Default)]
pub struct VirtualChassisFilter {
    pub master_ids: Vec<Uuid>,
    pub owner_ids: Vec<Uuid>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row.
    pub visibility: Option<VisibilityPredicate>,
}

impl VirtualChassisFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some()
            || self.search.is_some()
            || !self.master_ids.is_empty()
            || !self.owner_ids.is_empty()
    }
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait VirtualChassisRepository: Send + Sync {
    /// The one virtual-chassis detail read: the caller's typed Inventory row
    /// predicate decides the row. The `owner_name` value is the stored
    /// `users_owner` name of `owner_id`, rendered with the readable row (the
    /// accepted admin-owned-model decision; `users.owner` is not an Inventory
    /// policy class).
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<VirtualChassisRecord>, AppError>;
    async fn list(
        &self,
        filter: VirtualChassisFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<VirtualChassisRecord>, i64), AppError>;
    /// Insert one chassis, decided by the canonical authorizer on the candidate
    /// row and on the optional master Device it names.
    async fn create(
        &self,
        new_vc: &NewVirtualChassis,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualChassisRecord, AppError>;
    /// Apply the payload's own columns to the locked row.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateVirtualChassis,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VirtualChassisRecord>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewVirtualChassis],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkVirtualChassisResult, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// The one row projection shared by the list candidate set, the detail read and
/// the writer's stored echo. `owner_name` is the canonical `users_owner` name of
/// `owner_id` — never an identity row — and is rendered with the row the caller
/// may read, so detail, page and writer echo agree.
const VIRTUAL_CHASSIS_SELECT_HEAD: &str = r#"
            SELECT vc.id,
                   vc.name,
                   vc.domain,
                   vc.master_id,
                   vc.description,
                   vc.comments,
                   vc.member_count,
                   vc.custom_field_data,
                   vc.owner_id,
                   o.name AS owner_name
            "#;

const VIRTUAL_CHASSIS_SELECT_FROM: &str = r#"
            FROM dcim_virtualchassis vc
            LEFT JOIN users_owner o ON o.id = vc.owner_id
            "#;

/// Authorize one persisted reference row for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator.
///
/// `master_id` carries no foreign key, so the lock doubles as the existence
/// check the schema cannot provide.
async fn authorize_virtual_chassis_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &'static str,
    field: &str,
    id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token(token).ok_or_else(|| {
        AppError::Internal(format!("unregistered virtual-chassis reference {token}"))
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

#[derive(Clone)]
pub struct SqlxVirtualChassisRepository {
    pool: PgPool,
}

impl SqlxVirtualChassisRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. A virtual chassis stores but never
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
        builder.push(VIRTUAL_CHASSIS_SELECT_HEAD);
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count\n            ");
        }
        builder.push(VIRTUAL_CHASSIS_SELECT_FROM);
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<VirtualChassisRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE vc.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &VIRTUAL_CHASSIS_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load virtual_chassis: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored values an omission keeps, including the
    /// `member_count` and `owner_id` this repository never writes.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<VirtualChassisRecord>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT vc.id,
                   vc.name,
                   vc.domain,
                   vc.master_id,
                   vc.description,
                   vc.comments,
                   vc.member_count,
                   vc.custom_field_data,
                   vc.owner_id,
                   NULL::text AS owner_name
            FROM dcim_virtualchassis vc
            WHERE vc.id = $1
            FOR UPDATE OF vc
            "#,
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock virtual_chassis: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction: the stored row
    /// plus its canonical `users_owner` label. No preflight scope is restated and
    /// no row predicate is claimed — the mutation decision is the writer's
    /// authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<VirtualChassisRecord>, AppError> {
        Self::load(transaction.as_mut(), id, None).await
    }

    /// The one insert owner shared by the single and bulk writers. `owner_id` and
    /// `member_count` are deliberately absent from the column list: the owner is
    /// import/sync metadata and the count belongs to the membership path, so both
    /// keep their stored values/defaults.
    async fn insert_row(
        connection: &mut PgConnection,
        new_vc: &NewVirtualChassis,
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO dcim_virtualchassis (
                id, custom_field_data, name, domain, master_id,
                description, comments, member_count
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, 0)
            "#,
        )
        .bind(new_vc.id)
        .bind(&new_vc.name)
        .bind(&new_vc.domain)
        .bind(new_vc.master_id)
        .bind(&new_vc.description)
        .bind(&new_vc.comments)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create virtual_chassis: {}", e)))?;
        Ok(())
    }

    /// The candidate decision of one create: the object identity and the optional
    /// master Device. The single writer and each bulk savepoint call it before the
    /// insert, and the bulk batch replays it for every inserted candidate
    /// immediately before the owning commit.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        new_vc: &NewVirtualChassis,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the reference, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_vc.id,
                virtual_chassis_policy_attributes(),
            )
            .await?;
        // A create has no preimage: the master is newly attached.
        if let Some(master_id) = new_vc.master_id {
            authorize_virtual_chassis_reference(
                transaction,
                authorize,
                VIRTUAL_CHASSIS_MASTER_CONTENT_TYPE,
                "master_id",
                master_id,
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
        new_vc: &NewVirtualChassis,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualChassisRecord, AppError> {
        Self::authorize_create_candidate(transaction, new_vc, authorize).await?;

        Self::insert_row(transaction.as_mut(), new_vc).await?;

        // The insert and its waits can outlive the first decisions; replay the
        // stored identity and the master reference before the savepoint is
        // released.
        Self::authorize_create_candidate(transaction, new_vc, authorize).await?;

        Self::stored_row(transaction, new_vc.id)
            .await?
            .ok_or_else(|| AppError::Database("Created virtual chassis disappeared".to_string()))
    }

    fn parse_row(row: &PgRow) -> Result<VirtualChassisRecord, AppError> {
        Ok(VirtualChassisRecord {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read virtual_chassis id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read virtual_chassis name: {}", e))
            })?,
            domain: row.try_get("domain").map_err(|e| {
                AppError::Database(format!("Failed to read virtual_chassis domain: {}", e))
            })?,
            master_id: row.try_get::<Option<Uuid>, _>("master_id").map_err(|e| {
                AppError::Database(format!("Failed to read virtual_chassis master_id: {}", e))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!("Failed to read virtual_chassis description: {}", e))
            })?,
            comments: row.try_get("comments").map_err(|e| {
                AppError::Database(format!("Failed to read virtual_chassis comments: {}", e))
            })?,
            member_count: row.try_get("member_count").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read virtual_chassis member_count: {}",
                    e
                ))
            })?,
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
            owner_id: row.try_get::<Option<Uuid>, _>("owner_id").map_err(|e| {
                AppError::Database(format!("Failed to read virtual_chassis owner_id: {}", e))
            })?,
            owner_name: row
                .try_get::<Option<String>, _>("owner_name")
                .ok()
                .flatten(),
        })
    }

    fn filter_sql(param: &str, kind: FilterKind) -> Option<&'static str> {
        VIRTUAL_CHASSIS_COLUMNS.iter().find_map(|column| {
            let filter = column.filter?;
            (filter.param == param && filter.kind == kind).then_some(filter.sql)
        })
    }

    fn push_list_filters(builder: &mut QueryBuilder<Postgres>, filter: &VirtualChassisFilter) {
        if !filter.has_row_filter() {
            return;
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &VIRTUAL_CHASSIS_VISIBILITY_COLUMNS);
        }
        if let Some(sql) = Self::filter_sql("master_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.master_ids);
        }
        if let Some(sql) = Self::filter_sql("owner_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.owner_ids);
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "vc.name",
                "vc.domain",
                "vc.description",
                "vc.comments",
                "vc.member_count",
            ],
            filter.search.as_deref(),
        );
    }

    async fn count_filtered(&self, filter: &VirtualChassisFilter) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(
            "SELECT COUNT(*) FROM dcim_virtualchassis vc \
             LEFT JOIN users_owner o ON o.id = vc.owner_id",
        );
        Self::push_list_filters(&mut builder, filter);
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count virtual_chassis: {}", e)))
    }
}

impl VirtualChassisRepository for SqlxVirtualChassisRepository {
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<VirtualChassisRecord>, AppError> {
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
        filter: VirtualChassisFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<VirtualChassisRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, true);
        Self::push_list_filters(&mut builder, &filter);
        push_order_by(
            &mut builder,
            VIRTUAL_CHASSIS_COLUMNS,
            filter.sort.as_ref(),
            "vc.name",
        );
        builder.push(", vc.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows =
            builder.build().fetch_all(&self.pool).await.map_err(|e| {
                AppError::Database(format!("Failed to list virtual_chassis: {}", e))
            })?;

        let total = rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| {
                AppError::Database(format!("Failed to read virtual_chassis total_count: {}", e))
            })?;
        let total = match total {
            Some(total) => total,
            None => self.count_filtered(&filter).await?,
        };

        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<VirtualChassisRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_vc: &NewVirtualChassis,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualChassisRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record = Self::create_in_transaction(&mut transaction, new_vc, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateVirtualChassis,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VirtualChassisRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row. Update needs its own
        // action only: no standalone chassis read is claimed.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                virtual_chassis_policy_attributes(),
            )
            .await?;

        let name = changes.name.clone().unwrap_or(existing.name);
        let domain = changes.domain.clone().unwrap_or(existing.domain);
        let master_id = match changes.master_id {
            Some(value) => value,
            None => existing.master_id,
        };
        let description = changes.description.clone().unwrap_or(existing.description);
        let comments = changes.comments.clone().unwrap_or(existing.comments);
        // Only a master the payload actually changes is a new reference decision;
        // an unchanged one needs no second Device read.
        let master_changed = master_id != existing.master_id;
        if master_changed {
            if let Some(master) = master_id {
                authorize_virtual_chassis_reference(
                    &mut transaction,
                    authorize,
                    VIRTUAL_CHASSIS_MASTER_CONTENT_TYPE,
                    "master_id",
                    master,
                )
                .await?;
            }
        }

        sqlx::query(
            r#"
            UPDATE dcim_virtualchassis
            SET name = $2, domain = $3, master_id = $4,
                description = $5, comments = $6
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(&domain)
        .bind(master_id)
        .bind(&description)
        .bind(&comments)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update virtual_chassis: {}", e)))?;

        // Replay immediately before commit; the write may have waited on a row
        // lock.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                virtual_chassis_policy_attributes(),
            )
            .await?;
        if master_changed {
            if let Some(master) = master_id {
                authorize_virtual_chassis_reference(
                    &mut transaction,
                    authorize,
                    VIRTUAL_CHASSIS_MASTER_CONTENT_TYPE,
                    "master_id",
                    master,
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
        items: &[NewVirtualChassis],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkVirtualChassisResult, AppError> {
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
                        "Failed to insert virtual_chassis '{}': {}",
                        item.name, error
                    ));
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's reference lock, so the current authority of the
        // whole batch must be re-decided after that wait. A failure here rolls back
        // the owning transaction instead of persisting a stale decision.
        let persisted: Vec<&NewVirtualChassis> = items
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
                        AppError::Database("Bulk-created virtual chassis disappeared".to_string())
                    })?,
            );
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!(
                "Failed to commit bulk virtual_chassis insert: {}",
                e
            ))
        })?;

        Ok(BulkVirtualChassisResult { created, errors })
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
                virtual_chassis_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove; a missing row keeps
        // the established idempotent 204 contract.
        if Self::lock_preimage(&mut transaction, id).await?.is_some() {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                "dcim_virtualchassis",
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
                virtual_chassis_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
