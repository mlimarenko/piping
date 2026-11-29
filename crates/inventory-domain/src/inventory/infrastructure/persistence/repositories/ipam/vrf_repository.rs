//! VRF repository — full CRUD over `ipam_vrf`.
//!
//! Reads carry the caller's typed Inventory row predicate, so the page, its
//! total, an empty page and the detail describe one visible set. The hydrated
//! tenant name is gated by the tenant class's own read scope; the structural
//! `tenant_id` stays visible. Every mutation is decided on the locked persisted
//! row by [`InventoryMutationAuthorizer`] inside the one write transaction that
//! also applies the scalar row and both route-target junction sets.
//!
//! Import/export route targets are NetBox M2M relations stored in the
//! `ipam_vrf_import_targets` / `ipam_vrf_export_targets` join tables. They are
//! read via correlated `array(...)` subqueries and written by replacing the
//! join rows (delete + insert) inside the same transaction as the scalar write,
//! so a VRF and its route-target links are always consistent. A newly attached
//! tenant or route-target row is authorized for `Read` on its own persisted
//! identity, locked `FOR SHARE` in sorted order; a removed target is detached
//! without a new read right on the target row.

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
use crate::shared::row::col;

/// Canonical content-type token of a VRF row.
pub const VRF_CONTENT_TYPE: &str = "ipam.vrf";

/// Canonical content type of the tenant label hydrated on the collection read.
pub const VRF_TENANT_LABEL_CONTENT_TYPE: &str = "tenancy.tenant";

/// Canonical content type of a route-target junction row.
pub const VRF_ROUTE_TARGET_CONTENT_TYPE: &str = "ipam.routetarget";

/// The sortable/filterable columns of one VRF page. The expressions name the
/// candidate projection alias `q`, which carries the hydrated, scope-gated
/// tenant name.
pub const VRF_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "q.name", "inventory.resources.fields.name"),
    ListColumn::sortable("rd", "q.rd", "inventory.resources.fields.rd"),
    ListColumn::enum_filter(
        "enforce_unique",
        "q.enforce_unique",
        "q.enforce_unique",
        "inventory.resources.fields.enforceUnique",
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
    ListColumn::fk_filter(
        "tenant",
        "q.tenant_id",
        "tenant_id",
        "v.tenant_id",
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
/// stored result of a write. Under the `v` alias the typed predicate compiler,
/// the search and the ordering all name the same row.
const ROW_COLUMNS: &str = "v.id, v.external_id, v.name, v.rd, v.enforce_unique, \
     v.description, v.comments, v.tenant_id, v.owner_id, v.tags, v.custom_field_data, \
     v.piping_synced_at";

/// The caller's read scope of the hydrated VRF tenant label.
///
/// `None` means the caller may read every tenant row; `Some(predicate)` renders
/// the name only for a tenant that predicate admits. The VRF row, its total and
/// every structural FK id are never decided here.
#[derive(Debug, Clone, Copy, Default)]
pub struct VrfLabelVisibility<'a> {
    pub tenant: Option<&'a VisibilityPredicate>,
}

/// Representation of an `ipam_vrf` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct VrfRecord {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub name: String,
    pub rd: Option<String>,
    pub enforce_unique: bool,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub import_targets: Vec<Uuid>,
    pub export_targets: Vec<Uuid>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
    pub custom_fields: Option<serde_json::Value>,
    pub piping_synced_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Hydrated list row for `ipam_vrf` — includes the tenant name resolved via
/// LEFT JOIN for the collection list endpoint.
#[derive(Debug, Clone)]
pub struct VrfListItem {
    pub record: VrfRecord,
    pub tenant_name: Option<String>,
}

/// Input for creating a new `ipam_vrf` row.
#[derive(Debug, Clone)]
pub struct NewVrf {
    pub id: Uuid,
    pub name: String,
    pub rd: Option<String>,
    pub enforce_unique: bool,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub import_targets: Vec<Uuid>,
    pub export_targets: Vec<Uuid>,
    pub owner_id: Option<Uuid>,
}

/// Fields that may be updated on an existing `ipam_vrf` row.
#[derive(Debug, Clone)]
pub struct UpdateVrf {
    pub name: Option<String>,
    pub rd: Option<String>,
    pub enforce_unique: Option<bool>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub import_targets: Option<Vec<Uuid>>,
    pub export_targets: Option<Vec<Uuid>>,
}

/// Selection, paging and ordering for the VRF collection, plus the caller's
/// typed Inventory row predicate and the tenant-label scope.
pub struct VrfListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub enforce_unique: &'a [String],
    pub tenant_ids: &'a [Uuid],
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    pub visibility: Option<&'a VisibilityPredicate>,
    pub labels: VrfLabelVisibility<'a>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait VrfRepository: Send + Sync {
    /// The one VRF read. `visibility` is the caller's typed Inventory row
    /// predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<VrfRecord>, AppError>;
    /// The filtered candidate set of one VRF page. The caller's typed row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list(&self, params: VrfListParams<'_>) -> Result<(Vec<VrfListItem>, i64), AppError>;
    /// Insert one VRF, decided by the canonical authorizer on the candidate row.
    async fn create(
        &self,
        new_vrf: &NewVrf,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VrfRecord, AppError>;
    /// Replace the payload's own columns and the supplied route-target sets on
    /// the locked row. Tags, the owner and the import metadata belong to other
    /// owners and are never reset here.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateVrf,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VrfRecord>, AppError>;
    /// Per-item VRF insert: every item keeps its own scalar+junction
    /// transaction and its own authority decision, so a denied item commits no
    /// row or junction while its siblings keep their outcomes.
    async fn bulk_create(
        &self,
        items: &[NewVrf],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<VrfRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxVrfRepository {
    pool: PgPool,
}

impl SqlxVrfRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<VrfRecord, AppError> {
        let mut record = Self::parse_scalar_row(row)?;
        record.import_targets = col::<Vec<Uuid>>(row, "import_targets")?;
        record.export_targets = col::<Vec<Uuid>>(row, "export_targets")?;
        Ok(record)
    }

    /// The scalar columns of an `ipam_vrf` row. The locked preimage uses this
    /// projection and then reads both junction sets under `FOR UPDATE`, so no
    /// unlocked row array is ever the authority for a write decision.
    fn parse_scalar_row(row: &PgRow) -> Result<VrfRecord, AppError> {
        Ok(VrfRecord {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read vrf id: {}", e)))?,
            external_id: row.try_get::<Option<i64>, _>("external_id").map_err(|e| {
                AppError::Database(format!("Failed to read vrf external_id: {}", e))
            })?,
            name: row
                .try_get("name")
                .map_err(|e| AppError::Database(format!("Failed to read vrf name: {}", e)))?,
            rd: col::<Option<String>>(row, "rd")?,
            enforce_unique: row.try_get("enforce_unique").map_err(|e| {
                AppError::Database(format!("Failed to read vrf enforce_unique: {}", e))
            })?,
            description: col::<Option<String>>(row, "description")?,
            comments: col::<Option<String>>(row, "comments")?,
            tenant_id: col::<Option<Uuid>>(row, "tenant_id")?,
            import_targets: Vec::new(),
            export_targets: Vec::new(),
            owner_id: row
                .try_get::<Option<Uuid>, _>("owner_id")
                .map_err(|e| AppError::Database(format!("Failed to read vrf owner_id: {}", e)))?,
            tags: col::<Vec<String>>(row, "tags")?,
            custom_fields: col::<Option<serde_json::Value>>(row, "custom_field_data")?,
            piping_synced_at: row
                .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("piping_synced_at")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read vrf piping_synced_at: {}", e))
                })?,
        })
    }

    fn definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(VRF_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("VRF content type is not registered".into()))
    }

    /// The exact policy projection: `ipam.vrf` is a registered coarse public
    /// type, so its closed projection is the `object_type` discriminator and the
    /// registry declares no additional attribute keys. The locked original, the
    /// effective candidate and the stored response project identically.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": VRF_CONTENT_TYPE })
    }

    /// A payload route-target array is a membership set: the junction table has
    /// no ordinal and stores at most one `(vrf_id, routetarget_id)` pair. A
    /// duplicate id inside one supplied array is refused as an unsupported
    /// payload shape before any authority decision or row write, rather than
    /// surfacing the junction's unique violation after writes have started.
    fn ensure_unique_targets(label: &'static str, targets: &[Uuid]) -> Result<(), AppError> {
        let mut seen = HashSet::with_capacity(targets.len());
        if targets.iter().any(|id| !seen.insert(*id)) {
            return Err(AppError::Validation(format!(
                "{label} contains duplicate route-target ids"
            )));
        }
        Ok(())
    }

    fn validate_new_targets(item: &NewVrf) -> Result<(), AppError> {
        Self::ensure_unique_targets("import_targets", &item.import_targets)?;
        Self::ensure_unique_targets("export_targets", &item.export_targets)
    }

    fn validate_changed_targets(changes: &UpdateVrf) -> Result<(), AppError> {
        if let Some(targets) = &changes.import_targets {
            Self::ensure_unique_targets("import_targets", targets)?;
        }
        if let Some(targets) = &changes.export_targets {
            Self::ensure_unique_targets("export_targets", targets)?;
        }
        Ok(())
    }

    /// The one canonical VRF write transaction. Isolation and the shared
    /// membership/graph locks match every other native Inventory writer, so the
    /// request decides against authority that is current when its row and
    /// reference locks are granted.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    /// The caller's row predicate as a correlated `EXISTS` over the same
    /// `ipam_vrf` row under the canonical `t` alias, so the shared visibility
    /// columns render unchanged and the joined tenant label keeps its own `t`.
    ///
    /// `ipam.vrf` derives its coarse public policy row from the content-type
    /// registry and declares no attribute keys, so the projection carries no
    /// facet column: only the row id and the constant `object_type` can decide a
    /// row, exactly as the registry states.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        builder.push("EXISTS (SELECT 1 FROM ipam_vrf t WHERE t.id = v.id AND ");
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
    /// id and the VRF row stay visible; the alias is also the only expression
    /// search and ordering see. A tenant row that no longer exists is covered by
    /// the same `EXISTS`: the VRF row keeps rendering with no label.
    fn push_tenant_label(
        builder: &mut QueryBuilder<Postgres>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let Some(predicate) = visibility else {
            builder.push("t.name AS tenant_name");
            return Ok(());
        };
        let definition =
            content_type::by_token(VRF_TENANT_LABEL_CONTENT_TYPE).ok_or_else(|| {
                AppError::Internal("Tenant label content type is not registered".into())
            })?;
        builder
            .push("CASE WHEN EXISTS (SELECT 1 FROM tenancy_tenant t WHERE t.id = v.tenant_id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(") THEN t.name ELSE NULL END AS tenant_name");
        Ok(())
    }

    /// The one hydrated-candidate projection: row columns, the structural
    /// route-target arrays, the scoped tenant label, the join it reads, and every
    /// non-search filter plus the caller's row predicate. The page, its total and
    /// an empty page are all built from this same filtered set.
    fn push_candidates(
        builder: &mut QueryBuilder<Postgres>,
        enforce_unique: &[String],
        tenant_ids: &[Uuid],
        visibility: Option<&VisibilityPredicate>,
        labels: VrfLabelVisibility<'_>,
    ) -> Result<(), AppError> {
        builder.push("SELECT ");
        builder.push(ROW_COLUMNS);
        builder.push(
            r#",
                   ARRAY(SELECT routetarget_id FROM ipam_vrf_import_targets
                         WHERE vrf_id = v.id) AS import_targets,
                   ARRAY(SELECT routetarget_id FROM ipam_vrf_export_targets
                         WHERE vrf_id = v.id) AS export_targets,
                   "#,
        );
        Self::push_tenant_label(builder, labels.tenant)?;
        builder.push(
            r#"
            FROM ipam_vrf v
            LEFT JOIN tenancy_tenant t ON t.id = v.tenant_id
            "#,
        );

        let mut where_state = WhereState::new();
        push_string_in(
            builder,
            &mut where_state,
            "v.enforce_unique::text",
            enforce_unique,
        );
        push_uuid_in(builder, &mut where_state, "v.tenant_id", tenant_ids);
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
            &[
                "q.name",
                "q.rd",
                "q.enforce_unique",
                "q.description",
                "q.comments",
                "q.tenant_name",
            ],
            search,
        );
    }

    /// Lock the persisted VRF row and both junction sets the payload may retain
    /// or replace. Reading the sets under `FOR UPDATE` here is what makes the
    /// effective set difference a decision about the rows that will actually be
    /// referenced, not a later pool snapshot.
    async fn locked_original(
        transaction: &mut Transaction<'_, Postgres>,
        vrf_id: Uuid,
    ) -> Result<Option<VrfRecord>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(ROW_COLUMNS)
            .push(" FROM ipam_vrf v WHERE v.id = ");
        query.push_bind(vrf_id).push(" FOR UPDATE");
        let Some(row) = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock vrf: {}", e)))?
        else {
            return Ok(None);
        };
        let mut record = Self::parse_scalar_row(&row)?;
        record.import_targets =
            Self::locked_targets(transaction, "ipam_vrf_import_targets", vrf_id).await?;
        record.export_targets =
            Self::locked_targets(transaction, "ipam_vrf_export_targets", vrf_id).await?;
        Ok(Some(record))
    }

    async fn locked_targets(
        transaction: &mut Transaction<'_, Postgres>,
        table: &'static str,
        vrf_id: Uuid,
    ) -> Result<Vec<Uuid>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT routetarget_id FROM ");
        query
            .push(table)
            .push(" WHERE vrf_id = ")
            .push_bind(vrf_id)
            .push(" ORDER BY routetarget_id FOR UPDATE");
        let rows = query
            .build()
            .fetch_all(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock vrf targets: {}", e)))?;
        rows.iter()
            .map(|row| {
                row.try_get("routetarget_id")
                    .map_err(|e| AppError::Database(format!("Failed to read vrf target: {}", e)))
            })
            .collect()
    }

    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        vrf_id: Uuid,
    ) -> Result<VrfRecord, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(ROW_COLUMNS).push(
            r#",
                   ARRAY(SELECT routetarget_id FROM ipam_vrf_import_targets
                         WHERE vrf_id = v.id) AS import_targets,
                   ARRAY(SELECT routetarget_id FROM ipam_vrf_export_targets
                         WHERE vrf_id = v.id) AS export_targets
            FROM ipam_vrf v WHERE v.id = "#,
        );
        query.push_bind(vrf_id);
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to reload vrf: {}", e)))?
            .ok_or_else(|| AppError::NotFound("VRF not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Authorize one newly attached reference class for `Read` on its own
    /// persisted identity. The rows are locked `FOR SHARE` in sorted UUID order
    /// so two VRFs sharing a target cannot deadlock; the canonical registry names
    /// the table and the declared facet keys, so `tenancy.tenant`'s persisted
    /// values reach the evaluator rather than an untyped payload shape.
    async fn authorize_reference_set(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &'static str,
        ids: &[Uuid],
        label: &'static str,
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
            .fetch_all(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock {label}: {}", e)))?;
        if rows.len() != ids.len() {
            return Err(AppError::Validation(format!("{label} does not exist")));
        }
        let mut references = Vec::with_capacity(rows.len());
        for row in rows {
            let id: Uuid = row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read {label} id: {}", e)))?;
            let record: serde_json::Value = row
                .try_get("record")
                .map_err(|e| AppError::Database(format!("Failed to read {label} row: {}", e)))?;
            let mut attributes = serde_json::Map::new();
            attributes.insert("object_type".to_string(), serde_json::json!(token));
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
                .authorize(transaction.as_mut(), Action::Read, id, attributes.clone())
                .await?;
            references.push((id, attributes));
        }
        Ok(references)
    }

    /// Decide every reference the write newly attaches. A create has no
    /// preimage, so every supplied reference is new; an update compares against
    /// the locked original set, so a retained tenant or target needs no new read
    /// right and a removed target is detached without one.
    async fn authorize_new_references(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        original: Option<&VrfRecord>,
        tenant_id: Option<Uuid>,
        import_targets: &[Uuid],
        export_targets: &[Uuid],
    ) -> Result<Vec<(Uuid, serde_json::Value)>, AppError> {
        let mut references = Vec::new();
        if let Some(id) = tenant_id
            && (original.is_none() || original.and_then(|row| row.tenant_id) != Some(id))
        {
            references.extend(
                Self::authorize_reference_set(
                    transaction,
                    authorize,
                    VRF_TENANT_LABEL_CONTENT_TYPE,
                    &[id],
                    "tenant_id",
                )
                .await?,
            );
        }
        let new_targets = |previous: &[Uuid], next: &[Uuid]| {
            let mut targets: Vec<Uuid> = next
                .iter()
                .copied()
                .filter(|id| !previous.contains(id))
                .collect();
            targets.sort_unstable();
            targets.dedup();
            targets
        };
        let empty = &[][..];
        let previous_import = original.map_or(empty, |row| row.import_targets.as_slice());
        let previous_export = original.map_or(empty, |row| row.export_targets.as_slice());
        let mut targets = new_targets(previous_import, import_targets);
        targets.extend(new_targets(previous_export, export_targets));
        targets.sort_unstable();
        targets.dedup();
        references.extend(
            Self::authorize_reference_set(
                transaction,
                authorize,
                VRF_ROUTE_TARGET_CONTENT_TYPE,
                &targets,
                "route target",
            )
            .await?,
        );
        Ok(references)
    }

    /// Replay the recorded reference decisions immediately before commit, after
    /// the scalar and both junction writes have run and may have waited on a
    /// trigger or row lock.
    async fn recheck_references(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        references: &[(Uuid, serde_json::Value)],
    ) -> Result<(), AppError> {
        for (id, attributes) in references {
            authorize
                .authorize(transaction.as_mut(), Action::Read, *id, attributes.clone())
                .await?;
        }
        Ok(())
    }

    /// Insert the scalar `ipam_vrf` row inside an existing transaction.
    async fn insert_scalar(
        tx: &mut Transaction<'_, Postgres>,
        item: &NewVrf,
    ) -> Result<(), AppError> {
        let description = item.description.clone().unwrap_or_default();
        let comments = item.comments.clone().unwrap_or_default();

        sqlx::query(
            r#"
            INSERT INTO ipam_vrf (
                id, custom_field_data, name, rd, enforce_unique, description,
                tenant_id, comments, owner_id, tags
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, $8, '{}')
            "#,
        )
        .bind(item.id)
        .bind(&item.name)
        .bind(item.rd.as_deref())
        .bind(item.enforce_unique)
        .bind(&description)
        .bind(item.tenant_id)
        .bind(&comments)
        .bind(item.owner_id)
        .execute(&mut **tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create vrf: {}", e)))?;
        Ok(())
    }

    /// Replace one route-target junction set inside an existing transaction
    /// (delete all, then insert the supplied set in payload order). Import and
    /// export are replaced by the same writer, so a VRF and its links commit
    /// together or not at all.
    async fn replace_targets(
        tx: &mut Transaction<'_, Postgres>,
        vrf_id: Uuid,
        import_targets: &[Uuid],
        export_targets: &[Uuid],
    ) -> Result<(), AppError> {
        sqlx::query("DELETE FROM ipam_vrf_import_targets WHERE vrf_id = $1")
            .bind(vrf_id)
            .execute(&mut **tx)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to clear vrf import_targets: {}", e))
            })?;
        sqlx::query("DELETE FROM ipam_vrf_export_targets WHERE vrf_id = $1")
            .bind(vrf_id)
            .execute(&mut **tx)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to clear vrf export_targets: {}", e))
            })?;

        for routetarget_id in import_targets {
            sqlx::query(
                r#"
                INSERT INTO ipam_vrf_import_targets (id, vrf_id, routetarget_id)
                VALUES (uuidv7(), $1, $2)
                "#,
            )
            .bind(vrf_id)
            .bind(routetarget_id)
            .execute(&mut **tx)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to insert vrf import_target: {}", e))
            })?;
        }
        for routetarget_id in export_targets {
            sqlx::query(
                r#"
                INSERT INTO ipam_vrf_export_targets (id, vrf_id, routetarget_id)
                VALUES (uuidv7(), $1, $2)
                "#,
            )
            .bind(vrf_id)
            .bind(routetarget_id)
            .execute(&mut **tx)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to insert vrf export_target: {}", e))
            })?;
        }
        Ok(())
    }
}

impl VrfRepository for SqlxVrfRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<VrfRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(ROW_COLUMNS).push(
            r#",
                   ARRAY(SELECT routetarget_id FROM ipam_vrf_import_targets
                         WHERE vrf_id = v.id) AS import_targets,
                   ARRAY(SELECT routetarget_id FROM ipam_vrf_export_targets
                         WHERE vrf_id = v.id) AS export_targets
            FROM ipam_vrf v WHERE v.id = "#,
        );
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load vrf: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list(&self, params: VrfListParams<'_>) -> Result<(Vec<VrfListItem>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;

        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT q.*, COUNT(*) OVER() AS total_count FROM (");
        Self::push_candidates(
            &mut builder,
            params.enforce_unique,
            params.tenant_ids,
            params.visibility,
            params.labels,
        )?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        push_order_by(&mut builder, VRF_COLUMNS, params.sort.as_ref(), "q.name");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list vrfs: {}", e)))?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read vrf total_count: {}", e))
            })?,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM (");
                Self::push_candidates(
                    &mut count,
                    params.enforce_unique,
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
                    .map_err(|e| AppError::Database(format!("Failed to count vrfs: {}", e)))?
            }
        };
        let items = rows
            .iter()
            .map(|row| {
                Ok(VrfListItem {
                    record: Self::parse_row(row)?,
                    tenant_name: col::<Option<String>>(row, "tenant_name")?,
                })
            })
            .collect::<Result<Vec<VrfListItem>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_vrf: &NewVrf,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VrfRecord, AppError> {
        Self::validate_new_targets(new_vrf)?;
        let mut transaction = self.begin_mutation().await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_vrf.id,
                Self::projection(),
            )
            .await?;
        // A create has no preimage, so every supplied reference is one this
        // write attaches. Existence and read authority are decided before the
        // first row write; the object decision above precedes them so an
        // unauthorized caller cannot probe reference existence.
        let references = Self::authorize_new_references(
            &mut transaction,
            authorize,
            None,
            new_vrf.tenant_id,
            &new_vrf.import_targets,
            &new_vrf.export_targets,
        )
        .await?;
        Self::insert_scalar(&mut transaction, new_vrf).await?;
        Self::replace_targets(
            &mut transaction,
            new_vrf.id,
            &new_vrf.import_targets,
            &new_vrf.export_targets,
        )
        .await?;
        // The insert and its FK/trigger waits can outlive the first decisions;
        // replay the stored row and every attached reference before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_vrf.id,
                Self::projection(),
            )
            .await?;
        Self::recheck_references(&mut transaction, authorize, &references).await?;
        let stored = Self::stored_row(&mut transaction, new_vrf.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateVrf,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VrfRecord>, AppError> {
        Self::validate_changed_targets(changes)?;
        let mut transaction = self.begin_mutation().await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(existing) = Self::locked_original(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision precedes every data-dependent guard, so an
        // unauthorized caller cannot distinguish a readable row from one whose
        // stored tenant or target would refuse the request.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;

        let original = existing;
        let name = changes
            .name
            .clone()
            .unwrap_or_else(|| original.name.clone());
        let rd = if changes.rd.is_some() {
            changes.rd.clone()
        } else {
            original.rd.clone()
        };
        let enforce_unique = changes.enforce_unique.unwrap_or(original.enforce_unique);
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
        let tenant_id = if changes.tenant_id.is_some() {
            changes.tenant_id
        } else {
            original.tenant_id
        };
        let import_targets = changes
            .import_targets
            .clone()
            .unwrap_or_else(|| original.import_targets.clone());
        let export_targets = changes
            .export_targets
            .clone()
            .unwrap_or_else(|| original.export_targets.clone());

        // Only a newly attached tenant/target is an actual reference decision:
        // the stored value the payload does not change needs no new right, and a
        // removed target is only detached.
        let references = Self::authorize_new_references(
            &mut transaction,
            authorize,
            Some(&original),
            tenant_id,
            &import_targets,
            &export_targets,
        )
        .await?;

        let result = sqlx::query(
            r#"
            UPDATE ipam_vrf
            SET name = $2, rd = $3, enforce_unique = $4, description = $5,
                comments = $6, tenant_id = $7
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(rd.as_deref())
        .bind(enforce_unique)
        .bind(description.clone().unwrap_or_default())
        .bind(comments.clone().unwrap_or_default())
        .bind(tenant_id)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update vrf: {}", e)))?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("VRF not found".to_string()));
        }

        Self::replace_targets(&mut transaction, id, &import_targets, &export_targets).await?;

        // Replay the effective row and every attached reference immediately
        // before commit; the writes may have waited on a trigger or row lock.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        Self::recheck_references(&mut transaction, authorize, &references).await?;
        // Only the payload's own columns and the supplied junction sets are
        // written above: tags, the owner, the custom fields and the import
        // metadata belong to other owners and survive this statement untouched.
        let stored = Self::stored_row(&mut transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn bulk_create(
        &self,
        items: &[NewVrf],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<VrfRecord>, AppError> {
        // Intentionally not `bulk_insert::execute`, and deliberately not the
        // all-or-nothing batch: replacing a VRF's relation rows is committed per
        // item, and each item carries its own object and reference decisions, so
        // one denied item must not roll back a sibling that already passed.
        let mut created = Vec::new();
        let mut errors = Vec::new();

        for item in items {
            if let Err(error) = Self::validate_new_targets(item) {
                errors.push(format!("Failed to insert vrf '{}': {}", item.name, error));
                continue;
            }
            let mut tx = self.begin_mutation().await?;

            let result = async {
                authorize
                    .authorize(tx.as_mut(), Action::Create, item.id, Self::projection())
                    .await?;
                let references = Self::authorize_new_references(
                    &mut tx,
                    authorize,
                    None,
                    item.tenant_id,
                    &item.import_targets,
                    &item.export_targets,
                )
                .await?;
                Self::insert_scalar(&mut tx, item).await?;
                Self::replace_targets(&mut tx, item.id, &item.import_targets, &item.export_targets)
                    .await?;
                authorize
                    .authorize(tx.as_mut(), Action::Create, item.id, Self::projection())
                    .await?;
                Self::recheck_references(&mut tx, authorize, &references).await?;
                Self::stored_row(&mut tx, item.id).await
            }
            .await;

            match result {
                Ok(record) => match tx.commit().await {
                    Ok(()) => created.push(record),
                    Err(e) => errors.push(format!("Failed to commit vrf '{}': {}", item.name, e)),
                },
                Err(e) => {
                    let _ = tx.rollback().await;
                    errors.push(format!("Failed to insert vrf '{}': {}", item.name, e));
                }
            }
        }

        Ok(super::super::bulk_insert::BulkCreateResult { created, errors })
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
        // Inbound Device/VM-interface/Prefix/IP/IPRange references and the VRF's
        // own route-target junction rows block the delete instead of detaching or
        // cascading their rows.
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "ipam_vrf",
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
