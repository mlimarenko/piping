//! VLAN repository — full CRUD over `ipam_vlan`.
//!
//! Reads carry the caller's typed Inventory row predicate, so the page, its
//! total, an empty page and the detail describe one visible set. The hydrated
//! site and tenant labels are decided by their own classes, so a readable VLAN
//! row never renders a label the caller cannot read. Every mutation is decided
//! by [`InventoryMutationAuthorizer`] on the effective candidate or on the
//! locked persisted row inside the one write transaction that applies it.
//!
//! `vid` is the stored `smallint` network identifier with the table's own
//! `vid >= 0` check as its only rule: the payload writes it as given and the
//! response returns it as stored. There is no `1..=4094` domain here and no
//! normalisation of a value the database refuses.
//!
//! `ipam_vlan` also carries `custom_field_data`, `comments`, `tags`,
//! `owner_id`, `external_id`, `piping_synced_at` and the QinQ pair
//! (`qinq_role`, `qinq_svlan_id`) outside the REST payload. Those columns belong
//! to other owners and are written only by their own paths: the statements below
//! name the payload's columns explicitly, so a payload write cannot reset them.
//!
//! `ipam_vlan` has inbound references from `dcim_interface` (untagged, tagged
//! and QinQ service VLAN), `virtualization_vminterface` (the same three),
//! `ipam_prefix` and `ipam_vlan.qinq_svlan_id`, and
//! `wireless_wirelesslan.vlan_id`. They are `NO ACTION`/`RESTRICT` foreign keys:
//! the delete guard reports a real inbound block instead of detaching,
//! cascading or cleaning up any of them.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_id_filter, push_order_by, push_search_ilike,
    push_string_in, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

/// Canonical content-type token of a VLAN row.
pub const VLAN_CONTENT_TYPE: &str = "ipam.vlan";

/// Canonical content type of the optional site reference.
pub const VLAN_SITE_REFERENCE_CONTENT_TYPE: &str = "dcim.site";

/// Canonical content type of the optional VLAN-group reference.
pub const VLAN_GROUP_REFERENCE_CONTENT_TYPE: &str = "ipam.vlangroup";

/// Canonical content type of the optional tenant reference.
pub const VLAN_TENANT_REFERENCE_CONTENT_TYPE: &str = "tenancy.tenant";

/// Canonical content type of the optional VLAN-role reference.
pub const VLAN_ROLE_REFERENCE_CONTENT_TYPE: &str = "ipam.role";

/// The sortable/filterable columns of one VLAN page.
///
/// Ordering names the candidate projection aliases of the `q` subquery, so a
/// sort key can only read a value the row projection already decided — never the
/// joined site or tenant name of a row the caller may not read. The UUID filters
/// run inside the candidate set, where the VLAN row alias `a` is in scope.
pub const VLAN_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("vid", "q.vid", "inventory.vlans.columns.vid"),
    ListColumn::sortable("name", "q.name", "inventory.vlans.columns.name"),
    ListColumn::enum_filter(
        "status",
        "q.status",
        "a.status",
        "inventory.vlans.columns.status",
    ),
    ListColumn::fk_filter(
        "site",
        "q.site_name",
        "site_id",
        "a.site_id",
        "sites",
        "inventory.vlans.columns.site",
    ),
    ListColumn::fk_filter(
        "tenant",
        "q.tenant_name",
        "tenant_id",
        "a.tenant_id",
        "tenants",
        "inventory.vlans.columns.tenant",
    ),
];

/// The row projection shared by the detail read, the list candidate set, the
/// locked preimage and the stored result of a write. The label expressions of
/// the collection append to this same list, so a column added here reaches every
/// reader at once.
const ROW_COLUMNS: &str = "a.id, a.vid::integer AS vid, a.name, a.status, a.site_id, \
     a.group_id, a.tenant_id, a.role_id, a.description";

/// The row source: the VLAN row and the two outgoing references whose labels the
/// collection hydrates.
const ROW_SOURCE: &str = " FROM ipam_vlan a \
     LEFT JOIN dcim_site s ON s.id = a.site_id \
     LEFT JOIN tenancy_tenant tn ON tn.id = a.tenant_id";

/// Representation of an `ipam_vlan` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct VlanRecord {
    pub id: Uuid,
    pub vid: i32,
    pub name: String,
    pub status: String,
    pub site_id: Option<Uuid>,
    pub group_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub description: Option<String>,
}

/// Hydrated list row for `ipam_vlan` — includes the site and tenant names
/// resolved for the collection list endpoint, each decided by its own class
/// scope.
#[derive(Debug, Clone)]
pub struct VlanListItem {
    pub record: VlanRecord,
    pub site_name: Option<String>,
    pub tenant_name: Option<String>,
}

/// Input for creating a new `ipam_vlan` row.
#[derive(Debug, Clone)]
pub struct NewVlan {
    pub id: Uuid,
    pub vid: i32,
    pub name: String,
    pub status: Option<String>,
    pub site_id: Option<Uuid>,
    pub group_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub description: Option<String>,
}

/// Fields that may be updated on an existing `ipam_vlan` row.
///
/// Every field treats an absent value — and, since the public payload has no
/// documented explicit-clear for them, an explicit `null` — as an omission; the
/// stored value stays. `status` keeps its create-time `active` default only when
/// it is absent from a create.
#[derive(Debug, Clone)]
pub struct UpdateVlan {
    pub vid: Option<i32>,
    pub name: Option<String>,
    pub status: Option<String>,
    pub site_id: Option<Uuid>,
    pub group_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub description: Option<String>,
}

/// Selection, paging and ordering for the VLAN collection, plus the caller's
/// typed Inventory row predicate and the two label scopes of the collection.
pub struct VlanListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub ids: Option<Vec<Uuid>>,
    pub search: Option<String>,
    pub site_ids: &'a [Uuid],
    pub group_ids: &'a [Uuid],
    pub tenant_ids: &'a [Uuid],
    pub vid: Option<i32>,
    pub status: Vec<String>,
    pub sort: Option<SortSpec>,
    pub visibility: Option<&'a VisibilityPredicate>,
    pub labels: VlanLabelVisibility<'a>,
}

/// The label scopes of one VLAN collection read.
///
/// `None` means the caller may read every row of that class; `Some(predicate)`
/// renders the name only for a referenced row that predicate admits. The VLAN
/// row, its total and every structural FK id are never decided here.
#[derive(Debug, Clone, Copy, Default)]
pub struct VlanLabelVisibility<'a> {
    pub site: Option<&'a VisibilityPredicate>,
    pub tenant: Option<&'a VisibilityPredicate>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait VlanRepository: Send + Sync {
    /// The one VLAN read. `visibility` is the caller's typed Inventory row
    /// predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<VlanRecord>, AppError>;
    /// The filtered candidate set of one VLAN page. The caller's typed row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list(&self, params: VlanListParams<'_>) -> Result<(Vec<VlanListItem>, i64), AppError>;
    /// Insert one VLAN, decided by the canonical authorizer on the candidate row
    /// and on the site, VLAN group, tenant and role it attaches.
    async fn create(
        &self,
        new_vlan: &NewVlan,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VlanRecord, AppError>;
    /// Apply the payload's own columns to the locked row. Tags, the owner, the
    /// comments, the custom fields, the QinQ pair and the import metadata belong
    /// to other owners and are never reset here.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateVlan,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VlanRecord>, AppError>;
    /// Bulk insert with the request's own per-item savepoints: every candidate
    /// and every supplied reference is decided before the first insert, an
    /// authority refusal rolls the whole batch back, and a row conflict stays a
    /// per-item error while its siblings keep their outcomes.
    async fn bulk_create(
        &self,
        items: &[NewVlan],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<VlanRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxVlanRepository {
    pool: PgPool,
}

impl SqlxVlanRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<VlanRecord, AppError> {
        Ok(VlanRecord {
            id: col::<Uuid>(row, "id")?,
            vid: col::<i32>(row, "vid")?,
            name: col::<String>(row, "name")?,
            status: col::<String>(row, "status")?,
            site_id: col::<Option<Uuid>>(row, "site_id")?,
            group_id: col::<Option<Uuid>>(row, "group_id")?,
            tenant_id: col::<Option<Uuid>>(row, "tenant_id")?,
            role_id: col::<Option<Uuid>>(row, "role_id")?,
            description: col::<Option<String>>(row, "description")?,
        })
    }

    fn definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(VLAN_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("VLAN content type is not registered".into()))
    }

    /// The exact policy projection: `ipam.vlan` is a registered coarse public
    /// type, so its closed projection is the `object_type` discriminator and the
    /// registry declares no additional attribute keys. The candidate, the locked
    /// original and the stored response project identically.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": VLAN_CONTENT_TYPE })
    }

    /// The one canonical VLAN write transaction. Isolation and the shared
    /// membership/graph/field-catalog locks match every other native Inventory
    /// writer and keep the delete guard's own lock order, so the request decides
    /// against authority that is current when its row and reference locks are
    /// granted.
    async fn begin_mutation(&self) -> Result<sqlx::Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// The caller's row predicate as a correlated `EXISTS` over the same
    /// `ipam_vlan` row under the canonical `t` alias, so the shared visibility
    /// columns render unchanged and the joined labels keep their own aliases.
    ///
    /// `ipam.vlan` derives its coarse public policy row from the content-type
    /// registry and declares no attribute keys, so the projection carries no
    /// facet column: only the row id decides a row, exactly as the registry
    /// states.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        builder.push("EXISTS (SELECT 1 FROM ipam_vlan t WHERE t.id = a.id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::definition()?),
        );
        builder.push(")");
        Ok(())
    }

    /// Push the hydrated site label under the site class's own scope. A site the
    /// caller may not read contributes `NULL` while its structural FK id and the
    /// VLAN row stay visible; the alias is also the only expression search and
    /// ordering see. A site row that no longer exists is covered by the same
    /// `EXISTS`: the VLAN row keeps rendering with no label.
    ///
    /// The correlated subquery reads the referenced row under the canonical `t`
    /// alias the shared visibility columns render, so it is the label alias `s`
    /// that carries the name out.
    fn push_site_label(
        builder: &mut QueryBuilder<Postgres>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let Some(predicate) = visibility else {
            builder.push("s.name AS site_name");
            return Ok(());
        };
        let definition =
            content_type::by_token(VLAN_SITE_REFERENCE_CONTENT_TYPE).ok_or_else(|| {
                AppError::Internal("Site label content type is not registered".into())
            })?;
        builder.push("CASE WHEN EXISTS (SELECT 1 FROM dcim_site t WHERE t.id = a.site_id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(") THEN s.name ELSE NULL END AS site_name");
        Ok(())
    }

    /// Push the hydrated tenant label under the tenant class's own scope, with
    /// the same withholding rule as the site label.
    fn push_tenant_label(
        builder: &mut QueryBuilder<Postgres>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let Some(predicate) = visibility else {
            builder.push("tn.name AS tenant_name");
            return Ok(());
        };
        let definition =
            content_type::by_token(VLAN_TENANT_REFERENCE_CONTENT_TYPE).ok_or_else(|| {
                AppError::Internal("Tenant label content type is not registered".into())
            })?;
        builder
            .push("CASE WHEN EXISTS (SELECT 1 FROM tenancy_tenant t WHERE t.id = a.tenant_id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(") THEN tn.name ELSE NULL END AS tenant_name");
        Ok(())
    }

    /// The filtered candidate projection: the row columns, both scoped labels,
    /// the joins they read, the structural filters and the caller's row
    /// predicate. The page, its total and an empty page are all built from this
    /// same filtered set.
    fn push_candidates(
        builder: &mut QueryBuilder<Postgres>,
        params: &VlanListParams<'_>,
    ) -> Result<(), AppError> {
        builder.push("SELECT ");
        builder.push(ROW_COLUMNS);
        builder.push(", ");
        Self::push_site_label(builder, params.labels.site)?;
        builder.push(", ");
        Self::push_tenant_label(builder, params.labels.tenant)?;
        builder.push(ROW_SOURCE);

        let mut where_state = WhereState::new();
        push_id_filter(builder, &mut where_state, "a.id", params.ids.as_deref());
        push_uuid_in(builder, &mut where_state, "a.site_id", params.site_ids);
        push_uuid_in(builder, &mut where_state, "a.group_id", params.group_ids);
        push_uuid_in(builder, &mut where_state, "a.tenant_id", params.tenant_ids);
        push_string_in(builder, &mut where_state, "a.status", &params.status);
        if let Some(vid) = params.vid {
            where_state.and(builder);
            builder.push("a.vid = ");
            builder.push_bind(vid);
        }
        if let Some(predicate) = params.visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    /// The free-text search runs over the projected row and label aliases only,
    /// so it can neither match nor disclose a site or tenant the caller cannot
    /// read.
    fn push_search(builder: &mut QueryBuilder<Postgres>, search: Option<&str>) {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "q.vid",
                "q.name",
                "q.status",
                "q.description",
                "q.site_name",
                "q.tenant_name",
            ],
            search,
        );
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for which values the request actually changes; only the
    /// VLAN row is locked (`FOR UPDATE OF a`), never the joined labels.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<VlanRecord>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(ROW_COLUMNS).push(ROW_SOURCE);
        query.push(" WHERE a.id = ");
        query.push_bind(id).push(" FOR UPDATE OF a");
        let Some(row) = query
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock vlan: {}", e)))?
        else {
            return Ok(None);
        };
        Self::parse_row(&row).map(Some)
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds rather than what the payload asked for.
    async fn stored_row(connection: &mut PgConnection, id: Uuid) -> Result<VlanRecord, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(ROW_COLUMNS).push(ROW_SOURCE);
        query.push(" WHERE a.id = ");
        query.push_bind(id);
        let row = query
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to reload vlan: {}", e)))?
            .ok_or_else(|| AppError::NotFound("VLAN not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Lock and authorize the supplied reference rows of one canonical type for
    /// `Read` on their own persisted identity.
    ///
    /// The rows are locked `FOR SHARE` in sorted UUID order so two VLANs sharing
    /// a reference cannot deadlock; the canonical registry names the table and
    /// the declared facet keys, so the referenced row's persisted values reach
    /// the evaluator rather than an untyped payload shape. A supplied id with no
    /// row is a refused request, not a silent NULL.
    async fn authorize_references(
        connection: &mut PgConnection,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &str,
        field: &str,
        ids: &[Uuid],
    ) -> Result<Vec<(Uuid, serde_json::Value)>, AppError> {
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let definition = content_type::by_token(token).ok_or_else(|| {
            AppError::Internal(format!("Reference type {token} is not registered"))
        })?;
        let declared = content_type::inventory_type_attribute_keys(token).ok_or_else(|| {
            AppError::Internal(format!("Reference type {token} has no inventory policy"))
        })?;
        let mut query = QueryBuilder::<Postgres>::new("SELECT t.id, to_jsonb(t) AS record FROM ");
        query
            .push(definition.table)
            .push(" t WHERE t.id = ANY(")
            .push_bind(ids.clone())
            .push("::uuid[]) ORDER BY t.id FOR SHARE");
        let rows = query
            .build()
            .fetch_all(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock {field}: {}", e)))?;
        if rows.len() != ids.len() {
            return Err(AppError::Validation(format!("{field} does not exist")));
        }
        let mut references = Vec::with_capacity(rows.len());
        for row in rows {
            let id: Uuid = col::<Uuid>(&row, "id")?;
            let record: serde_json::Value = col::<serde_json::Value>(&row, "record")?;
            let mut attributes = serde_json::Map::new();
            attributes.insert(
                "object_type".to_string(),
                serde_json::json!(token.to_string()),
            );
            for key in declared {
                let value = record.get(*key).ok_or_else(|| {
                    AppError::Internal(format!(
                        "Reference projection of {token} omits declared key {key}"
                    ))
                })?;
                attributes.insert((*key).to_string(), value.clone());
            }
            let attributes = serde_json::Value::Object(attributes);
            authorize
                .authorize(connection, Action::Read, id, attributes.clone())
                .await?;
            references.push((id, attributes));
        }
        Ok(references)
    }

    /// Decide a reference this write newly attaches. A create has no preimage,
    /// so every supplied reference is new; an update compares against the locked
    /// original, so a retained reference needs no new read right and a removed
    /// one is only detached.
    async fn authorize_new_reference(
        connection: &mut PgConnection,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &str,
        field: &str,
        original: Option<Uuid>,
        candidate: Option<Uuid>,
    ) -> Result<Vec<(Uuid, serde_json::Value)>, AppError> {
        let Some(id) = candidate else {
            return Ok(Vec::new());
        };
        if original == Some(id) {
            return Ok(Vec::new());
        }
        Self::authorize_references(connection, authorize, token, field, &[id]).await
    }

    /// Decide the four optional references one candidate attaches, in the
    /// canonical reference order. `original` is the locked preimage of an update
    /// and `None` for a create.
    async fn authorize_candidate_references(
        connection: &mut PgConnection,
        authorize: &mut dyn InventoryMutationAuthorizer,
        original: Option<&VlanRecord>,
        candidate: &VlanRecord,
    ) -> Result<Vec<(Uuid, serde_json::Value)>, AppError> {
        let mut references = Self::authorize_new_reference(
            connection,
            authorize,
            VLAN_SITE_REFERENCE_CONTENT_TYPE,
            "site_id",
            original.and_then(|row| row.site_id),
            candidate.site_id,
        )
        .await?;
        for (token, field, before, next) in [
            (
                VLAN_GROUP_REFERENCE_CONTENT_TYPE,
                "group_id",
                original.and_then(|row| row.group_id),
                candidate.group_id,
            ),
            (
                VLAN_TENANT_REFERENCE_CONTENT_TYPE,
                "tenant_id",
                original.and_then(|row| row.tenant_id),
                candidate.tenant_id,
            ),
            (
                VLAN_ROLE_REFERENCE_CONTENT_TYPE,
                "role_id",
                original.and_then(|row| row.role_id),
                candidate.role_id,
            ),
        ] {
            references.extend(
                Self::authorize_new_reference(connection, authorize, token, field, before, next)
                    .await?,
            );
        }
        Ok(references)
    }

    /// Replay the recorded reference decisions immediately before commit, after
    /// the row write has run and may have waited on a trigger or row lock.
    async fn recheck_references(
        connection: &mut PgConnection,
        authorize: &mut dyn InventoryMutationAuthorizer,
        references: &[(Uuid, serde_json::Value)],
    ) -> Result<(), AppError> {
        for (id, attributes) in references {
            authorize
                .authorize(connection, Action::Read, *id, attributes.clone())
                .await?;
        }
        Ok(())
    }

    /// Insert the scalar `ipam_vlan` row. Only the payload's columns and the two
    /// `NOT NULL` columns without a schema default (`custom_field_data`,
    /// `comments`) are named: `tags`, `owner_id`, `external_id`,
    /// `piping_synced_at` and the QinQ pair keep the defaults of their own
    /// owners rather than being written from the request.
    async fn insert_scalar(connection: &mut PgConnection, item: &NewVlan) -> Result<(), AppError> {
        let status = item
            .status
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("active");
        let description = item.description.clone().unwrap_or_default();

        sqlx::query(
            r#"
            INSERT INTO ipam_vlan (
                id, custom_field_data, vid, name, status, description, group_id, role_id,
                site_id, tenant_id, comments
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, $8, $9, '')
            "#,
        )
        .bind(item.id)
        .bind(item.vid)
        .bind(&item.name)
        .bind(status)
        .bind(&description)
        .bind(item.group_id)
        .bind(item.role_id)
        .bind(item.site_id)
        .bind(item.tenant_id)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create vlan: {}", e)))?;
        Ok(())
    }
}

impl VlanRepository for SqlxVlanRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<VlanRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(ROW_COLUMNS).push(ROW_SOURCE);
        builder.push(" WHERE a.id = ");
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load vlan: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list(&self, params: VlanListParams<'_>) -> Result<(Vec<VlanListItem>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;

        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT q.*, COUNT(*) OVER() AS total_count FROM (");
        Self::push_candidates(&mut builder, &params)?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        push_order_by(
            &mut builder,
            VLAN_COLUMNS,
            params.sort.as_ref(),
            "q.vid ASC, q.name ASC",
        );
        builder.push(", q.id LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list vlans hydrated: {}", e)))?;

        let total = match rows.first() {
            Some(row) => col::<i64>(row, "total_count")?,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM (");
                Self::push_candidates(&mut count, &params)?;
                count.push(") q");
                Self::push_search(&mut count, params.search.as_deref());
                count
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|e| AppError::Database(format!("Failed to count vlans: {}", e)))?
            }
        };
        let items = rows
            .iter()
            .map(|row| {
                Ok(VlanListItem {
                    record: Self::parse_row(row)?,
                    site_name: col::<Option<String>>(row, "site_name")?,
                    tenant_name: col::<Option<String>>(row, "tenant_name")?,
                })
            })
            .collect::<Result<Vec<VlanListItem>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_vlan: &NewVlan,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VlanRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_vlan.id,
                Self::projection(),
            )
            .await?;
        let candidate = VlanRecord {
            id: new_vlan.id,
            vid: new_vlan.vid,
            name: new_vlan.name.clone(),
            status: new_vlan
                .status
                .clone()
                .filter(|status| !status.is_empty())
                .unwrap_or_else(|| "active".to_string()),
            site_id: new_vlan.site_id,
            group_id: new_vlan.group_id,
            tenant_id: new_vlan.tenant_id,
            role_id: new_vlan.role_id,
            description: new_vlan.description.clone(),
        };
        // A create has no preimage, so every supplied reference is one this
        // write attaches. Existence and read authority are decided before the
        // row write; the object decision above precedes them so an unauthorized
        // caller cannot probe reference existence.
        let references =
            Self::authorize_candidate_references(&mut *transaction, authorize, None, &candidate)
                .await?;

        Self::insert_scalar(&mut *transaction, new_vlan).await?;
        // The insert and its FK/trigger waits can outlive the first decisions;
        // replay the stored row and every attached reference before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_vlan.id,
                Self::projection(),
            )
            .await?;
        Self::recheck_references(&mut *transaction, authorize, &references).await?;
        let stored = Self::stored_row(&mut *transaction, new_vlan.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateVlan,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VlanRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *transaction, id).await? else {
            return Ok(None);
        };
        // The object decision precedes every data-dependent guard, so an
        // unauthorized caller cannot distinguish a readable row from one whose
        // stored references would refuse the request.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;

        let candidate = VlanRecord {
            id,
            vid: changes.vid.unwrap_or(original.vid),
            name: changes
                .name
                .clone()
                .unwrap_or_else(|| original.name.clone()),
            status: changes
                .status
                .clone()
                .unwrap_or_else(|| original.status.clone()),
            site_id: changes.site_id.or(original.site_id),
            group_id: changes.group_id.or(original.group_id),
            tenant_id: changes.tenant_id.or(original.tenant_id),
            role_id: changes.role_id.or(original.role_id),
            description: if changes.description.is_some() {
                changes.description.clone()
            } else {
                original.description.clone()
            },
        };

        // Only a newly attached reference is an actual reference decision: the
        // stored value the payload does not change needs no new right.
        let references = Self::authorize_candidate_references(
            &mut *transaction,
            authorize,
            Some(&original),
            &candidate,
        )
        .await?;

        let result = sqlx::query(
            r#"
            UPDATE ipam_vlan
            SET vid = $2, name = $3, status = $4, site_id = $5,
                group_id = $6, tenant_id = $7, role_id = $8, description = $9
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(candidate.vid)
        .bind(&candidate.name)
        .bind(&candidate.status)
        .bind(candidate.site_id)
        .bind(candidate.group_id)
        .bind(candidate.tenant_id)
        .bind(candidate.role_id)
        .bind(candidate.description.clone().unwrap_or_default())
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update vlan: {}", e)))?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("VLAN not found".to_string()));
        }

        // Replay the stored row and every attached reference immediately before
        // commit; the write may have waited on a trigger or row lock.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        Self::recheck_references(&mut *transaction, authorize, &references).await?;
        let stored = Self::stored_row(&mut *transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn bulk_create(
        &self,
        items: &[NewVlan],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<VlanRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // A deferred unique/FK violation would otherwise surface at the final
        // commit and roll back valid items too, so this batch checks its
        // constraints per item, exactly like every partial-success bulk insert.
        super::super::bulk_insert::prepare(&mut transaction).await?;

        // Every concrete candidate is decided before the first insert. An
        // authority refusal is a request error and the whole batch is rolled
        // back: a partially authorized batch would let an unauthorized item hide
        // behind an authorized sibling.
        for item in items {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    item.id,
                    Self::projection(),
                )
                .await?;
        }
        let site_ids: Vec<Uuid> = items.iter().filter_map(|item| item.site_id).collect();
        let mut references = Self::authorize_references(
            &mut *transaction,
            authorize,
            VLAN_SITE_REFERENCE_CONTENT_TYPE,
            "site_id",
            &site_ids,
        )
        .await?;
        for (token, field, ids) in [
            (
                VLAN_GROUP_REFERENCE_CONTENT_TYPE,
                "group_id",
                items
                    .iter()
                    .filter_map(|item| item.group_id)
                    .collect::<Vec<Uuid>>(),
            ),
            (
                VLAN_TENANT_REFERENCE_CONTENT_TYPE,
                "tenant_id",
                items
                    .iter()
                    .filter_map(|item| item.tenant_id)
                    .collect::<Vec<Uuid>>(),
            ),
            (
                VLAN_ROLE_REFERENCE_CONTENT_TYPE,
                "role_id",
                items
                    .iter()
                    .filter_map(|item| item.role_id)
                    .collect::<Vec<Uuid>>(),
            ),
        ] {
            references.extend(
                Self::authorize_references(&mut *transaction, authorize, token, field, &ids)
                    .await?,
            );
        }

        let created = super::super::bulk_insert::execute_in_transaction(
            &mut transaction,
            items,
            |connection, item| {
                Box::pin(async move {
                    if let Err(error) = SqlxVlanRepository::insert_scalar(connection, item).await {
                        return Err(format!("Failed to insert vlan vid={}: {error}", item.vid));
                    }
                    SqlxVlanRepository::stored_row(connection, item.id)
                        .await
                        .map_err(|error| format!("Failed to insert vlan vid={}: {error}", item.vid))
                })
            },
        )
        .await?;

        // Only the ids that actually persisted are replayed, together with the
        // references this batch decided for them.
        let persisted: Vec<Uuid> = created.created.iter().map(|row| row.id).collect();
        for id in &persisted {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    *id,
                    Self::projection(),
                )
                .await?;
        }
        let retained: Vec<(Uuid, serde_json::Value)> = references
            .into_iter()
            .filter(|(id, _)| {
                created.created.iter().any(|row| {
                    row.site_id == Some(*id)
                        || row.group_id == Some(*id)
                        || row.tenant_id == Some(*id)
                        || row.role_id == Some(*id)
                })
            })
            .collect();
        Self::recheck_references(&mut *transaction, authorize, &retained).await?;

        transaction
            .commit()
            .await
            .map_err(|e| AppError::Database(format!("Failed to commit bulk vlan insert: {}", e)))?;
        Ok(created)
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The existing missing-id contract is kept: Delete authority is decided
        // on the requested identity even when the row is absent, so an
        // unauthorized caller gets the same refusal either way, while an
        // authorized request keeps its zero-row 204.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        // Interface, VM-interface, prefix, QinQ and wireless-LAN references are
        // blocking foreign keys. The guard reports that real inbound block
        // instead of detaching, rewriting or cascading those rows.
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "ipam_vlan",
            id,
        )
        .await?;
        // The guard scans referencing rows after the first decision; re-authorize
        // the same identity before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
