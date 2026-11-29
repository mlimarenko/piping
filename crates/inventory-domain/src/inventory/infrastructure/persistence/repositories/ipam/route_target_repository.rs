//! Route target repository — full CRUD over `ipam_routetarget`.
//!
//! Reads carry the caller's typed Inventory row predicate, so the page, its
//! total, an empty page and the detail describe one visible set. The hydrated
//! tenant name is gated by the tenant class's own read scope while the
//! structural `tenant_id` stays visible. Every mutation is decided on the
//! candidate row or the locked persisted row by [`InventoryMutationAuthorizer`]
//! inside the one write transaction that applies it.
//!
//! `ipam_routetarget` carries `owner_id`, `tags`, `external_id`,
//! `piping_synced_at`, `comments` and `custom_field_data` outside the REST
//! payload. Those columns belong to other owners and are written only by their
//! own paths: the statements below name the payload's columns explicitly, so a
//! payload write cannot reset them.
//!
//! Four NetBox relation tables point at this row — `ipam_vrf_import_targets`,
//! `ipam_vrf_export_targets`, `vpn_l2vpn_import_targets` and
//! `vpn_l2vpn_export_targets` — and all four are `NO ACTION` deferred foreign
//! keys. They are consumer links owned by the VRF and L2VPN writers, so a delete
//! guard reports the block instead of clearing or cascading them.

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

/// Canonical content-type token of a route-target row.
pub const ROUTE_TARGET_CONTENT_TYPE: &str = "ipam.routetarget";

/// Canonical content type of the tenant label hydrated on the collection read.
pub const ROUTE_TARGET_TENANT_LABEL_CONTENT_TYPE: &str = "tenancy.tenant";

/// The sortable/filterable columns of one route-target page. The expressions
/// name the candidate projection alias `q`, which carries the hydrated,
/// scope-gated tenant name, so ordering and search never read the joined tenant
/// name of a row the caller cannot see.
pub const ROUTE_TARGET_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "q.name", "inventory.resources.fields.name"),
    ListColumn::sortable(
        "description",
        "q.description",
        "inventory.resources.fields.description",
    ),
    ListColumn::fk_filter(
        "tenant",
        "q.tenant_id",
        "tenant_id",
        "rt.tenant_id",
        "tenants",
        "inventory.resources.fields.tenant",
    ),
    ListColumn::sortable(
        "tenantName",
        "q.tenant_name",
        "inventory.resources.fields.tenant",
    ),
];

/// The row projection shared by the list candidate set, the detail read and the
/// stored result of a write. Under the `rt` alias the typed predicate compiler,
/// the search and the ordering all name the same row.
const ROW_COLUMNS: &str = "rt.id, rt.external_id, rt.name, rt.description, rt.tenant_id, \
     rt.owner_id, rt.tags, rt.custom_field_data, rt.piping_synced_at";

/// The caller's read scope of the hydrated route-target tenant label.
///
/// `None` means the caller may read every tenant row; `Some(predicate)` renders
/// the name only for a tenant that predicate admits. The route-target row, its
/// total and every structural FK id are never decided here.
#[derive(Debug, Clone, Copy, Default)]
pub struct RouteTargetLabelVisibility<'a> {
    pub tenant: Option<&'a VisibilityPredicate>,
}

/// Representation of an `ipam_routetarget` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct RouteTargetRecord {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub name: String,
    pub description: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
    pub custom_fields: Option<serde_json::Value>,
    pub piping_synced_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Hydrated list row for `ipam_routetarget` — includes the tenant name resolved
/// via LEFT JOIN for the collection list endpoint.
#[derive(Debug, Clone)]
pub struct RouteTargetListItem {
    pub record: RouteTargetRecord,
    pub tenant_name: Option<String>,
}

/// Input for creating a new `ipam_routetarget` row.
#[derive(Debug, Clone)]
pub struct NewRouteTarget {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub owner_id: Option<Uuid>,
}

/// Fields that may be updated on an existing `ipam_routetarget` row.
#[derive(Debug, Clone)]
pub struct UpdateRouteTarget {
    pub name: Option<String>,
    pub description: Option<String>,
    pub tenant_id: Option<Uuid>,
}

/// Selection, paging and ordering for the route-target collection, plus the
/// caller's typed Inventory row predicate and the tenant-label scope.
pub struct RouteTargetListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub tenant_ids: &'a [Uuid],
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    pub visibility: Option<&'a VisibilityPredicate>,
    pub labels: RouteTargetLabelVisibility<'a>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait RouteTargetRepository: Send + Sync {
    /// The one route-target read. `visibility` is the caller's typed Inventory
    /// row predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<RouteTargetRecord>, AppError>;
    /// The filtered candidate set of one route-target page. The caller's typed
    /// row predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list(
        &self,
        params: RouteTargetListParams<'_>,
    ) -> Result<(Vec<RouteTargetListItem>, i64), AppError>;
    /// Insert one route target, decided by the canonical authorizer on the
    /// candidate row.
    async fn create(
        &self,
        new_target: &NewRouteTarget,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<RouteTargetRecord, AppError>;
    /// Apply the payload's own columns to the locked row. Tags, the owner, the
    /// comments and the import metadata belong to other owners and are never
    /// reset here.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateRouteTarget,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<RouteTargetRecord>, AppError>;
    /// Bulk insert with the request's own per-item savepoints: every candidate
    /// and every supplied tenant is decided before the first insert, an
    /// authority refusal rolls the whole batch back, and a row conflict stays a
    /// per-item error while its siblings keep their outcomes.
    async fn bulk_create(
        &self,
        items: &[NewRouteTarget],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<RouteTargetRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxRouteTargetRepository {
    pool: PgPool,
}

impl SqlxRouteTargetRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<RouteTargetRecord, AppError> {
        Ok(RouteTargetRecord {
            id: col::<Uuid>(row, "id")?,
            external_id: col::<Option<i64>>(row, "external_id")?,
            name: col::<String>(row, "name")?,
            description: col::<Option<String>>(row, "description")?,
            tenant_id: col::<Option<Uuid>>(row, "tenant_id")?,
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
        content_type::by_token(ROUTE_TARGET_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("Route target content type is not registered".into()))
    }

    /// The exact policy projection: `ipam.routetarget` is a registered coarse
    /// public type, so its closed projection is the `object_type` discriminator
    /// and the registry declares no additional attribute keys. The candidate,
    /// the locked original and the stored response project identically.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": ROUTE_TARGET_CONTENT_TYPE })
    }

    /// The one canonical route-target write transaction. Isolation and the
    /// shared membership/graph locks match every other native Inventory writer,
    /// so the request decides against authority that is current when its row and
    /// reference locks are granted.
    async fn begin_mutation(&self) -> Result<sqlx::Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    /// The caller's row predicate as a correlated `EXISTS` over the same
    /// `ipam_routetarget` row under the canonical `t` alias, so the shared
    /// visibility columns render unchanged and the joined tenant label keeps its
    /// own `t`.
    ///
    /// `ipam.routetarget` derives its coarse public policy row from the
    /// content-type registry and declares no attribute keys, so the projection
    /// carries no facet column: only the row id decides a row, exactly as the
    /// registry states.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        builder.push("EXISTS (SELECT 1 FROM ipam_routetarget t WHERE t.id = rt.id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::definition()?),
        );
        builder.push(")");
        Ok(())
    }

    /// Push the hydrated tenant label under the tenant class's own scope. A
    /// tenant the caller may not read contributes `NULL` while its structural FK
    /// id and the route-target row stay visible; the alias is also the only
    /// expression search and ordering see. A tenant row that no longer exists is
    /// covered by the same `EXISTS`: the route-target row keeps rendering with
    /// no label.
    fn push_tenant_label(
        builder: &mut QueryBuilder<Postgres>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let Some(predicate) = visibility else {
            builder.push("t.name AS tenant_name");
            return Ok(());
        };
        let definition = content_type::by_token(ROUTE_TARGET_TENANT_LABEL_CONTENT_TYPE)
            .ok_or_else(|| {
                AppError::Internal("Tenant label content type is not registered".into())
            })?;
        builder.push(
            "CASE WHEN EXISTS (SELECT 1 FROM tenancy_tenant t WHERE t.id = rt.tenant_id AND ",
        );
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(") THEN t.name ELSE NULL END AS tenant_name");
        Ok(())
    }

    /// The one hydrated-candidate projection: row columns, the scoped tenant
    /// label, the join it reads, and every non-search filter plus the caller's
    /// row predicate. The page, its total and an empty page are all built from
    /// this same filtered set.
    fn push_candidates(
        builder: &mut QueryBuilder<Postgres>,
        tenant_ids: &[Uuid],
        visibility: Option<&VisibilityPredicate>,
        labels: RouteTargetLabelVisibility<'_>,
    ) -> Result<(), AppError> {
        builder.push("SELECT ");
        builder.push(ROW_COLUMNS);
        builder.push(", ");
        Self::push_tenant_label(builder, labels.tenant)?;
        builder.push(
            r#"
            FROM ipam_routetarget rt
            LEFT JOIN tenancy_tenant t ON t.id = rt.tenant_id
            "#,
        );

        let mut where_state = WhereState::new();
        push_uuid_in(builder, &mut where_state, "rt.tenant_id", tenant_ids);
        if let Some(predicate) = visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    /// The free-text search runs over the projected row and label aliases only,
    /// so it can neither match nor disclose a tenant the caller cannot read.
    fn push_search(builder: &mut QueryBuilder<Postgres>, search: Option<&str>) {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &["q.name", "q.description", "q.tenant_name"],
            search,
        );
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for which values the request actually changes.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<RouteTargetRecord>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(ROW_COLUMNS)
            .push(" FROM ipam_routetarget rt WHERE rt.id = ");
        query.push_bind(id).push(" FOR UPDATE");
        let Some(row) = query
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock route_target: {}", e)))?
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
    ) -> Result<RouteTargetRecord, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(ROW_COLUMNS)
            .push(" FROM ipam_routetarget rt WHERE rt.id = ");
        query.push_bind(id);
        let row = query
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to reload route_target: {}", e)))?
            .ok_or_else(|| AppError::NotFound("Route target not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Authorize the supplied tenant rows for `Read` on their own persisted
    /// identity. The rows are locked `FOR SHARE` in sorted UUID order so two
    /// route targets sharing a tenant cannot deadlock; the canonical registry
    /// names the table and the declared facet keys, so `tenancy.tenant`'s
    /// persisted values reach the evaluator rather than an untyped payload shape.
    /// A supplied id with no row is a refused request, not a silent NULL.
    async fn authorize_tenants(
        connection: &mut PgConnection,
        authorize: &mut dyn InventoryMutationAuthorizer,
        tenant_ids: &[Uuid],
    ) -> Result<Vec<(Uuid, serde_json::Value)>, AppError> {
        let mut ids = tenant_ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let definition = content_type::by_token(ROUTE_TARGET_TENANT_LABEL_CONTENT_TYPE)
            .ok_or_else(|| {
                AppError::Internal("Reference type tenancy.tenant is not registered".into())
            })?;
        let declared =
            content_type::inventory_type_attribute_keys(ROUTE_TARGET_TENANT_LABEL_CONTENT_TYPE)
                .ok_or_else(|| {
                    AppError::Internal(
                        "Reference type tenancy.tenant has no inventory policy".into(),
                    )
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
            .map_err(|e| AppError::Database(format!("Failed to lock tenant_id: {}", e)))?;
        if rows.len() != ids.len() {
            return Err(AppError::Validation("tenant_id does not exist".to_string()));
        }
        let mut references = Vec::with_capacity(rows.len());
        for row in rows {
            let id: Uuid = col::<Uuid>(&row, "id")?;
            let record: serde_json::Value = col::<serde_json::Value>(&row, "record")?;
            let mut attributes = serde_json::Map::new();
            attributes.insert(
                "object_type".to_string(),
                serde_json::json!(ROUTE_TARGET_TENANT_LABEL_CONTENT_TYPE),
            );
            for key in declared {
                let value = record.get(*key).ok_or_else(|| {
                    AppError::Internal(format!(
                        "Reference projection of {ROUTE_TARGET_TENANT_LABEL_CONTENT_TYPE} omits declared key {key}"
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

    /// Decide the tenant this write newly attaches. A create has no preimage, so
    /// every supplied tenant is new; an update compares against the locked
    /// original, so a retained tenant needs no new read right and a removed one
    /// is only detached.
    async fn authorize_new_tenant(
        connection: &mut PgConnection,
        authorize: &mut dyn InventoryMutationAuthorizer,
        original: Option<&RouteTargetRecord>,
        tenant_id: Option<Uuid>,
    ) -> Result<Vec<(Uuid, serde_json::Value)>, AppError> {
        let Some(id) = tenant_id else {
            return Ok(Vec::new());
        };
        if original.is_some_and(|row| row.tenant_id == Some(id)) {
            return Ok(Vec::new());
        }
        Self::authorize_tenants(connection, authorize, &[id]).await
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

    /// Insert the scalar `ipam_routetarget` row. Only the payload's columns are
    /// named: `comments`, `tags` and `custom_field_data` keep the schema defaults
    /// of their own owners rather than being written from the request.
    async fn insert_scalar(
        connection: &mut PgConnection,
        item: &NewRouteTarget,
    ) -> Result<(), AppError> {
        let description = item.description.clone().unwrap_or_default();

        sqlx::query(
            r#"
            INSERT INTO ipam_routetarget (
                id, custom_field_data, name, description, tenant_id, comments,
                owner_id, tags
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, '', $5, '{}')
            "#,
        )
        .bind(item.id)
        .bind(&item.name)
        .bind(&description)
        .bind(item.tenant_id)
        .bind(item.owner_id)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create route_target: {}", e)))?;
        Ok(())
    }
}

impl RouteTargetRepository for SqlxRouteTargetRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<RouteTargetRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder
            .push(ROW_COLUMNS)
            .push(" FROM ipam_routetarget rt WHERE rt.id = ");
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load route_target: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list(
        &self,
        params: RouteTargetListParams<'_>,
    ) -> Result<(Vec<RouteTargetListItem>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;

        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT q.*, COUNT(*) OVER() AS total_count FROM (");
        Self::push_candidates(
            &mut builder,
            params.tenant_ids,
            params.visibility,
            params.labels,
        )?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        push_order_by(
            &mut builder,
            ROUTE_TARGET_COLUMNS,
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
            .map_err(|e| AppError::Database(format!("Failed to list route_targets: {}", e)))?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read route_target total_count: {}", e))
            })?,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM (");
                Self::push_candidates(
                    &mut count,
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
                    .map_err(|e| {
                        AppError::Database(format!("Failed to count route_targets: {}", e))
                    })?
            }
        };
        let items = rows
            .iter()
            .map(|row| {
                Ok(RouteTargetListItem {
                    record: Self::parse_row(row)?,
                    tenant_name: col::<Option<String>>(row, "tenant_name")?,
                })
            })
            .collect::<Result<Vec<RouteTargetListItem>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_target: &NewRouteTarget,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<RouteTargetRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_target.id,
                Self::projection(),
            )
            .await?;
        // A create has no preimage, so every supplied tenant is one this write
        // attaches. Existence and read authority are decided before the row
        // write; the object decision above precedes them so an unauthorized
        // caller cannot probe tenant existence.
        let references =
            Self::authorize_new_tenant(&mut *transaction, authorize, None, new_target.tenant_id)
                .await?;
        Self::insert_scalar(&mut *transaction, new_target).await?;
        // The insert and its FK/trigger waits can outlive the first decisions;
        // replay the stored row and every attached reference before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_target.id,
                Self::projection(),
            )
            .await?;
        Self::recheck_references(&mut *transaction, authorize, &references).await?;
        let stored = Self::stored_row(&mut *transaction, new_target.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateRouteTarget,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<RouteTargetRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *transaction, id).await? else {
            return Ok(None);
        };
        // The object decision precedes every data-dependent guard, so an
        // unauthorized caller cannot distinguish a readable row from one whose
        // stored tenant would refuse the request.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;

        let name = changes
            .name
            .clone()
            .unwrap_or_else(|| original.name.clone());
        let description = if changes.description.is_some() {
            changes.description.clone()
        } else {
            original.description.clone()
        };
        let tenant_id = if changes.tenant_id.is_some() {
            changes.tenant_id
        } else {
            original.tenant_id
        };

        // Only a newly attached tenant is an actual reference decision: the
        // stored value the payload does not change needs no new right.
        let references =
            Self::authorize_new_tenant(&mut *transaction, authorize, Some(&original), tenant_id)
                .await?;

        let result = sqlx::query(
            r#"
            UPDATE ipam_routetarget
            SET name = $2, description = $3, tenant_id = $4
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(description.clone().unwrap_or_default())
        .bind(tenant_id)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update route_target: {}", e)))?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Route target not found".to_string()));
        }

        // Replay the stored row and attached reference immediately before
        // commit; the write may have waited on a trigger or row lock.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        Self::recheck_references(&mut *transaction, authorize, &references).await?;
        // Only the payload's own columns are written above: tags, the owner, the
        // comments, the custom fields and the import metadata belong to other
        // owners and survive this statement untouched.
        let stored = Self::stored_row(&mut *transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn bulk_create(
        &self,
        items: &[NewRouteTarget],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<RouteTargetRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // A deferred unique/FK violation would otherwise surface at the final
        // commit and roll back valid items too, so this batch checks its
        // constraints per item, exactly like every partial-success bulk insert.
        super::super::bulk_insert::prepare(&mut transaction).await?;

        // Every concrete candidate and every supplied tenant is decided before
        // the first insert. An authority refusal is a request error and the
        // whole batch is rolled back: a partially authorized batch would let an
        // unauthorized item hide behind an authorized sibling.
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
        let tenant_ids: Vec<Uuid> = items.iter().filter_map(|item| item.tenant_id).collect();
        let references = Self::authorize_tenants(&mut *transaction, authorize, &tenant_ids).await?;

        let created = super::super::bulk_insert::execute_in_transaction(
            &mut transaction,
            items,
            |connection, item| {
                Box::pin(async move {
                    if let Err(error) =
                        SqlxRouteTargetRepository::insert_scalar(connection, item).await
                    {
                        return Err(format!(
                            "Failed to insert route_target '{}': {error}",
                            item.name
                        ));
                    }
                    SqlxRouteTargetRepository::stored_row(connection, item.id)
                        .await
                        .map_err(|error| {
                            format!("Failed to insert route_target '{}': {error}", item.name)
                        })
                })
            },
        )
        .await?;

        // Only the ids that actually persisted are replayed, together with the
        // tenant references this batch decided for them.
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
            .filter(|(id, _)| created.created.iter().any(|row| row.tenant_id == Some(*id)))
            .collect();
        Self::recheck_references(&mut *transaction, authorize, &retained).await?;

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk route_target insert: {}", e))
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
        // A VRF or L2VPN import/export membership is a consumer link owned by
        // that writer: the guard reports it as a blocked delete instead of
        // clearing or cascading the junction row.
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "ipam_routetarget",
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
