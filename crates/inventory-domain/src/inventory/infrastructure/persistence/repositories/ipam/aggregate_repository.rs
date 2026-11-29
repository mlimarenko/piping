//! Aggregate repository — full CRUD over `ipam_aggregate`.
//!
//! Reads carry the caller's typed Inventory row predicate, so the page, its
//! total, an empty page and the detail describe one visible set. The two
//! hydrated labels — the RIR name and the tenant name — are gated by their own
//! class's read scope, while the structural `rir_id`/`tenant_id` and the
//! aggregate row stay visible. Search and ordering name only the projected
//! candidate aliases, so neither can read a label the caller may not see. Every
//! mutation is decided on the candidate row or the locked persisted row by
//! [`InventoryMutationAuthorizer`] inside the one write transaction that applies
//! it.
//!
//! The `prefix` column is a Postgres `cidr`; it is read via a `::text` cast and
//! written via a `$2::cidr` cast, matching `prefix_repository` /
//! `ip_range_repository` for network columns. Normalisation belongs to Postgres,
//! and every write returns the stored row, so the response carries the stored
//! network rather than the payload's spelling of it.
//!
//! `ipam_aggregate` carries `owner_id`, `tags`, `external_id`,
//! `piping_synced_at` and `custom_field_data` outside the REST payload. Those
//! columns belong to other owners and are written only by their own paths: the
//! statements below name the payload's columns explicitly, so a payload write
//! cannot reset them. `owner_id` is a `users_owner` relationship, not an
//! Inventory identity, so no owner read is synthesized here.
//!
//! `ipam_aggregate` has no inbound foreign key: its `owner_id`, `rir_id` and
//! `tenant_id` are outgoing. The delete guard therefore reports a real inbound
//! block if one ever appears instead of manufacturing a child guard, and the
//! prefix row an aggregate partly covers is related by address space, not by a
//! stored reference.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row};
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

/// Canonical content-type token of an aggregate row.
pub const AGGREGATE_CONTENT_TYPE: &str = "ipam.aggregate";

/// Canonical content type of the RIR label hydrated on the collection read.
pub const AGGREGATE_RIR_LABEL_CONTENT_TYPE: &str = "ipam.rir";

/// Canonical content type of the tenant label hydrated on the collection read.
pub const AGGREGATE_TENANT_LABEL_CONTENT_TYPE: &str = "tenancy.tenant";

/// The sortable/filterable columns of one aggregate page.
///
/// Ordering names the candidate projection aliases of the `q` subquery, so a
/// sort key can only read a value the row projection already decided — never a
/// joined RIR or tenant name the caller may not read. The two UUID filters run
/// inside the candidate set, where the aggregate row alias `a` is in scope.
pub const AGGREGATE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "prefix",
        "q.prefix_cidr",
        "inventory.resources.fields.prefix",
    ),
    ListColumn::fk_filter(
        "rir",
        "q.rir_id",
        "rir_id",
        "a.rir_id",
        "rirs",
        "inventory.resources.fields.rir",
    ),
    ListColumn::sortable("rirName", "q.rir_name", "inventory.resources.fields.rir"),
    ListColumn::fk_filter(
        "tenant",
        "q.tenant_id",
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
        "date_added",
        "q.date_added",
        "inventory.resources.fields.dateAdded",
    ),
    ListColumn::sortable(
        "description",
        "q.description",
        "inventory.resources.fields.description",
    ),
    ListColumn::sortable(
        "comments",
        "q.comments",
        "inventory.resources.fields.comments",
    ),
];

/// The row projection shared by the list candidate set, the detail read and the
/// locked preimage/stored result of a write. Under the `a` alias the typed
/// predicate compiler, the search and the ordering all name the same row.
///
/// `prefix` is the API value (text) and `prefix_cidr` keeps the stored network
/// type, so the collection keeps its network ordering without ordering on a text
/// rendering. Neither alias is a joined name.
const ROW_COLUMNS: &str = "a.id, a.external_id, a.prefix::text AS prefix, a.prefix AS prefix_cidr, \
     a.rir_id, a.tenant_id, a.date_added, a.description, a.comments, a.owner_id, a.tags, \
     a.custom_field_data, a.piping_synced_at";

/// The caller's read scope of each hydrated aggregate label.
///
/// `None` means the caller may read every row of that class; `Some(predicate)`
/// renders the name only for the referenced row the predicate admits. The
/// aggregate row, its total and every structural FK id are never decided here.
#[derive(Debug, Clone, Copy, Default)]
pub struct AggregateLabelVisibility<'a> {
    pub rir: Option<&'a VisibilityPredicate>,
    pub tenant: Option<&'a VisibilityPredicate>,
}

/// Representation of an `ipam_aggregate` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct AggregateRecord {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub prefix: String,
    pub rir_id: Uuid,
    pub tenant_id: Option<Uuid>,
    pub date_added: Option<chrono::NaiveDate>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
    pub custom_fields: Option<serde_json::Value>,
    pub piping_synced_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Hydrated list row for `ipam_aggregate` — includes the RIR and tenant names
/// resolved via LEFT JOIN for the collection list endpoint.
#[derive(Debug, Clone)]
pub struct AggregateListItem {
    pub record: AggregateRecord,
    pub rir_name: Option<String>,
    pub tenant_name: Option<String>,
}

/// Input for creating a new `ipam_aggregate` row.
#[derive(Debug, Clone)]
pub struct NewAggregate {
    pub id: Uuid,
    pub prefix: String,
    pub rir_id: Uuid,
    pub tenant_id: Option<Uuid>,
    pub date_added: Option<chrono::NaiveDate>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub owner_id: Option<Uuid>,
}

/// Fields that may be updated on an existing `ipam_aggregate` row.
///
/// `tenant_id` and `date_added` distinguish an omitted field from an explicit
/// `null` (which clears the association or the date); `prefix`, `rir_id`,
/// `description` and `comments` treat `null` as an omission, exactly as the
/// public payload does.
#[derive(Debug, Clone)]
pub struct UpdateAggregate {
    pub prefix: Option<String>,
    pub rir_id: Option<Uuid>,
    pub tenant_id: Option<Option<Uuid>>,
    pub date_added: Option<Option<chrono::NaiveDate>>,
    pub description: Option<String>,
    pub comments: Option<String>,
}

/// Selection, paging and ordering for the aggregate collection, plus the
/// caller's typed Inventory row predicate and the label scopes.
pub struct AggregateListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub rir_ids: &'a [Uuid],
    pub tenant_ids: &'a [Uuid],
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    pub visibility: Option<&'a VisibilityPredicate>,
    pub labels: AggregateLabelVisibility<'a>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait AggregateRepository: Send + Sync {
    /// The one aggregate read. `visibility` is the caller's typed Inventory row
    /// predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<AggregateRecord>, AppError>;
    /// The filtered candidate set of one aggregate page. The caller's typed row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list(
        &self,
        params: AggregateListParams<'_>,
    ) -> Result<(Vec<AggregateListItem>, i64), AppError>;
    /// Insert one aggregate, decided by the canonical authorizer on the
    /// candidate row and on the RIR and tenant it attaches.
    async fn create(
        &self,
        new_aggregate: &NewAggregate,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<AggregateRecord, AppError>;
    /// Apply the payload's own columns to the locked row. Tags, the owner and
    /// the import metadata belong to other owners and are never reset here.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateAggregate,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<AggregateRecord>, AppError>;
    /// Bulk insert with the request's own per-item savepoints: every candidate
    /// and every supplied RIR and tenant is decided before the first insert, an
    /// authority refusal rolls the whole batch back, and a row conflict stays a
    /// per-item error while its siblings keep their outcomes.
    async fn bulk_create(
        &self,
        items: &[NewAggregate],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<AggregateRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxAggregateRepository {
    pool: PgPool,
}

impl SqlxAggregateRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<AggregateRecord, AppError> {
        Ok(AggregateRecord {
            id: col::<Uuid>(row, "id")?,
            external_id: col::<Option<i64>>(row, "external_id")?,
            prefix: col::<String>(row, "prefix")?,
            rir_id: col::<Uuid>(row, "rir_id")?,
            tenant_id: col::<Option<Uuid>>(row, "tenant_id")?,
            date_added: col::<Option<chrono::NaiveDate>>(row, "date_added")?,
            description: col::<Option<String>>(row, "description")?,
            comments: col::<Option<String>>(row, "comments")?,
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
        content_type::by_token(AGGREGATE_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("Aggregate content type is not registered".into()))
    }

    /// The exact policy projection: `ipam.aggregate` is a registered coarse
    /// public type, so its closed projection is the `object_type` discriminator
    /// and the registry declares no additional attribute keys. The candidate,
    /// the locked original and the stored response project identically.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": AGGREGATE_CONTENT_TYPE })
    }

    /// The one canonical aggregate write transaction. Isolation and the shared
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
    /// `ipam_aggregate` row under the canonical `t` alias, so the shared
    /// visibility columns render unchanged and the joined labels keep their own
    /// aliases.
    ///
    /// `ipam.aggregate` derives its coarse public policy row from the
    /// content-type registry and declares no attribute keys, so the projection
    /// carries no facet column: only the row id decides a row, exactly as the
    /// registry states.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        builder.push("EXISTS (SELECT 1 FROM ipam_aggregate t WHERE t.id = a.id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::definition()?),
        );
        builder.push(")");
        Ok(())
    }

    /// Push one hydrated label under its own class's read scope.
    ///
    /// `token` names the referenced class, `fk` the aggregate's structural
    /// column, `join` the `LEFT JOIN` alias that carries the name, and `alias`
    /// the projected label. A referenced row the caller may not read contributes
    /// `NULL` while its structural FK id and the aggregate row stay visible; a
    /// referenced row that no longer exists is covered by the same `EXISTS` and
    /// renders with no label.
    fn push_label(
        builder: &mut QueryBuilder<Postgres>,
        token: &str,
        fk: &str,
        join: &str,
        alias: &str,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let Some(predicate) = visibility else {
            builder.push(join);
            builder.push(".name AS ");
            builder.push(alias);
            return Ok(());
        };
        let definition = content_type::by_token(token)
            .ok_or_else(|| AppError::Internal(format!("Label type {token} is not registered")))?;
        builder.push("CASE WHEN EXISTS (SELECT 1 FROM ");
        builder.push(definition.table);
        builder.push(" t WHERE t.id = a.");
        builder.push(fk);
        builder.push(" AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(") THEN ");
        builder.push(join);
        builder.push(".name ELSE NULL END AS ");
        builder.push(alias);
        Ok(())
    }

    /// The one hydrated-candidate projection: row columns, the two scoped
    /// labels, the joins they read, and the structural filters plus the caller's
    /// row predicate. The page, its total and an empty page are all built from
    /// this same filtered set.
    fn push_candidates(
        builder: &mut QueryBuilder<Postgres>,
        rir_ids: &[Uuid],
        tenant_ids: &[Uuid],
        visibility: Option<&VisibilityPredicate>,
        labels: AggregateLabelVisibility<'_>,
    ) -> Result<(), AppError> {
        builder.push("SELECT ");
        builder.push(ROW_COLUMNS);
        builder.push(", ");
        Self::push_label(
            builder,
            AGGREGATE_RIR_LABEL_CONTENT_TYPE,
            "rir_id",
            "rir",
            "rir_name",
            labels.rir,
        )?;
        builder.push(", ");
        Self::push_label(
            builder,
            AGGREGATE_TENANT_LABEL_CONTENT_TYPE,
            "tenant_id",
            "tenant",
            "tenant_name",
            labels.tenant,
        )?;
        builder.push(
            r#"
            FROM ipam_aggregate a
            LEFT JOIN ipam_rir rir ON rir.id = a.rir_id
            LEFT JOIN tenancy_tenant tenant ON tenant.id = a.tenant_id
            "#,
        );

        let mut where_state = WhereState::new();
        push_uuid_in(builder, &mut where_state, "a.rir_id", rir_ids);
        push_uuid_in(builder, &mut where_state, "a.tenant_id", tenant_ids);
        if let Some(predicate) = visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    /// The free-text search runs over the projected row and label aliases only,
    /// so it can neither match nor disclose a referenced row the caller cannot
    /// read.
    fn push_search(builder: &mut QueryBuilder<Postgres>, search: Option<&str>) {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "q.prefix",
                "q.description",
                "q.comments",
                "q.rir_name",
                "q.tenant_name",
            ],
            search,
        );
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for which values the request actually changes.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<AggregateRecord>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(ROW_COLUMNS)
            .push(" FROM ipam_aggregate a WHERE a.id = ");
        query.push_bind(id).push(" FOR UPDATE");
        let Some(row) = query
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock aggregate: {}", e)))?
        else {
            return Ok(None);
        };
        Self::parse_row(&row).map(Some)
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds rather than what the payload asked for. This is
    /// also what makes the `cidr` column round-trip visible: the value is the
    /// network Postgres stored, not the request spelling.
    async fn stored_row(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<AggregateRecord, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(ROW_COLUMNS)
            .push(" FROM ipam_aggregate a WHERE a.id = ");
        query.push_bind(id);
        let row = query
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to reload aggregate: {}", e)))?
            .ok_or_else(|| AppError::NotFound("Aggregate not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Lock and authorize the supplied reference rows of one canonical type for
    /// `Read` on their own persisted identity.
    ///
    /// The rows are locked `FOR SHARE` in sorted UUID order so two aggregates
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

    /// Insert the scalar `ipam_aggregate` row. Only the payload's columns are
    /// named: `tags` and `custom_field_data` keep the schema defaults of their
    /// own owners rather than being written from the request.
    async fn insert_scalar(
        connection: &mut PgConnection,
        item: &NewAggregate,
    ) -> Result<(), AppError> {
        let description = item.description.clone().unwrap_or_default();
        let comments = item.comments.clone().unwrap_or_default();

        sqlx::query(
            r#"
            INSERT INTO ipam_aggregate (
                id, custom_field_data, prefix, date_added, description,
                rir_id, tenant_id, comments, owner_id, tags
            )
            VALUES ($1, '{}'::jsonb, $2::cidr, $3, $4, $5, $6, $7, $8, '{}')
            "#,
        )
        .bind(item.id)
        .bind(&item.prefix)
        .bind(item.date_added)
        .bind(&description)
        .bind(item.rir_id)
        .bind(item.tenant_id)
        .bind(&comments)
        .bind(item.owner_id)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create aggregate: {}", e)))?;
        Ok(())
    }
}

impl AggregateRepository for SqlxAggregateRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<AggregateRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder
            .push(ROW_COLUMNS)
            .push(" FROM ipam_aggregate a WHERE a.id = ");
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load aggregate: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list(
        &self,
        params: AggregateListParams<'_>,
    ) -> Result<(Vec<AggregateListItem>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;

        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT q.*, COUNT(*) OVER() AS total_count FROM (");
        Self::push_candidates(
            &mut builder,
            params.rir_ids,
            params.tenant_ids,
            params.visibility,
            params.labels,
        )?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        push_order_by(
            &mut builder,
            AGGREGATE_COLUMNS,
            params.sort.as_ref(),
            "q.prefix_cidr",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list aggregates: {}", e)))?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read aggregate total_count: {}", e))
            })?,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM (");
                Self::push_candidates(
                    &mut count,
                    params.rir_ids,
                    params.tenant_ids,
                    params.visibility,
                    params.labels,
                )?;
                count.push(") q");
                Self::push_search(&mut count, params.search.as_deref());
                count
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|e| AppError::Database(format!("Failed to count aggregates: {}", e)))?
            }
        };
        let items = rows
            .iter()
            .map(|row| {
                Ok(AggregateListItem {
                    record: Self::parse_row(row)?,
                    rir_name: col::<Option<String>>(row, "rir_name")?,
                    tenant_name: col::<Option<String>>(row, "tenant_name")?,
                })
            })
            .collect::<Result<Vec<AggregateListItem>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_aggregate: &NewAggregate,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<AggregateRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_aggregate.id,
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
            AGGREGATE_RIR_LABEL_CONTENT_TYPE,
            "rir_id",
            None,
            Some(new_aggregate.rir_id),
        )
        .await?;
        references.extend(
            Self::authorize_new_reference(
                &mut *transaction,
                authorize,
                AGGREGATE_TENANT_LABEL_CONTENT_TYPE,
                "tenant_id",
                None,
                new_aggregate.tenant_id,
            )
            .await?,
        );

        Self::insert_scalar(&mut *transaction, new_aggregate).await?;
        // The insert and its FK/trigger waits can outlive the first decisions;
        // replay the stored row and every attached reference before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_aggregate.id,
                Self::projection(),
            )
            .await?;
        Self::recheck_references(&mut *transaction, authorize, &references).await?;
        let stored = Self::stored_row(&mut *transaction, new_aggregate.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateAggregate,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<AggregateRecord>, AppError> {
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

        let prefix = changes
            .prefix
            .clone()
            .unwrap_or_else(|| original.prefix.clone());
        let rir_id = changes.rir_id.unwrap_or(original.rir_id);
        let tenant_id = match &changes.tenant_id {
            Some(value) => *value,
            None => original.tenant_id,
        };
        let date_added = match &changes.date_added {
            Some(value) => *value,
            None => original.date_added,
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
            AGGREGATE_RIR_LABEL_CONTENT_TYPE,
            "rir_id",
            Some(original.rir_id),
            Some(rir_id),
        )
        .await?;
        references.extend(
            Self::authorize_new_reference(
                &mut *transaction,
                authorize,
                AGGREGATE_TENANT_LABEL_CONTENT_TYPE,
                "tenant_id",
                original.tenant_id,
                tenant_id,
            )
            .await?,
        );

        let result = sqlx::query(
            r#"
            UPDATE ipam_aggregate
            SET prefix = $2::cidr, rir_id = $3, tenant_id = $4,
                date_added = $5, description = $6, comments = $7
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&prefix)
        .bind(rir_id)
        .bind(tenant_id)
        .bind(date_added)
        .bind(description.clone().unwrap_or_default())
        .bind(comments.clone().unwrap_or_default())
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update aggregate: {}", e)))?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Aggregate not found".to_string()));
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
        items: &[NewAggregate],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<AggregateRecord>, AppError> {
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
            AGGREGATE_RIR_LABEL_CONTENT_TYPE,
            "rir_id",
            &rir_ids,
        )
        .await?;
        let tenant_ids: Vec<Uuid> = items.iter().filter_map(|item| item.tenant_id).collect();
        references.extend(
            Self::authorize_references(
                &mut *transaction,
                authorize,
                AGGREGATE_TENANT_LABEL_CONTENT_TYPE,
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
                        SqlxAggregateRepository::insert_scalar(connection, item).await
                    {
                        return Err(format!(
                            "Failed to insert aggregate '{}': {error}",
                            item.prefix
                        ));
                    }
                    SqlxAggregateRepository::stored_row(connection, item.id)
                        .await
                        .map_err(|error| {
                            format!("Failed to insert aggregate '{}': {error}", item.prefix)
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
            AppError::Database(format!("Failed to commit bulk aggregate insert: {}", e))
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
        // No table references `ipam_aggregate` today; the guard reports a real
        // inbound block if one ever appears instead of clearing or cascading it.
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "ipam_aggregate",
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
