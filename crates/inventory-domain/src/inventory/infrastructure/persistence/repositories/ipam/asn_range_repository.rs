//! ASN range repository — full CRUD over `ipam_asnrange`.
//!
//! Reads carry the caller's typed Inventory row predicate, so the page, its
//! total, an empty page and the detail describe one visible set. Every mutation
//! is decided by [`InventoryMutationAuthorizer`] on the effective candidate or
//! the locked persisted row inside the one write transaction that applies it.
//!
//! `start` and `"end"` are stored `bigint` boundaries; they are the row's own
//! values, never a membership list or a derived count. Finding an ASN inside a
//! range is not a stored relationship and no row of this table is a child.
//!
//! The owner label has one canonical source: `ipam_asnrange.owner_id` is a
//! foreign key to `users_owner` (not `identity_user`), so the list, the detail
//! and every stored write response read `users_owner.name`. `users_owner` is an
//! admin-owned label model, not an Inventory policy class, so no owner read
//! scope is synthesized here and the label follows the readable ASN range row.
//!
//! `ipam_asnrange` also carries `tags`, `external_id`, `piping_synced_at` and
//! `custom_field_data` outside the REST payload. Those columns belong to other
//! owners and are written only by their own paths: the statements below name the
//! payload's columns explicitly, so a payload write cannot reset them.
//!
//! `ipam_asnrange` has no inbound foreign key: `rir_id`, `tenant_id` and
//! `owner_id` are all outgoing. The delete guard therefore reports a real
//! inbound block if one ever appears instead of manufacturing a child guard.
//!
//! The columns `start` and `"end"` are SQL reserved words; they are always
//! double-quoted in every query to avoid parse errors.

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
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

/// Canonical content-type token of an ASN range row.
pub const ASN_RANGE_CONTENT_TYPE: &str = "ipam.asnrange";

/// Canonical content type of the required RIR reference.
pub const ASN_RANGE_RIR_REFERENCE_CONTENT_TYPE: &str = "ipam.rir";

/// Canonical content type of the optional tenant reference.
pub const ASN_RANGE_TENANT_REFERENCE_CONTENT_TYPE: &str = "tenancy.tenant";

/// The sortable/filterable columns of one ASN range page.
///
/// Ordering names the candidate projection aliases of the `q` subquery, so a
/// sort key can only read a value the row projection already decided — never the
/// joined owner name. The UUID filters run inside the candidate set, where the
/// ASN range row alias `a` is in scope.
pub const ASN_RANGE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "q.name", "inventory.asnRanges.columns.name"),
    ListColumn::sortable("slug", "q.slug", "inventory.asnRanges.columns.slug"),
    ListColumn::fk_filter(
        "rir_id",
        "q.rir_id",
        "rir_id",
        "a.rir_id",
        "rirs",
        "inventory.asnRanges.columns.rir",
    ),
    ListColumn::sortable("start", "q.\"start\"", "inventory.asnRanges.columns.start"),
    ListColumn::sortable("end", "q.\"end\"", "inventory.asnRanges.columns.end"),
    ListColumn::fk_filter(
        "tenant_id",
        "q.tenant_id",
        "tenant_id",
        "a.tenant_id",
        "tenants",
        "inventory.asnRanges.columns.tenant",
    ),
    ListColumn::sortable(
        "description",
        "q.description",
        "inventory.asnRanges.columns.description",
    ),
    ListColumn::sortable(
        "comments",
        "q.comments",
        "inventory.asnRanges.columns.comments",
    ),
    ListColumn::fk_filter(
        "owner_id",
        "q.owner_id",
        "owner_id",
        "a.owner_id",
        "users",
        "inventory.asnRanges.columns.owner",
    ),
];

/// The row projection shared by the list candidate set, the detail read, the
/// locked preimage and the stored result of a write. `owner_name` is the
/// `users_owner` label of `a.owner_id`, read from the canonical owner table
/// rather than from the identity row that happens to share the UUID.
const ROW_COLUMNS: &str = "a.id, a.name, a.slug, a.rir_id, a.\"start\", a.\"end\", a.tenant_id, \
     a.description, a.comments, a.owner_id, o.name AS owner_name, a.custom_field_data";

/// The row source: the ASN range row and its canonical owner label.
const ROW_SOURCE: &str = " FROM ipam_asnrange a LEFT JOIN users_owner o ON o.id = a.owner_id";

/// Representation of an `ipam_asnrange` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct AsnRangeRecord {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub rir_id: Uuid,
    pub start: i64,
    pub end: i64,
    pub tenant_id: Option<Uuid>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub owner_id: Option<Uuid>,
    pub owner_name: Option<String>,
    pub custom_fields: Option<serde_json::Value>,
}

/// Input for creating a new `ipam_asnrange` row.
#[derive(Debug, Clone)]
pub struct NewAsnRange {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub rir_id: Uuid,
    pub start: i64,
    pub end: i64,
    pub tenant_id: Option<Uuid>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub owner_id: Option<Uuid>,
}

/// Fields that may be updated on an existing `ipam_asnrange` row.
///
/// `tenant_id` distinguishes an omitted field from an explicit `null` (which
/// clears the association); `name`, `slug`, `rir_id`, `start`, `end`,
/// `description` and `comments` treat `null` as an omission, exactly as the
/// public payload documents.
#[derive(Debug, Clone)]
pub struct UpdateAsnRange {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub rir_id: Option<Uuid>,
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub tenant_id: Option<Option<Uuid>>,
    pub description: Option<String>,
    pub comments: Option<String>,
}

/// Selection, paging and ordering for the ASN range collection, plus the
/// caller's typed Inventory row predicate.
pub struct AsnRangeListParams<'a> {
    pub rir_ids: &'a [Uuid],
    pub tenant_ids: &'a [Uuid],
    pub owner_ids: &'a [Uuid],
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<SortSpec>,
    pub visibility: Option<&'a VisibilityPredicate>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait AsnRangeRepository: Send + Sync {
    /// The one ASN range read. `visibility` is the caller's typed Inventory row
    /// predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<AsnRangeRecord>, AppError>;
    /// The filtered candidate set of one ASN range page. The caller's typed row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list(
        &self,
        params: AsnRangeListParams<'_>,
    ) -> Result<(Vec<AsnRangeRecord>, i64), AppError>;
    /// Insert one ASN range, decided by the canonical authorizer on the
    /// candidate row and on the RIR and tenant it attaches.
    async fn create(
        &self,
        new_asn_range: &NewAsnRange,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<AsnRangeRecord, AppError>;
    /// Apply the payload's own columns to the locked row. Tags, the owner and
    /// the import metadata belong to other owners and are never reset here.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateAsnRange,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<AsnRangeRecord>, AppError>;
    /// Bulk insert with the request's own per-item savepoints: every candidate
    /// and every supplied RIR and tenant is decided before the first insert, an
    /// authority refusal rolls the whole batch back, and a row conflict stays a
    /// per-item error while its siblings keep their outcomes.
    async fn bulk_create(
        &self,
        items: &[NewAsnRange],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<AsnRangeRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxAsnRangeRepository {
    pool: PgPool,
}

impl SqlxAsnRangeRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<AsnRangeRecord, AppError> {
        Ok(AsnRangeRecord {
            id: col::<Uuid>(row, "id")?,
            name: col::<String>(row, "name")?,
            slug: col::<String>(row, "slug")?,
            rir_id: col::<Uuid>(row, "rir_id")?,
            start: col::<i64>(row, "start")?,
            end: col::<i64>(row, "end")?,
            tenant_id: col::<Option<Uuid>>(row, "tenant_id")?,
            description: col::<Option<String>>(row, "description")?,
            comments: col::<Option<String>>(row, "comments")?,
            owner_id: col::<Option<Uuid>>(row, "owner_id")?,
            owner_name: col::<Option<String>>(row, "owner_name")?,
            custom_fields: col::<Option<serde_json::Value>>(row, "custom_field_data")?,
        })
    }

    fn definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(ASN_RANGE_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("ASN range content type is not registered".into()))
    }

    /// The exact policy projection: `ipam.asnrange` is a registered coarse
    /// public type, so its closed projection is the `object_type` discriminator
    /// and the registry declares no additional attribute keys. The candidate,
    /// the locked original and the stored response project identically.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": ASN_RANGE_CONTENT_TYPE })
    }

    /// The one canonical ASN range write transaction. Isolation and the shared
    /// membership/graph/field-catalog locks match every other native Inventory
    /// writer and keep the delete guard's own lock order, so the request decides
    /// against authority that is current when its row and reference locks are
    /// granted.
    async fn begin_mutation(&self) -> Result<sqlx::Transaction<'static, Postgres>, AppError> {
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
    /// `ipam_asnrange` row under the canonical `t` alias, so the shared
    /// visibility columns render unchanged and the joined owner label keeps its
    /// own alias.
    ///
    /// `ipam.asnrange` derives its coarse public policy row from the
    /// content-type registry and declares no attribute keys, so the projection
    /// carries no facet column: only the row id decides a row, exactly as the
    /// registry states.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        builder.push("EXISTS (SELECT 1 FROM ipam_asnrange t WHERE t.id = a.id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::definition()?),
        );
        builder.push(")");
        Ok(())
    }

    /// The filtered candidate projection: row columns, the owner label, the
    /// structural filters and the caller's row predicate. The page, its total
    /// and an empty page are all built from this same filtered set.
    fn push_candidates(
        builder: &mut QueryBuilder<Postgres>,
        rir_ids: &[Uuid],
        tenant_ids: &[Uuid],
        owner_ids: &[Uuid],
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        builder.push("SELECT ");
        builder.push(ROW_COLUMNS);
        builder.push(ROW_SOURCE);

        let mut where_state = WhereState::new();
        push_uuid_in(builder, &mut where_state, "a.rir_id", rir_ids);
        push_uuid_in(builder, &mut where_state, "a.tenant_id", tenant_ids);
        push_uuid_in(builder, &mut where_state, "a.owner_id", owner_ids);
        if let Some(predicate) = visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    /// The free-text search runs over the projected row aliases only, so it can
    /// neither match nor disclose a joined value outside the projection.
    fn push_search(builder: &mut QueryBuilder<Postgres>, search: Option<&str>) {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "q.name",
                "q.slug",
                "q.\"start\"",
                "q.\"end\"",
                "q.description",
                "q.comments",
            ],
            search,
        );
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for which values the request actually changes; only the
    /// ASN range row is locked (`FOR UPDATE OF a`), never the joined owner label.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<AsnRangeRecord>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(ROW_COLUMNS).push(ROW_SOURCE);
        query.push(" WHERE a.id = ");
        query.push_bind(id).push(" FOR UPDATE OF a");
        let Some(row) = query
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock asn_range: {}", e)))?
        else {
            return Ok(None);
        };
        Self::parse_row(&row).map(Some)
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds — including the owner label of the canonical
    /// owner table — rather than what the payload asked for.
    async fn stored_row(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<AsnRangeRecord, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(ROW_COLUMNS).push(ROW_SOURCE);
        query.push(" WHERE a.id = ");
        query.push_bind(id);
        let row = query
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to reload asn_range: {}", e)))?
            .ok_or_else(|| AppError::NotFound("ASN range not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Lock and authorize the supplied reference rows of one canonical type for
    /// `Read` on their own persisted identity.
    ///
    /// The rows are locked `FOR SHARE` in sorted UUID order so two ASN ranges
    /// sharing a reference cannot deadlock; the canonical registry names the
    /// table and the declared facet keys, so the referenced row's persisted
    /// values reach the evaluator rather than an untyped payload shape. A
    /// supplied id with no row is a refused request, not a silent NULL.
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

    /// Insert the scalar `ipam_asnrange` row. Only the payload's columns are
    /// named: `tags`, `custom_field_data`, `external_id` and `piping_synced_at`
    /// keep the schema defaults of their own owners rather than being written
    /// from the request.
    async fn insert_scalar(
        connection: &mut PgConnection,
        item: &NewAsnRange,
    ) -> Result<(), AppError> {
        let description = item.description.clone().unwrap_or_default();
        let comments = item.comments.clone().unwrap_or_default();

        sqlx::query(
            r#"
            INSERT INTO ipam_asnrange (
                id, custom_field_data, name, slug, rir_id, "start", "end",
                tenant_id, description, comments, owner_id
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, $8, $9, $10)
            "#,
        )
        .bind(item.id)
        .bind(&item.name)
        .bind(&item.slug)
        .bind(item.rir_id)
        .bind(item.start)
        .bind(item.end)
        .bind(item.tenant_id)
        .bind(&description)
        .bind(&comments)
        .bind(item.owner_id)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create asn_range: {}", e)))?;
        Ok(())
    }
}

impl AsnRangeRepository for SqlxAsnRangeRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<AsnRangeRecord>, AppError> {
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
            .map_err(|e| AppError::Database(format!("Failed to load asn_range: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list(
        &self,
        params: AsnRangeListParams<'_>,
    ) -> Result<(Vec<AsnRangeRecord>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;

        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT q.*, COUNT(*) OVER() AS total_count FROM (");
        Self::push_candidates(
            &mut builder,
            params.rir_ids,
            params.tenant_ids,
            params.owner_ids,
            params.visibility,
        )?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        push_order_by(
            &mut builder,
            ASN_RANGE_COLUMNS,
            params.sort.as_ref(),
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
            .map_err(|e| AppError::Database(format!("Failed to list asn_ranges: {}", e)))?;

        let total = match rows.first() {
            Some(row) => col::<i64>(row, "total_count")?,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM (");
                Self::push_candidates(
                    &mut count,
                    params.rir_ids,
                    params.tenant_ids,
                    params.owner_ids,
                    params.visibility,
                )?;
                count.push(") q");
                Self::push_search(&mut count, params.search.as_deref());
                count
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|e| AppError::Database(format!("Failed to count asn_ranges: {}", e)))?
            }
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<AsnRangeRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_asn_range: &NewAsnRange,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<AsnRangeRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_asn_range.id,
                Self::projection(),
            )
            .await?;
        // A create has no preimage, so the required RIR and the optional tenant
        // are both references this write attaches. Existence and read authority
        // are decided before the row write; the object decision above precedes
        // them so an unauthorized caller cannot probe reference existence.
        let mut references = Self::authorize_new_reference(
            &mut *transaction,
            authorize,
            ASN_RANGE_RIR_REFERENCE_CONTENT_TYPE,
            "rir_id",
            None,
            Some(new_asn_range.rir_id),
        )
        .await?;
        references.extend(
            Self::authorize_new_reference(
                &mut *transaction,
                authorize,
                ASN_RANGE_TENANT_REFERENCE_CONTENT_TYPE,
                "tenant_id",
                None,
                new_asn_range.tenant_id,
            )
            .await?,
        );

        Self::insert_scalar(&mut *transaction, new_asn_range).await?;
        // The insert and its FK/trigger waits can outlive the first decisions;
        // replay the stored row and every attached reference before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_asn_range.id,
                Self::projection(),
            )
            .await?;
        Self::recheck_references(&mut *transaction, authorize, &references).await?;
        let stored = Self::stored_row(&mut *transaction, new_asn_range.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateAsnRange,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<AsnRangeRecord>, AppError> {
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

        let name = changes
            .name
            .clone()
            .unwrap_or_else(|| original.name.clone());
        let slug = changes
            .slug
            .clone()
            .unwrap_or_else(|| original.slug.clone());
        let rir_id = changes.rir_id.unwrap_or(original.rir_id);
        let start = changes.start.unwrap_or(original.start);
        let end = changes.end.unwrap_or(original.end);
        let tenant_id = match &changes.tenant_id {
            Some(value) => *value,
            None => original.tenant_id,
        };
        let description = if changes.description.is_some() {
            changes.description.clone()
        } else {
            original.description.clone()
        };
        let comments = if changes.comments.is_some() {
            changes.comments.clone()
        } else {
            original.comments.clone()
        };

        // Only a newly attached RIR or tenant is an actual reference decision:
        // the stored value the payload does not change needs no new right.
        let mut references = Self::authorize_new_reference(
            &mut *transaction,
            authorize,
            ASN_RANGE_RIR_REFERENCE_CONTENT_TYPE,
            "rir_id",
            Some(original.rir_id),
            Some(rir_id),
        )
        .await?;
        references.extend(
            Self::authorize_new_reference(
                &mut *transaction,
                authorize,
                ASN_RANGE_TENANT_REFERENCE_CONTENT_TYPE,
                "tenant_id",
                original.tenant_id,
                tenant_id,
            )
            .await?,
        );

        let result = sqlx::query(
            r#"
            UPDATE ipam_asnrange
            SET name = $2, slug = $3, rir_id = $4, "start" = $5, "end" = $6,
                tenant_id = $7, description = $8, comments = $9
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(&slug)
        .bind(rir_id)
        .bind(start)
        .bind(end)
        .bind(tenant_id)
        .bind(description.clone().unwrap_or_default())
        .bind(comments.clone().unwrap_or_default())
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update asn_range: {}", e)))?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("ASN range not found".to_string()));
        }

        // Replay the stored row and every attached reference immediately before
        // commit; the write may have waited on a trigger or row lock.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        Self::recheck_references(&mut *transaction, authorize, &references).await?;
        // Only the payload's own columns are written above: tags, the owner, the
        // custom fields and the import metadata belong to other owners and
        // survive this statement untouched.
        let stored = Self::stored_row(&mut *transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn bulk_create(
        &self,
        items: &[NewAsnRange],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<AsnRangeRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // A deferred unique/FK violation would otherwise surface at the final
        // commit and roll back valid items too, so this batch checks its
        // constraints per item, exactly like every partial-success bulk insert.
        super::super::bulk_insert::prepare(&mut transaction).await?;

        // Every concrete candidate and every supplied RIR and tenant is decided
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
        let rir_ids: Vec<Uuid> = items.iter().map(|item| item.rir_id).collect();
        let mut references = Self::authorize_references(
            &mut *transaction,
            authorize,
            ASN_RANGE_RIR_REFERENCE_CONTENT_TYPE,
            "rir_id",
            &rir_ids,
        )
        .await?;
        let tenant_ids: Vec<Uuid> = items.iter().filter_map(|item| item.tenant_id).collect();
        references.extend(
            Self::authorize_references(
                &mut *transaction,
                authorize,
                ASN_RANGE_TENANT_REFERENCE_CONTENT_TYPE,
                "tenant_id",
                &tenant_ids,
            )
            .await?,
        );

        let created = super::super::bulk_insert::execute_in_transaction(
            &mut transaction,
            items,
            |connection, item| {
                Box::pin(async move {
                    if let Err(error) =
                        SqlxAsnRangeRepository::insert_scalar(connection, item).await
                    {
                        return Err(format!(
                            "Failed to insert asn_range '{}': {error}",
                            item.name
                        ));
                    }
                    SqlxAsnRangeRepository::stored_row(connection, item.id)
                        .await
                        .map_err(|error| {
                            format!("Failed to insert asn_range '{}': {error}", item.name)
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
        let retained: Vec<(Uuid, serde_json::Value)> = references
            .into_iter()
            .filter(|(id, _)| {
                created
                    .created
                    .iter()
                    .any(|row| row.rir_id == *id || row.tenant_id == Some(*id))
            })
            .collect();
        Self::recheck_references(&mut *transaction, authorize, &retained).await?;

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk asn_range insert: {}", e))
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
        // No table references `ipam_asnrange` today; the guard reports a real
        // inbound block if one ever appears instead of clearing or cascading it.
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "ipam_asnrange",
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
