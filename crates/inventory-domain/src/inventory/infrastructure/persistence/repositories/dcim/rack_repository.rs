//! Rack repository — scoped collection/detail reads and the canonical Rack writer.
//!
//! The collection read is filtered by the caller's typed Inventory row predicate,
//! and each hydrated label (site, tenant, rack role, rack group) is only rendered
//! for a row the caller may read: an unreadable reference contributes no name
//! while its structural id and the rack row stay visible. The projected label
//! aliases are the only expressions the search and the ordering see.
//!
//! Every write runs in one READ COMMITTED transaction that decides the locked
//! original row and the effective candidate through the canonical authorizer on
//! the same connection that holds the row and reference locks. A newly attached
//! site/tenant/rack role/rack group is decided `Read` on its own persisted
//! projection, and every decision is replayed after the statement and before
//! commit.

use std::collections::HashSet;

use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::super::list_query::{
    ListColumn, SortSpec, push_id_filter, push_order_by, push_search_ilike, push_string_in,
    push_uuid_in,
};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::shared::list_query::WhereState;
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// Canonical content-type token of a rack row.
pub const RACK_CONTENT_TYPE: &str = "dcim.rack";

/// Content types of the references a Rack collection hydrates. Each one is its
/// own row authority: the rack's structural id stays visible, the name does not.
pub const RACK_SITE_LABEL_CONTENT_TYPE: &str = "dcim.site";
pub const RACK_TENANT_LABEL_CONTENT_TYPE: &str = "tenancy.tenant";
pub const RACK_ROLE_LABEL_CONTENT_TYPE: &str = "dcim.rackrole";
pub const RACK_GROUP_LABEL_CONTENT_TYPE: &str = "dcim.rackgroup";

/// The caller's read scope for each hydrated Rack label.
///
/// `None` means the caller may read every referenced row; `Some(predicate)`
/// renders the label only for a reference that predicate admits. The rack row,
/// its total and every structural FK id are never decided here.
#[derive(Debug, Clone, Copy, Default)]
pub struct RackLabelVisibility<'a> {
    pub site: Option<&'a VisibilityPredicate>,
    pub tenant: Option<&'a VisibilityPredicate>,
    pub rack_role: Option<&'a VisibilityPredicate>,
    pub rack_group: Option<&'a VisibilityPredicate>,
}

pub const RACK_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "q.name", "inventory.racks.columns.name"),
    // The sort key of a hydrated label is the projected alias, not the joined
    // column: a reference the caller may not read contributes `NULL`, so the
    // ordering never compares a name the caller cannot see.
    ListColumn::fk_filter(
        "group",
        "group_name",
        "group_id",
        "r.group_id",
        "rackGroups",
        "inventory.racks.columns.group",
    ),
    ListColumn::enum_filter(
        "status",
        "q.status",
        "r.status",
        "inventory.racks.columns.status",
    ),
    ListColumn::fk_filter(
        "site",
        "site_name",
        "site_id",
        "r.site_id",
        "sites",
        "inventory.racks.columns.site",
    ),
    ListColumn::fk_filter(
        "tenant",
        "tenant_name",
        "tenant_id",
        "r.tenant_id",
        "tenants",
        "inventory.racks.columns.tenant",
    ),
    ListColumn::fk_filter(
        "rack_role",
        "rack_role_name",
        "role_id",
        "r.role_id",
        "rackRoles",
        "inventory.racks.columns.rackRole",
    ),
    ListColumn::sortable(
        "rack_type",
        "q.form_factor",
        "inventory.racks.columns.rackType",
    ),
    ListColumn::sortable(
        "facility_id",
        "q.facility_id",
        "inventory.racks.columns.facilityId",
    ),
    ListColumn::sortable("serial", "q.serial", "inventory.racks.columns.serial"),
    ListColumn::sortable(
        "asset_tag",
        "q.asset_tag",
        "inventory.racks.columns.assetTag",
    ),
    ListColumn::sortable("width", "q.width", "inventory.racks.columns.width"),
    ListColumn::sortable("u_height", "q.u_height", "inventory.racks.columns.uHeight"),
    ListColumn::sortable(
        "outer_width",
        "q.outer_width",
        "inventory.racks.columns.outerWidth",
    ),
    ListColumn::sortable(
        "outer_depth",
        "q.outer_depth",
        "inventory.racks.columns.outerDepth",
    ),
    ListColumn::enum_filter(
        "desc_units",
        "q.desc_units",
        "r.desc_units::text",
        "inventory.racks.columns.descUnits",
    ),
];

/// One hydrated Rack label reference.
#[derive(Debug, Clone, Copy)]
enum RackLabel {
    Site,
    Tenant,
    RackRole,
    RackGroup,
}

impl RackLabel {
    fn content_type(self) -> &'static str {
        match self {
            Self::Site => RACK_SITE_LABEL_CONTENT_TYPE,
            Self::Tenant => RACK_TENANT_LABEL_CONTENT_TYPE,
            Self::RackRole => RACK_ROLE_LABEL_CONTENT_TYPE,
            Self::RackGroup => RACK_GROUP_LABEL_CONTENT_TYPE,
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::Site => "dcim_site",
            Self::Tenant => "tenancy_tenant",
            Self::RackRole => "dcim_rackrole",
            Self::RackGroup => "dcim_rackgroup",
        }
    }

    fn join_alias(self) -> &'static str {
        match self {
            Self::Site => "s",
            Self::Tenant => "tn",
            Self::RackRole => "rr",
            Self::RackGroup => "rg",
        }
    }

    /// The projected column the search and the ordering read. It is never the
    /// joined table's raw name: a hidden reference projects `NULL` here.
    fn column_alias(self) -> &'static str {
        match self {
            Self::Site => "site_name",
            Self::Tenant => "tenant_name",
            Self::RackRole => "rack_role_name",
            Self::RackGroup => "group_name",
        }
    }

    fn fk_column(self) -> &'static str {
        match self {
            Self::Site => "r.site_id",
            Self::Tenant => "r.tenant_id",
            Self::RackRole => "r.role_id",
            Self::RackGroup => "r.group_id",
        }
    }
}

/// The one `dcim_rack` row projection. Every query aliases the row as `r`, the
/// `integer`/`float8` casts are load-bearing (SMALLINT/NUMERIC do not decode into
/// i32/f64), and the `RETURNING` of the insert reuses it through the same alias.
macro_rules! rack_record_columns {
    () => {
        r#"
    r.id, r.name, r.site_id, r.group_id, r.status, r.facility_id, r.tenant_id,
    r.role_id, r.serial, r.asset_tag, r.form_factor,
    r.width::integer AS width,
    r.u_height::integer AS u_height,
    r.desc_units,
    r.outer_width::integer AS outer_width,
    r.outer_depth::integer AS outer_depth,
    r.cooling_capability,
    r.cooling_capacity::float8 AS cooling_capacity
"#
    };
}

/// Minimal representation of a `dcim_rack` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct RackRecord {
    pub cooling_capability: Option<String>,
    pub cooling_capacity: Option<f64>,
    pub id: Uuid,
    pub name: String,
    pub site_id: Uuid,
    pub group_id: Option<Uuid>,
    pub status: String,
    pub facility_id: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub rack_role_id: Option<Uuid>,
    pub serial: Option<String>,
    pub asset_tag: Option<String>,
    pub type_: Option<String>,
    pub width: Option<i32>,
    pub u_height: Option<i32>,
    pub desc_units: bool,
    pub outer_width: Option<i32>,
    pub outer_depth: Option<i32>,
}

/// Hydrated list row for `dcim_rack` — includes site/tenant/role names resolved
/// via LEFT JOIN for the collection list endpoint.
#[derive(Debug, Clone)]
pub struct RackListItem {
    pub record: RackRecord,
    pub group_name: Option<String>,
    pub site_name: Option<String>,
    pub tenant_name: Option<String>,
    pub rack_role_name: Option<String>,
}

/// Input for creating a new `dcim_rack` row.
#[derive(Debug, Clone)]
pub struct NewRack {
    pub cooling_capability: Option<String>,
    pub cooling_capacity: Option<f64>,
    pub id: Uuid,
    pub name: String,
    pub site_id: Uuid,
    pub group_id: Option<Uuid>,
    pub status: Option<String>,
    pub facility_id: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub rack_role_id: Option<Uuid>,
    pub serial: Option<String>,
    pub asset_tag: Option<String>,
    pub type_: Option<String>,
    pub width: Option<i32>,
    pub u_height: Option<i32>,
    pub desc_units: Option<bool>,
    pub outer_width: Option<i32>,
    pub outer_depth: Option<i32>,
}

/// Fields that may be updated on an existing `dcim_rack` row.
#[derive(Debug, Clone)]
pub struct UpdateRack {
    pub cooling_capability: Option<Option<String>>,
    pub cooling_capacity: Option<Option<f64>>,
    pub group_id: Option<Option<Uuid>>,
    pub name: Option<String>,
    pub site_id: Option<Uuid>,
    pub status: Option<String>,
    pub facility_id: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub rack_role_id: Option<Uuid>,
    pub serial: Option<String>,
    pub asset_tag: Option<String>,
    pub type_: Option<String>,
    pub width: Option<i32>,
    pub u_height: Option<i32>,
    pub desc_units: Option<bool>,
    pub outer_width: Option<i32>,
    pub outer_depth: Option<i32>,
}

/// Result of a bulk-create operation.
#[derive(Debug, Clone)]
pub struct BulkRackResult {
    pub created: Vec<RackRecord>,
    pub errors: Vec<String>,
}

/// Rack list filter. Multi-value FK fields are `Vec<Uuid>` where an empty vector
/// means "no filter" and a non-empty vector emits `col IN (…)`. `status` is a
/// multi-value string filter. `sort` carries an already-allowlist-validated
/// [`SortSpec`].
#[derive(Debug, Clone, Default)]
pub struct RackFilter {
    pub group_id: Vec<Uuid>,
    pub ids: Option<Vec<Uuid>>,
    pub search: Option<String>,
    pub site_id: Vec<Uuid>,
    pub location_id: Vec<Uuid>,
    pub role_id: Vec<Uuid>,
    pub tenant_id: Vec<Uuid>,
    pub status: Vec<String>,
    pub desc_units: Vec<String>,
    pub sort: Option<SortSpec>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait RackRepository: Send + Sync {
    /// The one Rack read. `visibility` is the caller's typed Inventory row
    /// predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<RackRecord>, AppError>;
    /// Hydrated collection read. `visibility` scopes the rows (and therefore the
    /// page, its total and an empty page); `labels` scopes each joined name
    /// independently of the rack row.
    async fn list_hydrated(
        &self,
        filter: RackFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        visibility: Option<&VisibilityPredicate>,
        labels: RackLabelVisibility<'_>,
    ) -> Result<(Vec<RackListItem>, i64), AppError>;
    /// Insert one rack, decided by the canonical authorizer on the candidate row
    /// and on every actual reference it attaches.
    async fn create(
        &self,
        new_rack: &NewRack,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<RackRecord, AppError>;
    /// Replace the payload's own columns on the locked row. Tags, owner, custom
    /// fields and the import metadata belong to other owners and are never reset
    /// here.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateRack,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<RackRecord>, AppError>;
    /// Atomic-authorization bulk insert: every concrete candidate and every
    /// actual reference is decided before the first insert in the same
    /// transaction. A refusal rolls the whole batch back; an insert conflict keeps
    /// the existing per-item error contract.
    async fn bulk_create(
        &self,
        items: &[NewRack],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkRackResult, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxRackRepository {
    pool: PgPool,
}

impl SqlxRackRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn map_write_error(error: sqlx::Error) -> AppError {
        crate::errors::classify_sqlx_error_owned(error)
    }

    fn rack_definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(RACK_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("Rack content type is not registered".into()))
    }

    /// The exact policy projection: `dcim.rack` is a registered coarse public
    /// type, so its closed projection is the `object_type` discriminator and the
    /// registry declares no additional attribute keys. The locked original, the
    /// effective candidate and the stored response project identically.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": RACK_CONTENT_TYPE })
    }

    /// The one canonical Rack write transaction. Isolation and the shared
    /// membership/graph locks match every other native Inventory writer, so the
    /// request decides against authority that is current when its row and
    /// reference locks are granted.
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
        original: Option<&RackRecord>,
        site_id: Uuid,
        group_id: Option<Uuid>,
        tenant_id: Option<Uuid>,
        rack_role_id: Option<Uuid>,
    ) -> Result<(), AppError> {
        let changed =
            |previous: Option<Uuid>, value: Option<Uuid>| original.is_none() || previous != value;
        if changed(original.map(|row| row.site_id), Some(site_id)) {
            Self::authorize_reference(
                transaction,
                authorize,
                RACK_SITE_LABEL_CONTENT_TYPE,
                site_id,
                "site_id",
            )
            .await?;
        }
        if let Some(id) = tenant_id
            && changed(original.and_then(|row| row.tenant_id), Some(id))
        {
            Self::authorize_reference(
                transaction,
                authorize,
                RACK_TENANT_LABEL_CONTENT_TYPE,
                id,
                "tenant_id",
            )
            .await?;
        }
        if let Some(id) = rack_role_id
            && changed(original.and_then(|row| row.rack_role_id), Some(id))
        {
            Self::authorize_reference(
                transaction,
                authorize,
                RACK_ROLE_LABEL_CONTENT_TYPE,
                id,
                "rack_role_id",
            )
            .await?;
        }
        if let Some(id) = group_id
            && changed(original.and_then(|row| row.group_id), Some(id))
        {
            Self::authorize_reference(
                transaction,
                authorize,
                RACK_GROUP_LABEL_CONTENT_TYPE,
                id,
                "group_id",
            )
            .await?;
        }
        Ok(())
    }

    /// Lock and reload the persisted row the update/delete decisions are made on.
    async fn locked_original(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<RackRecord>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(rack_record_columns!());
        query
            .push(" FROM dcim_rack r WHERE r.id = ")
            .push_bind(id)
            .push(" FOR UPDATE");
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock rack: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Reload the row this transaction will commit, for the stored response.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<RackRecord, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(rack_record_columns!());
        query.push(" FROM dcim_rack r WHERE r.id = ").push_bind(id);
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to reload rack: {}", e)))?
            .ok_or_else(|| AppError::NotFound("Rack not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// The caller's row predicate as a correlated `EXISTS` over the same
    /// `dcim_rack` row under the canonical `t` alias, so the shared visibility
    /// columns render unchanged and the joined label scopes keep their own `t`.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        builder.push("EXISTS (SELECT 1 FROM dcim_rack t WHERE t.id = r.id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::rack_definition()?),
        );
        builder.push(")");
        Ok(())
    }

    /// Push one hydrated label under its scoped alias. A reference the caller may
    /// not read contributes `NULL` while its structural FK id and the rack row
    /// stay visible; the alias is also the only expression search and ordering
    /// see. A reference row that no longer exists is covered by the same
    /// `EXISTS`: the rack row keeps rendering with no label.
    fn push_label(
        builder: &mut QueryBuilder<Postgres>,
        label: RackLabel,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let joined = format!("{}.name", label.join_alias());
        let Some(predicate) = visibility else {
            builder.push(format!("{joined} AS {}", label.column_alias()));
            return Ok(());
        };
        let definition = content_type::by_token(label.content_type()).ok_or_else(|| {
            AppError::Internal(format!(
                "Rack label content type {} is not registered",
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
        filter: &RackFilter,
        visibility: Option<&VisibilityPredicate>,
        labels: RackLabelVisibility<'_>,
    ) -> Result<(), AppError> {
        builder.push("SELECT ");
        builder.push(rack_record_columns!());
        for (label, label_visibility) in [
            (RackLabel::Site, labels.site),
            (RackLabel::Tenant, labels.tenant),
            (RackLabel::RackRole, labels.rack_role),
            (RackLabel::RackGroup, labels.rack_group),
        ]
        .into_iter()
        {
            builder.push(", ");
            Self::push_label(builder, label, label_visibility)?;
        }
        builder.push(
            r#"
            FROM dcim_rack r
            LEFT JOIN dcim_site s ON s.id = r.site_id
            LEFT JOIN tenancy_tenant tn ON tn.id = r.tenant_id
            LEFT JOIN dcim_rackrole rr ON rr.id = r.role_id
            LEFT JOIN dcim_rackgroup rg ON rg.id = r.group_id
            "#,
        );

        let mut where_state = WhereState::new();
        push_id_filter(builder, &mut where_state, "r.id", filter.ids.as_deref());
        push_uuid_in(builder, &mut where_state, "r.site_id", &filter.site_id);
        push_uuid_in(builder, &mut where_state, "r.group_id", &filter.group_id);
        push_uuid_in(
            builder,
            &mut where_state,
            "r.location_id",
            &filter.location_id,
        );
        push_uuid_in(builder, &mut where_state, "r.role_id", &filter.role_id);
        push_uuid_in(builder, &mut where_state, "r.tenant_id", &filter.tenant_id);
        push_string_in(builder, &mut where_state, "r.status", &filter.status);
        push_string_in(
            builder,
            &mut where_state,
            "r.desc_units::text",
            &filter.desc_units,
        );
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
                "q.name",
                "q.status",
                "q.facility_id",
                "q.serial",
                "q.asset_tag",
                "q.form_factor",
                "q.site_name",
                "q.tenant_name",
                "q.rack_role_name",
                "q.group_name",
            ],
            search,
        );
    }

    fn parse_row(row: &PgRow) -> Result<RackRecord, AppError> {
        Ok(RackRecord {
            cooling_capability: row.try_get("cooling_capability")?,
            cooling_capacity: row.try_get("cooling_capacity")?,
            group_id: row
                .try_get("group_id")
                .map_err(|e| AppError::Database(format!("Failed to read rack group_id: {e}")))?,
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read rack id: {}", e)))?,
            name: row
                .try_get("name")
                .map_err(|e| AppError::Database(format!("Failed to read rack name: {}", e)))?,
            site_id: row
                .try_get("site_id")
                .map_err(|e| AppError::Database(format!("Failed to read rack site_id: {}", e)))?,
            status: row
                .try_get("status")
                .map_err(|e| AppError::Database(format!("Failed to read rack status: {}", e)))?,
            facility_id: row
                .try_get::<Option<String>, _>("facility_id")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read rack facility_id: {}", e))
                })?,
            tenant_id: row
                .try_get::<Option<Uuid>, _>("tenant_id")
                .map_err(|e| AppError::Database(format!("Failed to read rack tenant_id: {}", e)))?,
            rack_role_id: row
                .try_get::<Option<Uuid>, _>("role_id")
                .map_err(|e| AppError::Database(format!("Failed to read rack role_id: {}", e)))?,
            serial: row
                .try_get::<Option<String>, _>("serial")
                .map_err(|e| AppError::Database(format!("Failed to read rack serial: {}", e)))?,
            asset_tag: row
                .try_get::<Option<String>, _>("asset_tag")
                .map_err(|e| AppError::Database(format!("Failed to read rack asset_tag: {}", e)))?,
            type_: row
                .try_get::<Option<String>, _>("form_factor")
                .map_err(|e| AppError::Database(format!("Failed to read rack type: {}", e)))?,
            width: row
                .try_get::<Option<i32>, _>("width")
                .map_err(|e| AppError::Database(format!("Failed to read rack width: {}", e)))?,
            u_height: row
                .try_get::<Option<i32>, _>("u_height")
                .map_err(|e| AppError::Database(format!("Failed to read rack u_height: {}", e)))?,
            desc_units: row.try_get("desc_units").map_err(|e| {
                AppError::Database(format!("Failed to read rack desc_units: {}", e))
            })?,
            outer_width: row.try_get::<Option<i32>, _>("outer_width").map_err(|e| {
                AppError::Database(format!("Failed to read rack outer_width: {}", e))
            })?,
            outer_depth: row.try_get::<Option<i32>, _>("outer_depth").map_err(|e| {
                AppError::Database(format!("Failed to read rack outer_depth: {}", e))
            })?,
        })
    }

    async fn insert<'e>(
        executor: impl sqlx::Executor<'e, Database = Postgres>,
        new_rack: &NewRack,
    ) -> Result<RackRecord, AppError> {
        crate::inventory::domain::dcim::cooling::validate_rack_cooling(
            new_rack.cooling_capability.as_deref(),
            new_rack.cooling_capacity,
        )?;
        let status = new_rack
            .status
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("active");

        // Match the native template factory and NetBox RackBase creation defaults.
        let serial = new_rack.serial.as_deref().unwrap_or_default();
        let width = new_rack.width.unwrap_or(19);
        let u_height = new_rack.u_height.unwrap_or(42);
        let row = sqlx::query(concat!(
            r#"
            INSERT INTO dcim_rack AS r (
                id, name, site_id, status, facility_id, tenant_id, role_id,
                serial, asset_tag, form_factor, width, u_height, desc_units, outer_width, outer_depth,
                custom_field_data, comments, description, starting_unit, tags, group_id, cooling_capability, cooling_capacity
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                    '{}'::jsonb, '', '', 1, '{}', $16, $17, $18)
            RETURNING
            "#,
            rack_record_columns!()
        ))
        .bind(new_rack.id)
        .bind(&new_rack.name)
        .bind(new_rack.site_id)
        .bind(status)
        .bind(new_rack.facility_id.as_deref())
        .bind(new_rack.tenant_id)
        .bind(new_rack.rack_role_id)
        .bind(serial)
        .bind(new_rack.asset_tag.as_deref())
        .bind(new_rack.type_.as_deref())
        .bind(width)
        .bind(u_height)
        .bind(new_rack.desc_units.unwrap_or(false))
        .bind(new_rack.outer_width)
        .bind(new_rack.outer_depth)
        .bind(new_rack.group_id)
        .bind(&new_rack.cooling_capability)
        .bind(new_rack.cooling_capacity)
        .fetch_one(executor)
        .await
        .map_err(Self::map_write_error)?;
        Self::parse_row(&row)
    }
}

impl RackRepository for SqlxRackRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<RackRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(rack_record_columns!());
        builder.push(" FROM dcim_rack r WHERE r.id = ");
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load rack: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_hydrated(
        &self,
        filter: RackFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        visibility: Option<&VisibilityPredicate>,
        labels: RackLabelVisibility<'_>,
    ) -> Result<(Vec<RackListItem>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT q.*, COUNT(*) OVER() AS total_count FROM (");
        Self::push_candidates(&mut builder, &filter, visibility, labels)?;
        builder.push(") q");
        Self::push_search(&mut builder, filter.search.as_deref());
        push_order_by(
            &mut builder,
            RACK_COLUMNS,
            filter.sort.as_ref(),
            "q.name ASC, q.id",
        );
        if filter.sort.is_some() {
            builder.push(", q.id");
        }
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list racks hydrated: {}", e)))?;

        let total: i64 = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read rack total_count: {}", e))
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
                    .map_err(|e| AppError::Database(format!("Failed to count racks: {}", e)))?
            }
        };
        let items = rows
            .iter()
            .map(|row| {
                Ok::<RackListItem, AppError>(RackListItem {
                    record: Self::parse_row(row)?,
                    group_name: row.try_get("group_name").map_err(|e| {
                        AppError::Database(format!("Failed to read rack group_name: {e}"))
                    })?,
                    site_name: row.try_get("site_name").map_err(|e| {
                        AppError::Database(format!("Failed to read rack site_name: {e}"))
                    })?,
                    tenant_name: row.try_get("tenant_name").map_err(|e| {
                        AppError::Database(format!("Failed to read rack tenant_name: {e}"))
                    })?,
                    rack_role_name: row.try_get("rack_role_name").map_err(|e| {
                        AppError::Database(format!("Failed to read rack rack_role_name: {e}"))
                    })?,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_rack: &NewRack,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<RackRecord, AppError> {
        // A create candidate is the whole row, so its cooling state is already
        // the effective one.
        crate::inventory::domain::dcim::cooling::validate_rack_cooling(
            new_rack.cooling_capability.as_deref(),
            new_rack.cooling_capacity,
        )?;
        let mut transaction = self.begin_mutation().await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_rack.id,
                Self::projection(),
            )
            .await?;
        // The site is required and the tenant, rack role and rack group are
        // optional; a create has no preimage, so every supplied reference is one
        // this write attaches.
        Self::authorize_changed_references(
            &mut transaction,
            authorize,
            None,
            new_rack.site_id,
            new_rack.group_id,
            new_rack.tenant_id,
            new_rack.rack_role_id,
        )
        .await?;
        Self::insert(&mut *transaction, new_rack).await?;
        // The insert and its FK/trigger waits can outlive the first decision;
        // replay the stored row's authority and every attached reference.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_rack.id,
                Self::projection(),
            )
            .await?;
        Self::authorize_changed_references(
            &mut transaction,
            authorize,
            None,
            new_rack.site_id,
            new_rack.group_id,
            new_rack.tenant_id,
            new_rack.rack_role_id,
        )
        .await?;
        let stored = Self::stored_row(&mut transaction, new_rack.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateRack,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<RackRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::locked_original(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision precedes every stored-state guard, so an
        // unauthorized caller cannot distinguish a readable row from one whose
        // stored cooling bytes are invalid.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        // The patch and the stored row together are the effective cooling state,
        // so the codec validates that state under the row lock instead of the
        // stale payload-only copy the route parsed.
        let original = existing.clone();
        let cooling_capability = changes
            .cooling_capability
            .clone()
            .unwrap_or_else(|| existing.cooling_capability.clone());
        let cooling_capacity = changes
            .cooling_capacity
            .unwrap_or(existing.cooling_capacity);
        crate::inventory::domain::dcim::cooling::validate_rack_cooling(
            cooling_capability.as_deref(),
            cooling_capacity,
        )?;

        let name = changes.name.clone().unwrap_or(existing.name);
        let site_id = changes.site_id.unwrap_or(existing.site_id);
        let group_id = changes.group_id.unwrap_or(existing.group_id);
        let status = changes.status.clone().unwrap_or(existing.status);
        let desc_units = changes.desc_units.unwrap_or(existing.desc_units);
        let facility_id = if changes.facility_id.is_some() {
            changes.facility_id.clone()
        } else {
            existing.facility_id
        };
        let tenant_id = if changes.tenant_id.is_some() {
            changes.tenant_id
        } else {
            existing.tenant_id
        };
        let rack_role_id = if changes.rack_role_id.is_some() {
            changes.rack_role_id
        } else {
            existing.rack_role_id
        };
        let serial = if changes.serial.is_some() {
            changes.serial.clone()
        } else {
            existing.serial
        };
        let asset_tag = if changes.asset_tag.is_some() {
            changes.asset_tag.clone()
        } else {
            existing.asset_tag
        };
        let type_ = if changes.type_.is_some() {
            changes.type_.clone()
        } else {
            existing.type_
        };
        let width = if changes.width.is_some() {
            changes.width
        } else {
            existing.width
        };
        let u_height = if changes.u_height.is_some() {
            changes.u_height
        } else {
            existing.u_height
        };
        let outer_width = if changes.outer_width.is_some() {
            changes.outer_width
        } else {
            existing.outer_width
        };
        let outer_depth = if changes.outer_depth.is_some() {
            changes.outer_depth
        } else {
            existing.outer_depth
        };

        // Only a newly attached site/tenant/rack role/rack group is an actual
        // reference decision: the stored value the payload does not change needs
        // no new right.
        Self::authorize_changed_references(
            &mut transaction,
            authorize,
            Some(&original),
            site_id,
            group_id,
            tenant_id,
            rack_role_id,
        )
        .await?;

        let result = sqlx::query(
            r#"
            UPDATE dcim_rack
            SET name = $2, site_id = $3, status = $4, facility_id = $5,
                tenant_id = $6, role_id = $7, serial = $8, asset_tag = $9,
                form_factor = $10, width = $11, u_height = $12, desc_units = $13,
                outer_width = $14, outer_depth = $15, group_id = $16,
                cooling_capability = CASE WHEN $17 THEN $18 ELSE cooling_capability END,
                cooling_capacity = CASE WHEN $19 THEN $20 ELSE cooling_capacity END
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(site_id)
        .bind(&status)
        .bind(facility_id.as_deref())
        .bind(tenant_id)
        .bind(rack_role_id)
        .bind(serial.as_deref())
        .bind(asset_tag.as_deref())
        .bind(type_.as_deref())
        .bind(width)
        .bind(u_height)
        .bind(desc_units)
        .bind(outer_width)
        .bind(outer_depth)
        .bind(group_id)
        .bind(changes.cooling_capability.is_some())
        .bind(cooling_capability.as_deref())
        .bind(changes.cooling_capacity.is_some())
        .bind(cooling_capacity)
        .execute(&mut *transaction)
        .await
        .map_err(Self::map_write_error)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Rack not found".to_string()));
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
            group_id,
            tenant_id,
            rack_role_id,
        )
        .await?;
        // Only the payload's own columns are written above: tags, the owner, the
        // custom fields, the location and the import metadata belong to other
        // owners and survive this statement untouched.
        let stored = Self::stored_row(&mut transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn bulk_create(
        &self,
        items: &[NewRack],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkRackResult, AppError> {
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
                item.group_id,
                item.tenant_id,
                item.rack_role_id,
            )
            .await?;
        }
        let result = super::super::bulk_insert::execute_in_transaction(
            &mut transaction,
            items,
            |connection, item| {
                Box::pin(async move {
                    // A cooling state outside the codec stays a per-item error, as
                    // before: the sibling candidates are still attempted.
                    Self::insert(connection, item)
                        .await
                        .map_err(|error| match error {
                            AppError::Validation(_) => error.to_string(),
                            _ => format!("Failed to insert rack '{}': {}", item.name, error),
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
                item.group_id,
                item.tenant_id,
                item.rack_role_id,
            )
            .await?;
        }
        transaction.commit().await?;
        Ok(BulkRackResult {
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
        // The DELETE contract for this entity advertises 404; deleting an absent
        // row must not silently answer 204.
        if Self::locked_original(&mut transaction, id).await?.is_none() {
            return Err(AppError::NotFound(format!("Rack '{id}' not found")));
        }
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        // Inbound physical references block the delete (no detach, no cascade);
        // the shared guard raises the canonical DeleteBlocked details, and an
        // empty rack detaches only its own custom-field secret consumers.
        let deleted = super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_rack",
            id,
        )
        .await?;
        if deleted == 0 {
            return Err(AppError::NotFound(format!("Rack '{id}' not found")));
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
