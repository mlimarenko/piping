//! VirtualDisk repository — typed read scope, canonical owner label and
//! transaction-bound writers.
//!
//! `virtualization.virtualdisk` is a registered coarse public type: its closed
//! projection is the row identity plus the `object_type` discriminator, so no
//! typed facet is invented here. `owner_id` is a foreign key to `users_owner`,
//! not a user identity: the label is that owner's stored `name`, resolved by the
//! shared projection and rendered with the readable row, exactly as the accepted
//! L2VPN read/writer slice treats the same admin-owned label.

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

/// The canonical content type of a virtual-disk row.
const VIRTUAL_DISK_CONTENT_TYPE: &str = "virtualization.virtualdisk";

/// The VM every virtual disk is attached to.
const VIRTUAL_DISK_VM_CONTENT_TYPE: &str = "virtualization.virtualmachine";

/// The row predicate of `virtualization.virtualdisk`. The class is a registered
/// coarse public type with empty declared keys, so a stored constraint naming
/// another facet is unrepresentable here and compiles to "no row", never to an
/// invented column.
const VIRTUAL_DISK_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "vd.id",
    object_type: "'virtualization.virtualdisk'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn virtual_disk_policy_attributes() -> Value {
    json!({"object_type": VIRTUAL_DISK_CONTENT_TYPE})
}

pub const VIRTUAL_DISK_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "virtual_machine_id",
        "vd.virtual_machine_id",
        "virtual_machine_id",
        "vd.virtual_machine_id",
        "virtualMachines",
        "inventory.virtualDisks.columns.virtualMachine",
    ),
    ListColumn::sortable("name", "vd.name", "inventory.virtualDisks.columns.name"),
    ListColumn::sortable("size", "vd.size", "inventory.virtualDisks.columns.size"),
    ListColumn::sortable(
        "description",
        "vd.description",
        "inventory.virtualDisks.columns.description",
    ),
    ListColumn::fk_filter(
        "owner_id",
        "o.name",
        "owner_id",
        "vd.owner_id",
        "owners",
        "inventory.virtualDisks.columns.owner",
    ),
];

/// Representation of a `virtualization_virtualdisk` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct VirtualDiskRecord {
    pub collected_presence: Option<crate::inventory::domain::collected_presence::CollectedPresence>,
    pub id: Uuid,
    pub virtual_machine_id: Uuid,
    pub name: String,
    pub size: i32,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub owner_name: Option<String>,
    pub custom_fields: Option<serde_json::Value>,
}

/// Input for creating a new `virtualization_virtualdisk` row.
///
/// `owner_id` is not authored: it is a foreign key maintained by import/sync, so
/// the public writer never states it and the insert leaves it at its default.
#[derive(Debug, Clone)]
pub struct NewVirtualDisk {
    pub id: Uuid,
    pub virtual_machine_id: Uuid,
    pub name: String,
    pub size: i32,
    pub description: Option<String>,
}

/// Fields that may be updated on an existing `virtualization_virtualdisk` row.
///
/// `description` is a plain `Option<String>`: the stored column is NOT NULL, so
/// a JSON `null` is indistinguishable from an omission and keeps the stored
/// value, exactly as the public payload documents.
#[derive(Debug, Clone)]
pub struct UpdateVirtualDisk {
    pub name: Option<String>,
    pub size: Option<i32>,
    pub description: Option<String>,
}

/// Selection, paging and ordering of one virtual-disk page.
#[derive(Debug, Clone, Default)]
pub struct VirtualDiskFilter {
    pub search: Option<String>,
    pub virtual_machine_id: Vec<Uuid>,
    pub owner_id: Vec<Uuid>,
    pub sort: Option<SortSpec>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row.
    pub visibility: Option<VisibilityPredicate>,
}

impl VirtualDiskFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some()
            || self.search.is_some()
            || !self.virtual_machine_id.is_empty()
            || !self.owner_id.is_empty()
    }
}

/// Result of a bulk-create operation.
#[derive(Debug, Clone)]
pub struct BulkVirtualDiskResult {
    pub created: Vec<VirtualDiskRecord>,
    pub errors: Vec<String>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait VirtualDiskRepository: Send + Sync {
    /// The one virtual-disk detail read: the caller's typed Inventory row
    /// predicate decides the row. The `owner_name` value is the stored
    /// `users_owner` name of `owner_id`, rendered with the readable row (the
    /// accepted admin-owned-model decision; `users.owner` is not an Inventory
    /// policy class).
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<VirtualDiskRecord>, AppError>;
    async fn list(
        &self,
        filter: VirtualDiskFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<VirtualDiskRecord>, i64), AppError>;
    /// Insert one disk, decided by the canonical authorizer on the candidate row
    /// and on the VM it attaches.
    async fn create(
        &self,
        new_disk: &NewVirtualDisk,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualDiskRecord, AppError>;
    /// Apply the payload's own columns to the locked row.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateVirtualDisk,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VirtualDiskRecord>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewVirtualDisk],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkVirtualDiskResult, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// The one row projection shared by the list candidate set, the detail read and
/// the writer's stored echo. `owner_name` is the canonical `users_owner` name of
/// `owner_id` — never an identity row — and is rendered with the row the caller
/// may read. The writer's echo resolves the same label on its own transaction.
const VIRTUAL_DISK_SELECT_HEAD: &str = r#"
            SELECT CASE WHEN presence.field_key IS NULL THEN NULL ELSE jsonb_build_object('state', CASE WHEN presence.absent THEN 'absent' ELSE 'present' END, 'source_kind', presence.source_kind, 'source_id', presence.source_id, 'observed_at', presence.observed_at) END AS collected_presence,
                   vd.id,
                   vd.virtual_machine_id,
                   vd.name,
                   vd.size,
                   vd.description,
                   vd.owner_id,
                   o.name AS owner_name,
                   vd.custom_field_data
            "#;

const VIRTUAL_DISK_SELECT_FROM: &str = r#"
            FROM virtualization_virtualdisk vd
            LEFT JOIN users_owner o ON o.id = vd.owner_id
            LEFT JOIN inventory_collected_field presence ON presence.inventory_kind = 'virtual_machine' AND presence.inventory_id = vd.virtual_machine_id AND presence.field_key = 'virtual_disk.' || vd.id::text || '.presence'
            "#;

/// Authorize one persisted reference row for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator.
async fn authorize_virtual_disk_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &'static str,
    field: &str,
    id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token(token).ok_or_else(|| {
        AppError::Internal(format!("unregistered virtual-disk reference {token}"))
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

/// The owner label of one stored disk on the writer's own transaction: the
/// `users_owner` name of `owner_id`, read from the canonical owner table. The disk
/// response renders the label of a stored row whose mutation was allowed — the
/// accepted admin-owned-model decision the L2VPN read/writer slice documents for
/// `owner_name`, not a second per-label policy decision. An absent owner row is a
/// null label.
async fn stored_owner_label(
    transaction: &mut Transaction<'_, Postgres>,
    owner_id: Option<Uuid>,
) -> Result<Option<String>, AppError> {
    let Some(owner_id) = owner_id else {
        return Ok(None);
    };
    sqlx::query_scalar::<_, String>("SELECT name FROM users_owner WHERE id = $1")
        .bind(owner_id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to read virtual_disk owner: {}", e)))
}

#[derive(Clone)]
pub struct SqlxVirtualDiskRepository {
    pool: PgPool,
}

impl SqlxVirtualDiskRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. A virtual disk stores but never
    /// writes `tags` or `custom_field_data`, so it takes no field-catalog lock.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *transaction)
            .await?;
        crate::inventory::infrastructure::persistence::repositories::write_transaction::initialize(
            &mut transaction,
        )
        .await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    fn push_projection(builder: &mut QueryBuilder<Postgres>, with_total: bool) {
        builder.push(VIRTUAL_DISK_SELECT_HEAD);
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count\n            ");
        }
        builder.push(VIRTUAL_DISK_SELECT_FROM);
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<VirtualDiskRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE vd.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &VIRTUAL_DISK_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load virtual_disk: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored values an omission keeps. Its owner label is
    /// not rendered: the writer's echo decides that scope after the final replay.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<VirtualDiskRecord>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT CASE WHEN presence.field_key IS NULL THEN NULL ELSE jsonb_build_object('state', CASE WHEN presence.absent THEN 'absent' ELSE 'present' END, 'source_kind', presence.source_kind, 'source_id', presence.source_id, 'observed_at', presence.observed_at) END AS collected_presence,
                   vd.id,
                   vd.virtual_machine_id,
                   vd.name,
                   vd.size,
                   vd.description,
                   vd.owner_id,
                   NULL::text AS owner_name,
                   vd.custom_field_data
            FROM virtualization_virtualdisk vd
            LEFT JOIN inventory_collected_field presence ON presence.inventory_kind = 'virtual_machine' AND presence.inventory_id = vd.virtual_machine_id AND presence.field_key = 'virtual_disk.' || vd.id::text || '.presence'
            WHERE vd.id = $1
            FOR UPDATE OF vd
            "#,
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock virtual_disk: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction: the stored row
    /// plus its canonical `users_owner` label. No preflight scope is restated and no
    /// row predicate is claimed — the mutation decision is the writer's authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<VirtualDiskRecord>, AppError> {
        let Some(mut record) = Self::load(transaction.as_mut(), id, None).await? else {
            return Ok(None);
        };
        record.owner_name = stored_owner_label(transaction, record.owner_id).await?;
        Ok(Some(record))
    }

    /// The one insert owner shared by the single and bulk writers. `owner_id` is
    /// deliberately absent: it is import/sync metadata, not a public field, and
    /// the column default leaves it NULL.
    async fn insert_row(
        connection: &mut PgConnection,
        new_disk: &NewVirtualDisk,
    ) -> Result<(), AppError> {
        let description = new_disk.description.clone().unwrap_or_default();
        sqlx::query(
            r#"
            INSERT INTO virtualization_virtualdisk (
                id, custom_field_data, virtual_machine_id, name, size, description
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5)
            "#,
        )
        .bind(new_disk.id)
        .bind(new_disk.virtual_machine_id)
        .bind(&new_disk.name)
        .bind(new_disk.size)
        .bind(&description)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create virtual_disk: {}", e)))?;
        Ok(())
    }

    /// The candidate decision of one create: the object identity and the newly
    /// attached VM reference. The single writer and each bulk savepoint call it
    /// before the insert, and the bulk batch replays it for every inserted
    /// candidate immediately before the owning commit.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        new_disk: &NewVirtualDisk,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the reference, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_disk.id,
                virtual_disk_policy_attributes(),
            )
            .await?;
        // A create has no preimage: the VM is newly attached. The disk response
        // carries no VM name, so this reference needs no connection-target
        // ceiling.
        authorize_virtual_disk_reference(
            transaction,
            authorize,
            VIRTUAL_DISK_VM_CONTENT_TYPE,
            "virtual_machine_id",
            new_disk.virtual_machine_id,
        )
        .await
    }

    /// One create unit: candidate decision, the insert, the replay and the stored
    /// echo. The single writer wraps it in its own transaction; the bulk writer
    /// wraps each item in a savepoint of the batch transaction.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        new_disk: &NewVirtualDisk,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualDiskRecord, AppError> {
        Self::authorize_create_candidate(transaction, new_disk, authorize).await?;

        Self::insert_row(transaction.as_mut(), new_disk).await?;

        // The insert and its FK waits can outlive the first decisions; replay the
        // stored identity and the attached VM before the savepoint is released.
        Self::authorize_create_candidate(transaction, new_disk, authorize).await?;

        Self::stored_row(transaction, new_disk.id)
            .await?
            .ok_or_else(|| AppError::Database("Created virtual disk disappeared".to_string()))
    }

    fn parse_row(row: &PgRow) -> Result<VirtualDiskRecord, AppError> {
        Ok(VirtualDiskRecord {
            collected_presence: crate::shared::row::col::<
                Option<
                    sqlx::types::Json<
                        crate::inventory::domain::collected_presence::CollectedPresence,
                    >,
                >,
            >(row, "collected_presence")?
            .map(|value| value.0),
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read virtual_disk id: {}", e))
            })?,
            virtual_machine_id: row.try_get("virtual_machine_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read virtual_disk virtual_machine_id: {}",
                    e
                ))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read virtual_disk name: {}", e))
            })?,
            size: row.try_get("size").map_err(|e| {
                AppError::Database(format!("Failed to read virtual_disk size: {}", e))
            })?,
            description: row
                .try_get::<Option<String>, _>("description")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read virtual_disk description: {}", e))
                })?,
            owner_id: crate::shared::row::col(row, "owner_id")?,
            owner_name: crate::shared::row::col(row, "owner_name")?,
            custom_fields: crate::shared::row::col(row, "custom_field_data")?,
        })
    }

    fn filter_sql(param: &str, kind: FilterKind) -> Option<&'static str> {
        VIRTUAL_DISK_COLUMNS.iter().find_map(|column| {
            let filter = column.filter?;
            (filter.param == param && filter.kind == kind).then_some(filter.sql)
        })
    }

    fn push_list_filters(builder: &mut QueryBuilder<Postgres>, filter: &VirtualDiskFilter) {
        if !filter.has_row_filter() {
            return;
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &VIRTUAL_DISK_VISIBILITY_COLUMNS);
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &["vd.name", "vd.size", "vd.description"],
            filter.search.as_deref(),
        );

        if let Some(sql) = Self::filter_sql("virtual_machine_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.virtual_machine_id);
        }
        if let Some(sql) = Self::filter_sql("owner_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.owner_id);
        }
    }

    async fn count_filtered(&self, filter: &VirtualDiskFilter) -> Result<i64, AppError> {
        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM virtualization_virtualdisk vd");
        Self::push_list_filters(&mut builder, filter);
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count virtual_disks: {}", e)))
    }
}

impl VirtualDiskRepository for SqlxVirtualDiskRepository {
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<VirtualDiskRecord>, AppError> {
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
        filter: VirtualDiskFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<VirtualDiskRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, true);
        Self::push_list_filters(&mut builder, &filter);
        push_order_by(
            &mut builder,
            VIRTUAL_DISK_COLUMNS,
            filter.sort.as_ref(),
            "vd.name",
        );
        builder.push(", vd.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list virtual_disks: {}", e)))?;

        let total = rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| {
                AppError::Database(format!("Failed to read virtual_disk total_count: {}", e))
            })?;
        let total = match total {
            Some(total) => total,
            None => self.count_filtered(&filter).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<VirtualDiskRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_disk: &NewVirtualDisk,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualDiskRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record = Self::create_in_transaction(&mut transaction, new_disk, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateVirtualDisk,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VirtualDiskRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row. Update needs its own
        // action only: the payload has no host field and no authorable reference,
        // so no standalone disk read is claimed.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                virtual_disk_policy_attributes(),
            )
            .await?;

        let name = changes.name.clone().unwrap_or(existing.name);
        let size = changes.size.unwrap_or(existing.size);
        let description = if changes.description.is_some() {
            changes.description.clone()
        } else {
            existing.description
        };

        sqlx::query(
            r#"
            UPDATE virtualization_virtualdisk
            SET name = $2, size = $3, description = $4
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(size)
        .bind(description.clone().unwrap_or_default())
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update virtual_disk: {}", e)))?;

        // Replay immediately before commit; the write may have waited on a row
        // lock.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                virtual_disk_policy_attributes(),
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
        items: &[NewVirtualDisk],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkVirtualDiskResult, AppError> {
        let mut inserted = Vec::new();
        let mut errors = Vec::new();

        // One batch transaction and one graph lock, with one savepoint per item: a
        // refused or failed item rolls back alone while the others still commit.
        // Constraints are made immediate so a bad reference or a duplicate name
        // surfaces inside its own savepoint.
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
                    // The echo is rebuilt after the final replay below, so no
                    // label rendered before a later wait is returned as current.
                    inserted.push(record.id);
                }
                Err(error) => {
                    savepoint.rollback().await.map_err(|rollback_error| {
                        AppError::Database(format!(
                            "Failed to roll back savepoint: {rollback_error}"
                        ))
                    })?;
                    errors.push(format!(
                        "Failed to insert virtual_disk '{}': {}",
                        item.name, error
                    ));
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's reference lock, so the current authority of the
        // whole batch must be re-decided after that wait. A failure here rolls back
        // the owning transaction instead of persisting a stale decision.
        let persisted: Vec<&NewVirtualDisk> = items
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
                        AppError::Database("Bulk-created virtual disk disappeared".to_string())
                    })?,
            );
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk virtual_disk insert: {}", e))
        })?;

        Ok(BulkVirtualDiskResult { created, errors })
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
                virtual_disk_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove; a missing row keeps
        // the established idempotent 204 contract.
        if Self::lock_preimage(&mut transaction, id).await?.is_some() {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                "virtualization_virtualdisk",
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
                virtual_disk_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
