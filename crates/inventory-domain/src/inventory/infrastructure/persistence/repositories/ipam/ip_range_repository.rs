//! IP range repository — full CRUD over `ipam_iprange`.
//!
//! Runtime sqlx only (`sqlx::query` + `.bind`) so the crate type-checks and the
//! contract verifies via `cargo check` without a database.
//!
//! Reads carry the caller's typed Inventory row predicate, so the page, its
//! total, an empty page and the detail describe one visible set. The hydrated
//! VRF and tenant labels are decided by their own classes, so a readable range
//! never renders a label the caller cannot read while its structural FK ids stay
//! in the payload. Every mutation is decided by [`InventoryMutationAuthorizer`]
//! on the candidate identity or on the locked persisted row inside the one write
//! transaction that applies it.
//!
//! `start_address` and `end_address` are `inet` columns: they are read with
//! `::text` so a stored mask round-trips, written with `$N::inet`, and `size` is
//! the arithmetic address capacity `end - start + 1` recomputed by PostgreSQL on
//! every write. Size is not a hidden child count and no range order, address
//! family, overlap or containment rule is decided here: the table's own `size >=
//! 0` check and the `inet` operators are the only rules.
//!
//! `mark_utilized` and `mark_populated` are stored row flags. They describe the
//! row and never create, rewrite or detach an `ipam_ipaddress` row.
//!
//! `owner_id`, `tags`, `custom_field_data`, `comments` and the import watermark
//! are outside the REST payload and belong to their own owners: the statements
//! below name the payload's columns explicitly, so a payload write cannot reset
//! them.

use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Transaction};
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
use crate::shared::row::col;

/// Canonical content-type token of an IP range row.
pub const IP_RANGE_CONTENT_TYPE: &str = "ipam.iprange";

/// Canonical content type of the optional VRF reference.
pub const IP_RANGE_VRF_REFERENCE_CONTENT_TYPE: &str = "ipam.vrf";

/// Canonical content type of the optional tenant reference.
pub const IP_RANGE_TENANT_REFERENCE_CONTENT_TYPE: &str = "tenancy.tenant";

/// Canonical content type of the optional role reference.
pub const IP_RANGE_ROLE_REFERENCE_CONTENT_TYPE: &str = "ipam.role";

/// The stored status of a row whose payload names none.
const DEFAULT_STATUS: &str = "active";

/// The sortable/filterable columns of one IP range page.
///
/// Ordering names the candidate projection aliases of the `q` subquery, so a
/// sort key can only read a value the row projection already decided — never the
/// joined VRF or tenant name of a row the caller may not read. The address keys
/// order by the `inet` value (`start_inet`/`end_inet`), not by the rendered text,
/// so network ordering is retained. The UUID filters run inside the candidate
/// set, where the range row alias `a` is in scope.
pub const IP_RANGE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "start_address",
        "q.start_inet",
        "inventory.resources.fields.startAddress",
    ),
    ListColumn::sortable(
        "end_address",
        "q.end_inet",
        "inventory.resources.fields.endAddress",
    ),
    ListColumn::sortable("size", "q.size", "inventory.resources.fields.size"),
    ListColumn::enum_filter(
        "status",
        "q.status",
        "a.status",
        "inventory.resources.fields.status",
    ),
    ListColumn::fk_filter(
        "vrf",
        "q.vrf_name",
        "vrf_id",
        "a.vrf_id",
        "vrfs",
        "inventory.resources.fields.vrf",
    ),
    ListColumn::sortable("vrfName", "q.vrf_name", "inventory.resources.fields.vrf"),
    ListColumn::fk_filter(
        "tenant",
        "q.tenant_name",
        "tenant_id",
        "a.tenant_id",
        "tenants",
        "inventory.resources.fields.tenant",
    ),
    ListColumn::sortable(
        "tenantName",
        "q.tenant_name",
        "inventory.resources.fields.tenant",
    ),
    ListColumn::sortable(
        "description",
        "q.description",
        "inventory.resources.fields.description",
    ),
    ListColumn::enum_filter(
        "mark_utilized",
        "q.mark_utilized",
        "a.mark_utilized::text",
        "inventory.resources.fields.markUtilized",
    ),
    ListColumn::enum_filter(
        "mark_populated",
        "q.mark_populated",
        "a.mark_populated::text",
        "inventory.resources.fields.markPopulated",
    ),
];

/// The row projection shared by the detail read, the list candidate set, the
/// locked preimage and the stored result of a write under the range row alias
/// `a`. The `inet` columns are rendered as text so a stored mask round-trips.
const ROW_COLUMNS: &str = "a.id, a.external_id, a.start_address::text AS start_address, \
     a.end_address::text AS end_address, a.size, a.status, a.description, a.comments, \
     a.vrf_id, a.tenant_id, a.role_id, a.mark_utilized, a.mark_populated, a.owner_id, \
     a.tags, a.custom_field_data, a.piping_synced_at";

/// The row source: the range row and the two outgoing references whose labels
/// the collection hydrates.
const ROW_SOURCE: &str = " FROM ipam_iprange a \
     LEFT JOIN ipam_vrf v ON v.id = a.vrf_id \
     LEFT JOIN tenancy_tenant tn ON tn.id = a.tenant_id";

/// Representation of an `ipam_iprange` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct IpRangeRecord {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub start_address: String,
    pub end_address: String,
    pub size: i32,
    pub status: String,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub vrf_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub mark_utilized: bool,
    pub mark_populated: bool,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
    pub custom_fields: Option<serde_json::Value>,
    pub piping_synced_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Hydrated list row for `ipam_iprange` — includes the VRF and tenant names
/// resolved for the collection list endpoint, each decided by its own class
/// scope.
#[derive(Debug, Clone)]
pub struct IpRangeListItem {
    pub record: IpRangeRecord,
    pub vrf_name: Option<String>,
    pub tenant_name: Option<String>,
}

/// Input for creating a new `ipam_iprange` row.
#[derive(Debug, Clone)]
pub struct NewIpRange {
    pub id: Uuid,
    pub start_address: String,
    pub end_address: String,
    pub status: Option<String>,
    pub description: Option<String>,
    pub vrf_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub mark_utilized: Option<bool>,
    pub mark_populated: Option<bool>,
    pub owner_id: Option<Uuid>,
}

/// Fields that may be updated on an existing `ipam_iprange` row.
///
/// Every field treats `null` as an omission: the payload has no association
/// clear, so an absent or `null` value keeps the stored column.
#[derive(Debug, Clone)]
pub struct UpdateIpRange {
    pub start_address: Option<String>,
    pub end_address: Option<String>,
    pub status: Option<String>,
    pub description: Option<String>,
    pub vrf_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub mark_utilized: Option<bool>,
    pub mark_populated: Option<bool>,
}

/// Selection, paging and ordering for the IP range collection, plus the caller's
/// typed Inventory row predicate and the two label scopes of the collection.
///
/// Empty vectors mean "no filter"; non-empty vectors emit parameterized `IN`
/// predicates inside the candidate set. `sort` is validated by the REST layer
/// against [`IP_RANGE_COLUMNS`] before reaching the repository.
pub struct IpRangeListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub search: Option<String>,
    pub parent_prefix: Option<String>,
    pub status: &'a [String],
    pub vrf_ids: &'a [Uuid],
    pub tenant_ids: &'a [Uuid],
    pub mark_utilized: &'a [String],
    pub mark_populated: &'a [String],
    pub sort: Option<SortSpec>,
    pub visibility: Option<&'a VisibilityPredicate>,
    pub labels: IpRangeLabelVisibility<'a>,
}

/// The label scopes of one IP range collection read.
///
/// `None` means the caller may read every row of that class; `Some(predicate)`
/// renders the name only for a referenced row that predicate admits. The range
/// row, its total and every structural FK id are never decided here.
#[derive(Debug, Clone, Copy, Default)]
pub struct IpRangeLabelVisibility<'a> {
    pub vrf: Option<&'a VisibilityPredicate>,
    pub tenant: Option<&'a VisibilityPredicate>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait IpRangeRepository: Send + Sync {
    /// The one IP range read. `visibility` is the caller's typed Inventory row
    /// predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<IpRangeRecord>, AppError>;
    /// The filtered candidate set of one IP range page. The caller's typed row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list(
        &self,
        params: IpRangeListParams<'_>,
    ) -> Result<(Vec<IpRangeListItem>, i64), AppError>;
    /// Insert one range, decided by the canonical authorizer on the candidate
    /// identity and on every reference it attaches.
    async fn create(
        &self,
        new_range: &NewIpRange,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<IpRangeRecord, AppError>;
    /// Apply the payload's own columns to the locked row, recomputing `size`
    /// from the effective `inet` boundaries. The owner, tags, custom fields,
    /// comments and import metadata belong to other owners and are never
    /// rewritten here.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateIpRange,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<IpRangeRecord>, AppError>;
    /// Bulk insert with the request's own per-item savepoints: every candidate
    /// and every supplied reference is decided before the first insert, an
    /// authority refusal rolls the whole batch back, and a row conflict stays a
    /// per-item error while its siblings keep their outcomes.
    async fn bulk_create(
        &self,
        items: &[NewIpRange],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<IpRangeRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxIpRangeRepository {
    pool: PgPool,
}

impl SqlxIpRangeRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<IpRangeRecord, AppError> {
        Ok(IpRangeRecord {
            id: col::<Uuid>(row, "id")?,
            external_id: col::<Option<i64>>(row, "external_id")?,
            start_address: col::<String>(row, "start_address")?,
            end_address: col::<String>(row, "end_address")?,
            size: col::<i32>(row, "size")?,
            status: col::<String>(row, "status")?,
            description: col::<Option<String>>(row, "description")?,
            comments: col::<Option<String>>(row, "comments")?,
            vrf_id: col::<Option<Uuid>>(row, "vrf_id")?,
            tenant_id: col::<Option<Uuid>>(row, "tenant_id")?,
            role_id: col::<Option<Uuid>>(row, "role_id")?,
            mark_utilized: col::<bool>(row, "mark_utilized")?,
            mark_populated: col::<bool>(row, "mark_populated")?,
            owner_id: col::<Option<Uuid>>(row, "owner_id")?,
            tags: col::<Vec<String>>(row, "tags")?,
            custom_fields: col::<Option<serde_json::Value>>(row, "custom_field_data")?,
            piping_synced_at: col::<Option<chrono::DateTime<chrono::Utc>>>(
                row,
                "piping_synced_at",
            )?,
        })
    }

    fn definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(IP_RANGE_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("IP range content type is not registered".into()))
    }

    /// The exact policy projection: `ipam.iprange` is a registered coarse public
    /// type, so its closed projection is the `object_type` discriminator and the
    /// registry declares no additional attribute keys. The candidate, the locked
    /// original and the stored result project identically.
    fn projection() -> Value {
        serde_json::json!({ "object_type": IP_RANGE_CONTENT_TYPE })
    }

    /// The one canonical IP range write transaction. Isolation and the shared
    /// membership/graph/field-catalog locks match every other native Inventory
    /// writer, so the request decides against authority that is current when its
    /// row and reference locks are granted.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *transaction)
            .await?;
        crate::inventory::application::tag_authorization::authorize_native_memberships(
            &mut transaction,
        )
        .await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// The caller's row predicate as a correlated `EXISTS` over the same
    /// `ipam_iprange` row under the canonical `t` alias, so the shared
    /// visibility columns render unchanged and the joined labels keep their own
    /// aliases.
    ///
    /// `ipam.iprange` derives its coarse public policy row from the content-type
    /// registry and declares no attribute keys, so the projection carries no
    /// facet column: only the row id decides a row, exactly as the registry
    /// states.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        builder.push("EXISTS (SELECT 1 FROM ipam_iprange t WHERE t.id = a.id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::definition()?),
        );
        builder.push(")");
        Ok(())
    }

    /// Push the hydrated VRF label under the VRF class's own scope. A VRF the
    /// caller may not read contributes `NULL` while its structural FK id and the
    /// range row stay visible; the alias is also the only expression search and
    /// ordering see. A VRF row that no longer exists is covered by the same
    /// `EXISTS`: the range row keeps rendering with no label.
    fn push_vrf_label(
        builder: &mut QueryBuilder<Postgres>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let Some(predicate) = visibility else {
            builder.push("v.name AS vrf_name");
            return Ok(());
        };
        let definition = content_type::by_token(IP_RANGE_VRF_REFERENCE_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("VRF label content type is not registered".into()))?;
        builder.push("CASE WHEN EXISTS (SELECT 1 FROM ipam_vrf t WHERE t.id = a.vrf_id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(") THEN v.name ELSE NULL END AS vrf_name");
        Ok(())
    }

    /// Push the hydrated tenant label under the tenant class's own scope, with
    /// the same withholding rule as the VRF label.
    fn push_tenant_label(
        builder: &mut QueryBuilder<Postgres>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let Some(predicate) = visibility else {
            builder.push("tn.name AS tenant_name");
            return Ok(());
        };
        let definition = content_type::by_token(IP_RANGE_TENANT_REFERENCE_CONTENT_TYPE)
            .ok_or_else(|| {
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

    /// The filtered candidate projection: the row columns, the `inet` ordering
    /// values, both scoped labels, the joins they read, the structural filters
    /// and the caller's row predicate. The page, its total and an empty page are
    /// all built from this same filtered set.
    fn push_candidates(
        builder: &mut QueryBuilder<Postgres>,
        params: &IpRangeListParams<'_>,
    ) -> Result<(), AppError> {
        builder.push("SELECT ");
        builder.push(ROW_COLUMNS);
        builder.push(", a.start_address AS start_inet, a.end_address AS end_inet, ");
        Self::push_vrf_label(builder, params.labels.vrf)?;
        builder.push(", ");
        Self::push_tenant_label(builder, params.labels.tenant)?;
        builder.push(ROW_SOURCE);

        let mut where_state = WhereState::new();
        if let Some(parent_prefix) = params.parent_prefix.clone() {
            where_state.and(builder);
            builder.push("a.start_address <<= ");
            builder.push_bind(parent_prefix.clone());
            builder.push("::cidr AND a.end_address <<= ");
            builder.push_bind(parent_prefix);
            builder.push("::cidr");
        }
        push_string_in(builder, &mut where_state, "a.status", params.status);
        push_uuid_in(builder, &mut where_state, "a.vrf_id", params.vrf_ids);
        push_uuid_in(builder, &mut where_state, "a.tenant_id", params.tenant_ids);
        push_string_in(
            builder,
            &mut where_state,
            "a.mark_utilized::text",
            params.mark_utilized,
        );
        push_string_in(
            builder,
            &mut where_state,
            "a.mark_populated::text",
            params.mark_populated,
        );
        if let Some(predicate) = params.visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    /// The free-text search runs over the projected row and label aliases only,
    /// so it can neither match nor disclose a VRF or tenant the caller cannot
    /// read.
    fn push_search(builder: &mut QueryBuilder<Postgres>, search: Option<&str>) {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "q.start_address",
                "q.end_address",
                "q.size",
                "q.status",
                "q.description",
                "q.vrf_name",
                "q.tenant_name",
            ],
            search,
        );
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for which values the request actually changes and the
    /// values the effective `inet` arithmetic runs on; only the range row is
    /// locked (`FOR UPDATE OF a`), never the joined labels.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<IpRangeRecord>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(ROW_COLUMNS).push(ROW_SOURCE);
        query.push(" WHERE a.id = ");
        query.push_bind(id).push(" FOR UPDATE OF a");
        let Some(row) = query
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock ip_range: {}", e)))?
        else {
            return Ok(None);
        };
        Self::parse_row(&row).map(Some)
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds rather than what the payload asked for.
    async fn stored_row(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<IpRangeRecord, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(ROW_COLUMNS).push(ROW_SOURCE);
        query.push(" WHERE a.id = ");
        query.push_bind(id);
        let row = query
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to reload ip_range: {}", e)))?
            .ok_or_else(|| AppError::NotFound("IP range not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Lock and authorize the supplied reference rows of one canonical type for
    /// `Read` on their own persisted identity.
    ///
    /// The rows are locked `FOR SHARE` in sorted UUID order so two ranges sharing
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
    ) -> Result<Vec<(Uuid, Value)>, AppError> {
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
            let record: Value = col::<Value>(&row, "record")?;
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
            let attributes = Value::Object(attributes);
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
    ) -> Result<Vec<(Uuid, Value)>, AppError> {
        let Some(id) = candidate else {
            return Ok(Vec::new());
        };
        if original == Some(id) {
            return Ok(Vec::new());
        }
        Self::authorize_references(connection, authorize, token, field, &[id]).await
    }

    /// Replay the recorded reference decisions immediately before commit, after
    /// the row write has run and may have waited on a trigger or row lock.
    async fn recheck_references(
        connection: &mut PgConnection,
        authorize: &mut dyn InventoryMutationAuthorizer,
        references: &[(Uuid, Value)],
    ) -> Result<(), AppError> {
        for (id, attributes) in references {
            authorize
                .authorize(connection, Action::Read, *id, attributes.clone())
                .await?;
        }
        Ok(())
    }

    /// Insert the scalar `ipam_iprange` row. Only the payload's columns and the
    /// `NOT NULL` columns without a schema default (`custom_field_data`,
    /// `comments`) are named: `tags`, `external_id` and `piping_synced_at` keep
    /// the defaults of their own owners.
    ///
    /// `size` is the arithmetic address capacity computed by PostgreSQL from the
    /// two `inet` boundaries; the response therefore reads it back from the
    /// stored row.
    async fn insert_scalar(
        connection: &mut PgConnection,
        item: &NewIpRange,
    ) -> Result<(), AppError> {
        let status = item
            .status
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_STATUS);
        let mark_utilized = item.mark_utilized.unwrap_or(false);
        let mark_populated = item.mark_populated.unwrap_or(false);

        sqlx::query(
            r#"
            INSERT INTO ipam_iprange (
                id, custom_field_data,
                start_address, end_address, size,
                status, description, comments,
                vrf_id, tenant_id, role_id,
                mark_utilized, mark_populated, owner_id
            )
            VALUES (
                $1, '{}'::jsonb,
                $2::inet, $3::inet,
                (($3::inet - $2::inet) + 1),
                $4, $5, '',
                $6, $7, $8,
                $9, $10, $11
            )
            "#,
        )
        .bind(item.id)
        .bind(&item.start_address)
        .bind(&item.end_address)
        .bind(status)
        .bind(item.description.clone().unwrap_or_default())
        .bind(item.vrf_id)
        .bind(item.tenant_id)
        .bind(item.role_id)
        .bind(mark_utilized)
        .bind(mark_populated)
        .bind(item.owner_id)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create ip_range: {}", e)))?;
        Ok(())
    }
}

impl IpRangeRepository for SqlxIpRangeRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<IpRangeRecord>, AppError> {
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
            .map_err(|e| AppError::Database(format!("Failed to load ip_range: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list(
        &self,
        params: IpRangeListParams<'_>,
    ) -> Result<(Vec<IpRangeListItem>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;

        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT q.*, COUNT(*) OVER() AS total_count FROM (");
        Self::push_candidates(&mut builder, &params)?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        push_order_by(
            &mut builder,
            IP_RANGE_COLUMNS,
            params.sort.as_ref(),
            "q.start_inet",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list ip_ranges: {}", e)))?;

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
                    .map_err(|e| AppError::Database(format!("Failed to count ip_ranges: {}", e)))?
            }
        };
        let items = rows
            .iter()
            .map(|row| {
                Ok(IpRangeListItem {
                    record: Self::parse_row(row)?,
                    vrf_name: col::<Option<String>>(row, "vrf_name")?,
                    tenant_name: col::<Option<String>>(row, "tenant_name")?,
                })
            })
            .collect::<Result<Vec<IpRangeListItem>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_range: &NewIpRange,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<IpRangeRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The object decision precedes every data-dependent guard, so an
        // unauthorized caller cannot probe reference existence or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_range.id,
                Self::projection(),
            )
            .await?;
        // A create has no preimage, so every supplied reference is new.
        let mut references = Self::authorize_new_reference(
            &mut *transaction,
            authorize,
            IP_RANGE_VRF_REFERENCE_CONTENT_TYPE,
            "vrf_id",
            None,
            new_range.vrf_id,
        )
        .await?;
        references.extend(
            Self::authorize_new_reference(
                &mut *transaction,
                authorize,
                IP_RANGE_TENANT_REFERENCE_CONTENT_TYPE,
                "tenant_id",
                None,
                new_range.tenant_id,
            )
            .await?,
        );
        references.extend(
            Self::authorize_new_reference(
                &mut *transaction,
                authorize,
                IP_RANGE_ROLE_REFERENCE_CONTENT_TYPE,
                "role_id",
                None,
                new_range.role_id,
            )
            .await?,
        );

        Self::insert_scalar(&mut *transaction, new_range).await?;
        // The insert and its FK/trigger waits can outlive the first decisions;
        // replay the stored identity and every attached reference before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_range.id,
                Self::projection(),
            )
            .await?;
        Self::recheck_references(&mut *transaction, authorize, &references).await?;
        let stored = Self::stored_row(&mut *transaction, new_range.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateIpRange,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<IpRangeRecord>, AppError> {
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

        // The effective boundaries come from the locked preimage, never from a
        // route-level copy, so concurrent writes cannot leave a stale value.
        let start_address = changes
            .start_address
            .clone()
            .unwrap_or_else(|| original.start_address.clone());
        let end_address = changes
            .end_address
            .clone()
            .unwrap_or_else(|| original.end_address.clone());
        let status = changes
            .status
            .clone()
            .unwrap_or_else(|| original.status.clone());
        let description = changes
            .description
            .clone()
            .or_else(|| original.description.clone());
        let vrf_id = changes.vrf_id.or(original.vrf_id);
        let tenant_id = changes.tenant_id.or(original.tenant_id);
        let role_id = changes.role_id.or(original.role_id);
        let mark_utilized = changes.mark_utilized.unwrap_or(original.mark_utilized);
        let mark_populated = changes.mark_populated.unwrap_or(original.mark_populated);

        // Only a newly attached VRF, tenant or role is an actual reference
        // decision: the stored value the payload does not change needs no new
        // right.
        let mut references = Self::authorize_new_reference(
            &mut *transaction,
            authorize,
            IP_RANGE_VRF_REFERENCE_CONTENT_TYPE,
            "vrf_id",
            original.vrf_id,
            vrf_id,
        )
        .await?;
        references.extend(
            Self::authorize_new_reference(
                &mut *transaction,
                authorize,
                IP_RANGE_TENANT_REFERENCE_CONTENT_TYPE,
                "tenant_id",
                original.tenant_id,
                tenant_id,
            )
            .await?,
        );
        references.extend(
            Self::authorize_new_reference(
                &mut *transaction,
                authorize,
                IP_RANGE_ROLE_REFERENCE_CONTENT_TYPE,
                "role_id",
                original.role_id,
                role_id,
            )
            .await?,
        );

        let result = sqlx::query(
            r#"
            UPDATE ipam_iprange
            SET start_address = $2::inet,
                end_address   = $3::inet,
                size          = (($3::inet - $2::inet) + 1),
                status        = $4,
                description   = $5,
                vrf_id        = $6,
                tenant_id     = $7,
                role_id       = $8,
                mark_utilized = $9,
                mark_populated = $10
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&start_address)
        .bind(&end_address)
        .bind(&status)
        .bind(description.clone().unwrap_or_default())
        .bind(vrf_id)
        .bind(tenant_id)
        .bind(role_id)
        .bind(mark_utilized)
        .bind(mark_populated)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update ip_range: {}", e)))?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("IP range not found".to_string()));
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
        items: &[NewIpRange],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<IpRangeRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // A deferred unique/FK violation would otherwise surface at the final
        // commit and roll back valid items too, so this batch checks its
        // constraints per item, exactly like every partial-success bulk insert.
        super::super::bulk_insert::prepare(&mut transaction).await?;

        // Every concrete candidate and every supplied reference is decided
        // before the first insert. An authority refusal is a request error and
        // the whole batch is rolled back: a partially authorized batch would let
        // an unauthorized item hide behind an authorized sibling.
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
        let vrf_ids: Vec<Uuid> = items.iter().filter_map(|item| item.vrf_id).collect();
        let mut references = Self::authorize_references(
            &mut *transaction,
            authorize,
            IP_RANGE_VRF_REFERENCE_CONTENT_TYPE,
            "vrf_id",
            &vrf_ids,
        )
        .await?;
        let tenant_ids: Vec<Uuid> = items.iter().filter_map(|item| item.tenant_id).collect();
        references.extend(
            Self::authorize_references(
                &mut *transaction,
                authorize,
                IP_RANGE_TENANT_REFERENCE_CONTENT_TYPE,
                "tenant_id",
                &tenant_ids,
            )
            .await?,
        );
        let role_ids: Vec<Uuid> = items.iter().filter_map(|item| item.role_id).collect();
        references.extend(
            Self::authorize_references(
                &mut *transaction,
                authorize,
                IP_RANGE_ROLE_REFERENCE_CONTENT_TYPE,
                "role_id",
                &role_ids,
            )
            .await?,
        );

        let created = super::super::bulk_insert::execute_in_transaction(
            &mut transaction,
            items,
            |connection, item| {
                Box::pin(async move {
                    if let Err(error) = SqlxIpRangeRepository::insert_scalar(connection, item).await
                    {
                        return Err(format!(
                            "Failed to insert ip_range '{}-{}': {error}",
                            item.start_address, item.end_address
                        ));
                    }
                    SqlxIpRangeRepository::stored_row(connection, item.id)
                        .await
                        .map_err(|error| {
                            format!(
                                "Failed to insert ip_range '{}-{}': {error}",
                                item.start_address, item.end_address
                            )
                        })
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
        let retained: Vec<(Uuid, Value)> = references
            .into_iter()
            .filter(|(id, _)| {
                created.created.iter().any(|row| {
                    row.vrf_id == Some(*id)
                        || row.tenant_id == Some(*id)
                        || row.role_id == Some(*id)
                })
            })
            .collect();
        Self::recheck_references(&mut *transaction, authorize, &retained).await?;

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk ip_range insert: {}", e))
        })?;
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
        // The shared FK guard reports a real inbound block (`inventory_dataflow_selector.iprange_id`
        // is one) instead of clearing, rewriting or cascading the referencing rows.
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "ipam_iprange",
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
