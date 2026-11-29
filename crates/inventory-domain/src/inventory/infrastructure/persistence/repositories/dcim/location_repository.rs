//! Location repository — full CRUD over `dcim_location`.
//!
//! The location hierarchy is read via `parent_id` + a Postgres recursive CTE
//! (`list_descendants`); the Django-MPTT columns (`lft`, `rght`, `tree_id`,
//! `level`) are never read. They are NOT NULL in the NetBox-derived schema, so
//! inserts write neutral `0` placeholders to satisfy the constraints without
//! taking a dependency on MPTT bookkeeping.
//!
//! The collection and detail reads take the caller's compiled `Read × Inventory`
//! row predicate and one predicate per hydrated reference, so a row the caller
//! may not read is missing and a reference it may not read contributes no label
//! while its structural FK id stays on the row.
//!
//! Every write runs in one READ COMMITTED transaction that decides the locked
//! original row and the effective candidate through the canonical authorizer on
//! the same connection that holds the row and reference locks. A newly attached
//! site, parent location or tenant is decided `Read` on its own persisted
//! projection, every decision is replayed after the statement and before commit,
//! and no write may close a `parent_id` cycle.
//!
//! Runtime sqlx only (`sqlx::query` + `.bind`) so the crate type-checks and the
//! contract verifies via `cargo check` without a database.

use std::collections::HashSet;

use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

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

/// Canonical content-type token of a location row.
pub const LOCATION_CONTENT_TYPE: &str = "dcim.location";

/// Content types of the references a Location collection hydrates. Each one is
/// its own row authority: the location's structural id stays visible, the name
/// does not. The parent reference is a location, i.e. the same class as the row,
/// but it is still decided on its own resources: a grant for a child never
/// carries over to its parent label.
pub const LOCATION_SITE_LABEL_CONTENT_TYPE: &str = "dcim.site";
pub const LOCATION_PARENT_LABEL_CONTENT_TYPE: &str = "dcim.location";
pub const LOCATION_TENANT_LABEL_CONTENT_TYPE: &str = "tenancy.tenant";

/// The caller's read scope for each hydrated Location label.
///
/// `None` means the caller may read every referenced row; `Some(predicate)`
/// renders the label only for a reference that predicate admits. The location
/// row, its total and every structural FK id are never decided here.
#[derive(Debug, Clone, Copy, Default)]
pub struct LocationLabelVisibility<'a> {
    pub site: Option<&'a VisibilityPredicate>,
    pub parent: Option<&'a VisibilityPredicate>,
    pub tenant: Option<&'a VisibilityPredicate>,
}

/// Representation of a `dcim_location` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct LocationRecord {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub name: String,
    pub slug: String,
    pub site_id: Uuid,
    pub parent_id: Option<Uuid>,
    pub status: String,
    pub tenant_id: Option<Uuid>,
    pub facility: Option<String>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
    pub custom_fields: Option<serde_json::Value>,
    pub piping_synced_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Hydrated list row for `dcim_location` — includes site/parent/tenant names
/// resolved via LEFT JOIN for the collection list endpoint.
#[derive(Debug, Clone)]
pub struct LocationListItem {
    pub record: LocationRecord,
    pub site_name: Option<String>,
    pub parent_name: Option<String>,
    pub tenant_name: Option<String>,
}

/// Input for creating a new `dcim_location` row.
#[derive(Debug, Clone)]
pub struct NewLocation {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub site_id: Uuid,
    pub parent_id: Option<Uuid>,
    pub status: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub facility: Option<String>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
}

/// Fields that may be updated on an existing `dcim_location` row.
#[derive(Debug, Clone)]
pub struct UpdateLocation {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub site_id: Option<Uuid>,
    pub parent_id: Option<Uuid>,
    pub status: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub facility: Option<String>,
    pub description: Option<String>,
}

/// Result of a bulk-create operation.
#[derive(Debug, Clone)]
pub struct BulkLocationResult {
    pub created: Vec<LocationRecord>,
    pub errors: Vec<String>,
}

/// Filters, search and sort of one `list` call.
#[derive(Debug, Default)]
pub struct LocationFilter<'a> {
    pub site_ids: &'a [Uuid],
    pub parent_ids: &'a [Uuid],
    pub tenant_ids: &'a [Uuid],
    pub status: &'a [String],
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait LocationRepository: Send + Sync {
    /// The one Location read. `visibility` is the caller's typed Inventory row
    /// predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<LocationRecord>, AppError>;
    /// The hydrated collection read. `visibility` scopes the location rows;
    /// `labels` scopes each joined reference name. Page, total and an empty page
    /// are built from the same filtered candidate set.
    async fn list_hydrated(
        &self,
        filter: LocationFilter<'_>,
        limit: Option<u32>,
        offset: Option<u32>,
        visibility: Option<&VisibilityPredicate>,
        labels: LocationLabelVisibility<'_>,
    ) -> Result<(Vec<LocationListItem>, i64), AppError>;
    /// Returns the location and all of its descendants via a recursive CTE over
    /// `parent_id`. Used for subtree queries without MPTT columns.
    ///
    /// `visibility` is the caller's typed Inventory row predicate: the root must
    /// be readable and each returned row is scoped on its own, while structural
    /// traversal may pass through an intermediate row it does not admit (a
    /// traversal step is not a disclosure). The CTE carries native `CYCLE`
    /// detection, so pre-existing cyclic `parent_id` data terminates instead of
    /// recursing forever. No public endpoint projects this read today; the only
    /// callers are in-tree Rust, and one must pass its own compiled predicate
    /// rather than rely on an unscoped default.
    async fn list_descendants(
        &self,
        root_id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Vec<LocationRecord>, AppError>;
    /// Insert one location, decided by the canonical authorizer on the candidate
    /// row and on every actual reference it attaches.
    async fn create(
        &self,
        new_location: &NewLocation,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<LocationRecord, AppError>;
    /// Replace the payload's own columns on the locked row. Tags, the owner, the
    /// custom fields and the import metadata belong to other owners and are never
    /// reset here.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateLocation,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<LocationRecord>, AppError>;
    /// Atomic-authorization bulk insert: every concrete candidate and every
    /// actual reference is decided before the first insert in the same
    /// transaction. A refusal rolls the whole batch back; an insert conflict keeps
    /// the existing per-item error contract.
    async fn bulk_create(
        &self,
        items: &[NewLocation],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkLocationResult, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxLocationRepository {
    pool: PgPool,
}

/// The one `dcim_location` row projection. Every read aliases the row as `l`, so
/// the correlated row scope and the joined labels can qualify their own columns.
macro_rules! location_record_columns {
    () => {
        r#"
    l.id, l.external_id, l.name, l.slug, l.site_id, l.parent_id, l.status,
    l.tenant_id, l.facility, l.description, l.owner_id, l.tags,
    l.custom_field_data, l.piping_synced_at
"#
    };
}

pub const LOCATION_LIST_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "external_id",
        "q.external_id",
        "inventory.locations.columns.externalId",
    ),
    ListColumn::sortable("name", "q.name", "inventory.locations.columns.name"),
    ListColumn::sortable("slug", "q.slug", "inventory.locations.columns.slug"),
    // The sort key of a hydrated label is the projected alias, not the joined
    // column: a reference the caller may not read contributes `NULL`, so the
    // ordering never compares a name the caller cannot see.
    ListColumn::fk_filter(
        "site",
        "site_name",
        "site_id",
        "l.site_id",
        "sites",
        "inventory.locations.columns.site",
    ),
    ListColumn::fk_filter(
        "parent",
        "parent_name",
        "parent_id",
        "l.parent_id",
        "locations",
        "inventory.locations.columns.parent",
    ),
    ListColumn::enum_filter(
        "status",
        "q.status",
        "l.status",
        "inventory.locations.columns.status",
    ),
    ListColumn::fk_filter(
        "tenant",
        "tenant_name",
        "tenant_id",
        "l.tenant_id",
        "tenants",
        "inventory.locations.columns.tenant",
    ),
    ListColumn::sortable(
        "facility",
        "q.facility",
        "inventory.locations.columns.facility",
    ),
    ListColumn::sortable(
        "description",
        "q.description",
        "inventory.locations.columns.description",
    ),
    ListColumn::sortable("tags", "q.tags", "inventory.locations.columns.tags"),
    ListColumn::sortable(
        "piping_synced_at",
        "q.piping_synced_at",
        "inventory.locations.columns.syncedAt",
    ),
];

/// One hydrated Location label reference.
#[derive(Debug, Clone, Copy)]
enum LocationLabel {
    Site,
    Parent,
    Tenant,
}

impl LocationLabel {
    fn content_type(self) -> &'static str {
        match self {
            Self::Site => LOCATION_SITE_LABEL_CONTENT_TYPE,
            Self::Parent => LOCATION_PARENT_LABEL_CONTENT_TYPE,
            Self::Tenant => LOCATION_TENANT_LABEL_CONTENT_TYPE,
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::Site => "dcim_site",
            Self::Parent => "dcim_location",
            Self::Tenant => "tenancy_tenant",
        }
    }

    fn join_alias(self) -> &'static str {
        match self {
            Self::Site => "s",
            Self::Parent => "pl",
            Self::Tenant => "t",
        }
    }

    /// The projected column the search and the ordering read. It is never the
    /// joined table's raw name: a hidden reference projects `NULL` here.
    fn column_alias(self) -> &'static str {
        match self {
            Self::Site => "site_name",
            Self::Parent => "parent_name",
            Self::Tenant => "tenant_name",
        }
    }

    fn fk_column(self) -> &'static str {
        match self {
            Self::Site => "l.site_id",
            Self::Parent => "l.parent_id",
            Self::Tenant => "l.tenant_id",
        }
    }
}

impl SqlxLocationRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<LocationRecord, AppError> {
        Ok(LocationRecord {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read location id: {}", e)))?,
            external_id: row.try_get::<Option<i64>, _>("external_id").map_err(|e| {
                AppError::Database(format!("Failed to read location external_id: {}", e))
            })?,
            name: row
                .try_get("name")
                .map_err(|e| AppError::Database(format!("Failed to read location name: {}", e)))?,
            slug: row
                .try_get("slug")
                .map_err(|e| AppError::Database(format!("Failed to read location slug: {}", e)))?,
            site_id: row.try_get("site_id").map_err(|e| {
                AppError::Database(format!("Failed to read location site_id: {}", e))
            })?,
            parent_id: row.try_get::<Option<Uuid>, _>("parent_id").map_err(|e| {
                AppError::Database(format!("Failed to read location parent_id: {}", e))
            })?,
            status: row.try_get("status").map_err(|e| {
                AppError::Database(format!("Failed to read location status: {}", e))
            })?,
            tenant_id: row.try_get::<Option<Uuid>, _>("tenant_id").map_err(|e| {
                AppError::Database(format!("Failed to read location tenant_id: {}", e))
            })?,
            facility: row.try_get::<Option<String>, _>("facility").ok().flatten(),
            description: row
                .try_get::<Option<String>, _>("description")
                .ok()
                .flatten(),
            owner_id: row.try_get::<Option<Uuid>, _>("owner_id").map_err(|e| {
                AppError::Database(format!("Failed to read location owner_id: {}", e))
            })?,
            tags: row.try_get::<Vec<String>, _>("tags").unwrap_or_default(),
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
            piping_synced_at: row
                .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("piping_synced_at")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read location piping_synced_at: {}", e))
                })?,
        })
    }

    fn location_definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(LOCATION_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("Location content type is not registered".into()))
    }

    /// The exact policy projection: `dcim.location` is a registered coarse public
    /// type, so its closed projection is the `object_type` discriminator and the
    /// registry declares no additional attribute keys. The locked original, the
    /// effective candidate and the stored response project identically.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": LOCATION_CONTENT_TYPE })
    }

    /// The one canonical Location write transaction. Isolation and the shared
    /// membership/graph locks match every other native Inventory writer, so the
    /// request decides against authority that is current when its row and
    /// reference locks are granted. The graph lock is also what serializes two
    /// reciprocal reparents, so the cycle check below sees the committed edge of
    /// the transaction that ran first.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *transaction)
            .await?;
        crate::inventory::infrastructure::persistence::repositories::write_transaction::initialize(
            &mut transaction,
        )
        .await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    /// Authorize one newly attached reference row for `Read` on its own persisted
    /// identity, locked `FOR SHARE` first so authority is decided on the row that
    /// will actually be referenced. The canonical content-type registry names the
    /// table and the declared facet keys, so `dcim.site`'s `tenant_id`/`status`
    /// reach the evaluator as real persisted values.
    async fn authorize_reference(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &'static str,
        id: Uuid,
        label: &'static str,
    ) -> Result<(), AppError> {
        let definition = content_type::by_token(token).ok_or_else(|| {
            AppError::Internal(format!("Reference type {token} is not registered"))
        })?;
        let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
        query
            .push(definition.table)
            .push(" t WHERE t.id = ")
            .push_bind(id)
            .push(" FOR SHARE");
        let row: Option<serde_json::Value> = query
            .build_query_scalar()
            .fetch_optional(&mut **transaction)
            .await?;
        let row = row.ok_or_else(|| AppError::Validation(format!("{label} does not exist")))?;
        let declared = content_type::inventory_type_attribute_keys(token).ok_or_else(|| {
            AppError::Internal(format!("Reference type {token} has no inventory policy"))
        })?;
        let mut attributes = serde_json::Map::new();
        attributes.insert("object_type".to_string(), serde_json::json!(token));
        for key in declared {
            let value = row.get(*key).ok_or_else(|| {
                AppError::Internal(format!(
                    "Reference projection of {token} omits declared key {key}"
                ))
            })?;
            attributes.insert((*key).to_string(), value.clone());
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Read,
                id,
                serde_json::Value::Object(attributes),
            )
            .await
    }

    /// Decide every reference the write attaches or moves. A create has no
    /// preimage, so every supplied reference is new; an update skips a reference
    /// equal to the locked preimage value, because a metadata-only write must not
    /// demand read authority on rows the caller never changed.
    async fn authorize_changed_references(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        original: Option<&LocationRecord>,
        site_id: Uuid,
        parent_id: Option<Uuid>,
        tenant_id: Option<Uuid>,
    ) -> Result<(), AppError> {
        let changed =
            |previous: Option<Uuid>, value: Option<Uuid>| original.is_none() || previous != value;
        if changed(original.map(|row| row.site_id), Some(site_id)) {
            Self::authorize_reference(
                transaction,
                authorize,
                LOCATION_SITE_LABEL_CONTENT_TYPE,
                site_id,
                "site_id",
            )
            .await?;
        }
        if let Some(id) = parent_id
            && changed(original.and_then(|row| row.parent_id), Some(id))
        {
            Self::authorize_reference(
                transaction,
                authorize,
                LOCATION_PARENT_LABEL_CONTENT_TYPE,
                id,
                "parent_id",
            )
            .await?;
        }
        if let Some(id) = tenant_id
            && changed(original.and_then(|row| row.tenant_id), Some(id))
        {
            Self::authorize_reference(
                transaction,
                authorize,
                LOCATION_TENANT_LABEL_CONTENT_TYPE,
                id,
                "tenant_id",
            )
            .await?;
        }
        Ok(())
    }

    /// Reject a `parent_id` edge that would close a cycle in the persisted
    /// hierarchy: the candidate parent must not be the row itself and must not be
    /// one of its descendants.
    ///
    /// The walk reads committed rows under the shared graph lock this transaction
    /// already holds, so a concurrent reciprocal reparent is serialized behind it
    /// and is validated against the edge that actually committed. `CYCLE` keeps a
    /// pre-existing cyclic `parent_id` row finite without capping the depth, and it
    /// only terminates the walk: it never decides the answer on its own. Both
    /// refusals are ordinary validation refusals, so they can never be reported as a
    /// stored-state or database error.
    async fn reject_parent_cycle(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
        parent_id: Uuid,
    ) -> Result<(), AppError> {
        if parent_id == id {
            return Err(AppError::Validation(
                "A location cannot be its own parent".to_string(),
            ));
        }
        let closes_cycle: bool = sqlx::query_scalar(
            r#"
            WITH RECURSIVE ancestors AS (
                SELECT l.id, l.parent_id
                FROM dcim_location l
                WHERE l.id = $1
              UNION ALL
                SELECT l.id, l.parent_id
                FROM dcim_location l
                JOIN ancestors a ON l.id = a.parent_id
            ) CYCLE id SET is_cycle USING path
            SELECT EXISTS (SELECT 1 FROM ancestors WHERE NOT is_cycle AND id = $2)
            "#,
        )
        .bind(parent_id)
        .bind(id)
        .fetch_one(&mut **transaction)
        .await?;
        if closes_cycle {
            return Err(AppError::Validation(
                "Location parent would create a cycle".to_string(),
            ));
        }
        Ok(())
    }

    /// Lock and reload the persisted row the update/delete decisions are made on.
    async fn locked_original(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<LocationRecord>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(location_record_columns!());
        query
            .push(" FROM dcim_location l WHERE l.id = ")
            .push_bind(id)
            .push(" FOR UPDATE");
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock location: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Reload the row this transaction will commit, for the stored response.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<LocationRecord, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(location_record_columns!());
        query
            .push(" FROM dcim_location l WHERE l.id = ")
            .push_bind(id);
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to reload location: {}", e)))?
            .ok_or_else(|| AppError::NotFound("Location not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Insert one location and return the stored row. `lft`/`rght`/`tree_id`/`level`
    /// are NOT NULL Django-MPTT bookkeeping columns we never read; neutral `0`
    /// placeholders satisfy the CHECK (>= 0) constraints. Tags, the owner and the
    /// custom fields of a create stay with their own owners: the payload cannot
    /// express them.
    async fn insert<'e>(
        executor: impl sqlx::Executor<'e, Database = Postgres>,
        new_location: &NewLocation,
    ) -> Result<LocationRecord, AppError> {
        let status = new_location
            .status
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("active");
        let facility = new_location.facility.as_deref().unwrap_or_default();
        let description = new_location.description.as_deref().unwrap_or_default();
        let row = sqlx::query(concat!(
            r#"
            INSERT INTO dcim_location AS l (
                id, custom_field_data, name, slug, description, lft, rght, tree_id,
                level, parent_id, site_id, tenant_id, status, facility, comments,
                owner_id, tags
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, 0, 0, 0, 0, $5, $6, $7, $8, $9, '', $10, '{}')
            RETURNING
            "#,
            location_record_columns!()
        ))
        .bind(new_location.id)
        .bind(&new_location.name)
        .bind(&new_location.slug)
        .bind(description)
        .bind(new_location.parent_id)
        .bind(new_location.site_id)
        .bind(new_location.tenant_id)
        .bind(status)
        .bind(facility)
        .bind(new_location.owner_id)
        .fetch_one(executor)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create location: {}", e)))?;
        Self::parse_row(&row)
    }

    /// The caller's row predicate as a correlated `EXISTS` over the same
    /// `dcim_location` row under the canonical `t` alias, so the shared visibility
    /// columns render unchanged and the joined label scopes keep their own `t`.
    ///
    /// `dcim.location` derives its coarse public policy row from the content-type
    /// registry and declares no attribute keys, so the projection carries no facet
    /// column: only the row id and the constant `object_type` can decide a row,
    /// exactly as the registry states.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        builder.push("EXISTS (SELECT 1 FROM dcim_location t WHERE t.id = l.id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::location_definition()?),
        );
        builder.push(")");
        Ok(())
    }

    /// Push one hydrated label under its scoped alias. A reference the caller may
    /// not read contributes `NULL` while its structural FK id and the location row
    /// stay visible; the alias is also the only expression search and ordering
    /// see. A reference row that no longer exists is covered by the same
    /// `EXISTS`: the location row keeps rendering with no label.
    fn push_label(
        builder: &mut QueryBuilder<Postgres>,
        label: LocationLabel,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let joined = format!("{}.name", label.join_alias());
        let Some(predicate) = visibility else {
            builder.push(format!("{joined} AS {}", label.column_alias()));
            return Ok(());
        };
        let definition = content_type::by_token(label.content_type()).ok_or_else(|| {
            AppError::Internal(format!(
                "Location label content type {} is not registered",
                label.content_type()
            ))
        })?;
        builder.push(format!(
            "CASE WHEN EXISTS (SELECT 1 FROM {} t WHERE t.id = {} AND ",
            label.table(),
            label.fk_column()
        ));
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(format!(
            ") THEN {joined} ELSE NULL END AS {}",
            label.column_alias()
        ));
        Ok(())
    }

    /// The one hydrated-candidate projection: row columns, scoped label aliases,
    /// the joins they read, and every non-search filter plus the caller's row
    /// predicate. The page, its total and an empty page are all built from this
    /// same filtered set.
    fn push_candidates(
        builder: &mut QueryBuilder<Postgres>,
        filter: &LocationFilter<'_>,
        visibility: Option<&VisibilityPredicate>,
        labels: LocationLabelVisibility<'_>,
    ) -> Result<(), AppError> {
        builder.push("SELECT ");
        builder.push(location_record_columns!());
        // The row projection carries no trailing comma, so every label alias adds
        // its own separator — including the first one.
        for (label, label_visibility) in [
            (LocationLabel::Site, labels.site),
            (LocationLabel::Parent, labels.parent),
            (LocationLabel::Tenant, labels.tenant),
        ] {
            builder.push(", ");
            Self::push_label(builder, label, label_visibility)?;
        }
        builder.push(
            r#"
            FROM dcim_location l
            LEFT JOIN dcim_site s ON s.id = l.site_id
            LEFT JOIN dcim_location pl ON pl.id = l.parent_id
            LEFT JOIN tenancy_tenant t ON t.id = l.tenant_id
            "#,
        );

        let mut where_state = WhereState::new();
        push_uuid_in(builder, &mut where_state, "l.site_id", filter.site_ids);
        push_uuid_in(builder, &mut where_state, "l.parent_id", filter.parent_ids);
        push_uuid_in(builder, &mut where_state, "l.tenant_id", filter.tenant_ids);
        push_string_in(builder, &mut where_state, "l.status", filter.status);
        if let Some(predicate) = visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    /// The free-text search runs over the projected row and label aliases only,
    /// so it can neither match nor disclose a reference the caller cannot read.
    fn push_search(builder: &mut QueryBuilder<Postgres>, search: Option<&str>) {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "q.external_id",
                "q.name",
                "q.slug",
                "q.status",
                "q.facility",
                "q.description",
                "q.tags",
                "q.site_name",
                "q.parent_name",
                "q.tenant_name",
            ],
            search,
        );
    }
}

impl LocationRepository for SqlxLocationRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<LocationRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(location_record_columns!());
        builder.push(" FROM dcim_location l WHERE l.id = ");
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load location: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_hydrated(
        &self,
        filter: LocationFilter<'_>,
        limit: Option<u32>,
        offset: Option<u32>,
        visibility: Option<&VisibilityPredicate>,
        labels: LocationLabelVisibility<'_>,
    ) -> Result<(Vec<LocationListItem>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT q.*, COUNT(*) OVER() AS total_count FROM (");
        Self::push_candidates(&mut builder, &filter, visibility, labels)?;
        builder.push(") q");
        Self::push_search(&mut builder, filter.search.as_deref());
        push_order_by(
            &mut builder,
            LOCATION_LIST_COLUMNS,
            filter.sort.as_ref(),
            "q.name",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list locations: {}", e)))?;

        let total: i64 = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read location total_count: {}", e))
            })?,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM (");
                Self::push_candidates(&mut count, &filter, visibility, labels)?;
                count.push(") q");
                Self::push_search(&mut count, filter.search.as_deref());
                count
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|e| AppError::Database(format!("Failed to count locations: {}", e)))?
            }
        };
        let items = rows
            .iter()
            .map(|row| {
                Ok::<LocationListItem, AppError>(LocationListItem {
                    record: Self::parse_row(row)?,
                    site_name: row.try_get("site_name").map_err(|e| {
                        AppError::Database(format!("Failed to read location site_name: {e}"))
                    })?,
                    parent_name: row.try_get("parent_name").map_err(|e| {
                        AppError::Database(format!("Failed to read location parent_name: {e}"))
                    })?,
                    tenant_name: row.try_get("tenant_name").map_err(|e| {
                        AppError::Database(format!("Failed to read location tenant_name: {e}"))
                    })?,
                })
            })
            .collect::<Result<Vec<LocationListItem>, AppError>>()?;
        Ok((items, total))
    }

    async fn list_descendants(
        &self,
        root_id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Vec<LocationRecord>, AppError> {
        // Recursive CTE over parent_id — the MPTT-free tree walk. The row scope is
        // decided on the returned rows, and the root gates the whole answer: a
        // caller that may not read the root learns neither its descendants nor
        // that it has any. Native `CYCLE` terminates on parent_id data that is
        // already cyclic (rows written before the writer guard existed or through
        // direct SQL), so the walk stays finite without a depth cap.
        let mut builder = QueryBuilder::<Postgres>::new(
            r#"
            WITH RECURSIVE subtree AS (
                SELECT "#,
        );
        builder.push(location_record_columns!());
        builder.push(" FROM dcim_location l WHERE l.id = ");
        builder.push_bind(root_id);
        builder.push(
            r#"
                UNION ALL
                SELECT child.id, child.external_id, child.name, child.slug, child.site_id,
                       child.parent_id, child.status, child.tenant_id, child.facility,
                       child.description, child.owner_id, child.tags, child.custom_field_data,
                       child.piping_synced_at
                FROM dcim_location AS child
                JOIN subtree ON child.parent_id = subtree.id
            ) CYCLE id SET is_cycle USING path
            SELECT "#,
        );
        builder.push(location_record_columns!());
        builder.push(" FROM subtree l");
        // `CYCLE` marks the row that closes a pre-existing cycle; it is the same
        // entity already emitted earlier in the walk, so it is excluded here. The
        // reader returns each location once without capping depth or inventing a
        // second traversal.
        builder.push(" WHERE NOT l.is_cycle");
        if let Some(predicate) = visibility {
            builder.push(" AND EXISTS (SELECT 1 FROM dcim_location t WHERE t.id = ");
            builder.push_bind(root_id);
            builder.push(" AND ");
            push_visibility_expr(
                &mut builder,
                predicate,
                &object_ref_visibility_columns(Self::location_definition()?),
            );
            builder.push(") AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        builder.push(" ORDER BY l.name");

        let rows =
            builder.build().fetch_all(&self.pool).await.map_err(|e| {
                AppError::Database(format!("Failed to list location subtree: {}", e))
            })?;

        rows.iter().map(Self::parse_row).collect()
    }

    async fn create(
        &self,
        new_location: &NewLocation,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<LocationRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_location.id,
                Self::projection(),
            )
            .await?;
        // The site is required and the parent and tenant are optional; a create
        // has no preimage, so every supplied reference is one this write attaches.
        Self::authorize_changed_references(
            &mut transaction,
            authorize,
            None,
            new_location.site_id,
            new_location.parent_id,
            new_location.tenant_id,
        )
        .await?;
        // A candidate always has a fresh identity, so this only refuses a payload
        // that names its own generated id as the parent.
        if let Some(parent_id) = new_location.parent_id {
            Self::reject_parent_cycle(&mut transaction, new_location.id, parent_id).await?;
        }
        Self::insert(&mut *transaction, new_location).await?;
        // The insert and its FK/trigger waits can outlive the first decision;
        // replay the stored row's authority and every attached reference.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_location.id,
                Self::projection(),
            )
            .await?;
        Self::authorize_changed_references(
            &mut transaction,
            authorize,
            None,
            new_location.site_id,
            new_location.parent_id,
            new_location.tenant_id,
        )
        .await?;
        let stored = Self::stored_row(&mut transaction, new_location.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateLocation,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<LocationRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::locked_original(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision precedes every data-dependent guard, so an
        // unauthorized caller cannot distinguish a readable row from one whose
        // stored tree would refuse the requested parent.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;

        // The locked preimage stays owned by `original` for every decision and
        // every guard below; the effective values are derived from it without
        // consuming it.
        let original = existing;
        let name = changes
            .name
            .clone()
            .unwrap_or_else(|| original.name.clone());
        let slug = changes
            .slug
            .clone()
            .unwrap_or_else(|| original.slug.clone());
        let site_id = changes.site_id.unwrap_or(original.site_id);
        let status = changes
            .status
            .clone()
            .unwrap_or_else(|| original.status.clone());
        let parent_id = if changes.parent_id.is_some() {
            changes.parent_id
        } else {
            original.parent_id
        };
        let tenant_id = if changes.tenant_id.is_some() {
            changes.tenant_id
        } else {
            original.tenant_id
        };
        let facility = if changes.facility.is_some() {
            changes.facility.clone()
        } else {
            original.facility.clone()
        };
        let description = if changes.description.is_some() {
            changes.description.clone()
        } else {
            original.description.clone()
        };

        // Only a newly attached site/parent/tenant is an actual reference
        // decision: the stored value the payload does not change needs no new
        // right. This precedes the cycle decision so an unreadable parent is
        // answered as denied authority instead of a topology refusal.
        Self::authorize_changed_references(
            &mut transaction,
            authorize,
            Some(&original),
            site_id,
            parent_id,
            tenant_id,
        )
        .await?;
        // A stored parent that the payload keeps needs no cycle decision: the
        // committed edge already satisfies it.
        if let Some(candidate_parent) = parent_id
            && Some(candidate_parent) != original.parent_id
        {
            Self::reject_parent_cycle(&mut transaction, id, candidate_parent).await?;
        }

        let result = sqlx::query(
            r#"
            UPDATE dcim_location
            SET name = $2, slug = $3, site_id = $4, parent_id = $5, status = $6,
                tenant_id = $7, facility = $8, description = $9
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(&slug)
        .bind(site_id)
        .bind(parent_id)
        .bind(&status)
        .bind(tenant_id)
        .bind(facility.clone().unwrap_or_default())
        .bind(description.clone().unwrap_or_default())
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update location: {}", e)))?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Location not found".to_string()));
        }
        // Replay the effective row and any attached reference immediately before
        // commit; the update may have waited on a trigger or row lock.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        Self::authorize_changed_references(
            &mut transaction,
            authorize,
            Some(&original),
            site_id,
            parent_id,
            tenant_id,
        )
        .await?;
        // Only the payload's own columns are written above: tags, the owner, the
        // custom fields and the import metadata belong to other owners and survive
        // this statement untouched.
        let stored = Self::stored_row(&mut transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn bulk_create(
        &self,
        items: &[NewLocation],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkLocationResult, AppError> {
        let mut transaction = self.begin_mutation().await?;
        super::super::bulk_insert::prepare(&mut transaction).await?;
        // Every concrete candidate and every actual reference is decided in this
        // transaction before the first insert. A refusal aborts the batch; insert
        // conflicts keep the per-item error contract.
        for item in items {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    item.id,
                    Self::projection(),
                )
                .await?;
            Self::authorize_changed_references(
                &mut transaction,
                authorize,
                None,
                item.site_id,
                item.parent_id,
                item.tenant_id,
            )
            .await?;
            if let Some(parent_id) = item.parent_id {
                Self::reject_parent_cycle(&mut transaction, item.id, parent_id).await?;
            }
        }
        let result = super::super::bulk_insert::execute_in_transaction(
            &mut transaction,
            items,
            |connection, item| {
                Box::pin(async move {
                    Self::insert(connection, item)
                        .await
                        .map_err(|error| match error {
                            AppError::Validation(_) => error.to_string(),
                            _ => format!("Failed to insert location '{}': {}", item.name, error),
                        })
                })
            },
        )
        .await?;
        // Replay every decision of the candidates this transaction will commit: a
        // candidate rejected by its own savepoint inserted nothing.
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
            Self::authorize_changed_references(
                &mut transaction,
                authorize,
                None,
                item.site_id,
                item.parent_id,
                item.tenant_id,
            )
            .await?;
        }
        transaction.commit().await?;
        Ok(BulkLocationResult {
            created: result.created,
            errors: result.errors,
        })
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        if Self::locked_original(&mut transaction, id).await?.is_none() {
            return Err(AppError::NotFound(format!("Location '{id}' not found")));
        }
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        // Inbound references block the delete (no detach, no cascade): the shared
        // guard raises the canonical DeleteBlocked details, and an empty location
        // detaches only its own custom-field secret consumers.
        let deleted = super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_location",
            id,
        )
        .await?;
        if deleted == 0 {
            return Err(AppError::NotFound(format!("Location '{id}' not found")));
        }
        // The guard scans and locks referencing rows after the first decision;
        // re-authorize the same identity immediately before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
