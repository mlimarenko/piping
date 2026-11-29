//! VLAN group repository — full CRUD over `ipam_vlangroup`.
//!
//! Runtime sqlx only (`sqlx::query` + `.bind`) so the crate type-checks and the
//! contract verifies via `cargo check` without a database.
//!
//! `vid_ranges` is a Postgres `int4range[]`, which has no native sqlx decoder;
//! it is read via a `::text[]` cast (`Vec<String>`) and written by casting the
//! bound `text[]` back to `int4range[]`. The NetBox-maintained `_total_vlan_ids`
//! cache column is initialized to 0 on create (recomputed by the sync engine).
//!
//! Every mutation is decided by the canonical [`InventoryMutationAuthorizer`]
//! inside the write transaction. The polymorphic scope has no foreign key, so an
//! attached scope and an attached tenant are locked and read-authorized as their
//! actual persisted rows; an unchanged reference is not re-decided.

use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::inventory::domain::content_type::VLAN_GROUP_SCOPE_OBJECT_TYPES;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, filter_column, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a VLAN group row.
pub const VLAN_GROUP_CONTENT_TYPE: &str = "ipam.vlangroup";

/// The canonical content type of the optional tenant reference. The scope is a
/// polymorphic pair, so its type comes from the stored `scope_type_id` row.
const VLAN_GROUP_TENANT_REFERENCE_CONTENT_TYPE: &str = "tenancy.tenant";

pub const VLAN_GROUP_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "name", "inventory.vlanGroups.columns.name"),
    ListColumn::sortable("slug", "slug", "inventory.vlanGroups.columns.slug"),
    ListColumn::fk_filter(
        "scope_id",
        "scope_id",
        "scope_id",
        "scope_id",
        "scopes",
        "inventory.vlanGroups.columns.scope",
    ),
    ListColumn::fk_filter(
        "scope_type_id",
        "scope_type_id",
        "scope_type_id",
        "scope_type_id",
        "contentTypes",
        "inventory.vlanGroups.columns.scopeType",
    ),
    ListColumn::fk_filter(
        "tenant_id",
        "tenant_id",
        "tenant_id",
        "tenant_id",
        "tenants",
        "inventory.vlanGroups.columns.tenant",
    ),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.vlanGroups.columns.description",
    ),
    ListColumn::fk_filter(
        "owner_id",
        "owner_id",
        "owner_id",
        "owner_id",
        "users",
        "inventory.vlanGroups.columns.owner",
    ),
];

/// Representation of an `ipam_vlangroup` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct VlanGroupRecord {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub name: String,
    pub slug: String,
    pub scope_id: Option<Uuid>,
    pub scope_type_id: Option<Uuid>,
    pub vid_ranges: Vec<String>,
    pub tenant_id: Option<Uuid>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
    pub custom_fields: Option<serde_json::Value>,
    pub piping_synced_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Input for creating a new `ipam_vlangroup` row.
#[derive(Debug, Clone)]
pub struct NewVlanGroup {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub scope_id: Option<Uuid>,
    pub scope_type_id: Option<Uuid>,
    pub vid_ranges: Vec<String>,
    pub tenant_id: Option<Uuid>,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
}

/// Fields that may be updated on an existing `ipam_vlangroup` row.
///
/// The public payload has no documented scope clear: an absent scope pair keeps
/// the stored pair, and a supplied pair re-points it. They are stored as one
/// polymorphic reference, so a half-supplied pair is a programming error, never
/// a stored mismatch.
#[derive(Debug, Clone)]
pub struct UpdateVlanGroup {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub scope_id: Option<Uuid>,
    pub scope_type_id: Option<Uuid>,
    pub vid_ranges: Option<Vec<String>>,
    pub tenant_id: Option<Uuid>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct VlanGroupFilter {
    pub scope_id: Vec<Uuid>,
    pub scope_type_id: Vec<Uuid>,
    pub tenant_id: Vec<Uuid>,
    pub owner_id: Vec<Uuid>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait VlanGroupRepository: Send + Sync {
    /// The one VLAN-group read. `visibility` is the caller's typed Inventory row
    /// predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<VlanGroupRecord>, AppError>;
    /// The filtered candidate set of one VLAN-group page. The caller's typed row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list(
        &self,
        filter: VlanGroupFilter,
        visibility: Option<&VisibilityPredicate>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<VlanGroupRecord>, i64), AppError>;
    async fn create(
        &self,
        new_group: &NewVlanGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VlanGroupRecord, AppError>;
    /// Apply the payload's own columns to the locked row. The owner, tags, custom
    /// fields, comments and import metadata belong to other owners and are never
    /// rewritten here.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateVlanGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VlanGroupRecord>, AppError>;
    /// Bulk insert with the request's own per-item savepoints: every candidate
    /// and every supplied reference is decided before the first insert, an
    /// authority refusal rolls the whole batch back, and a row conflict stays a
    /// per-item error while its siblings keep their outcomes.
    async fn bulk_create(
        &self,
        items: &[NewVlanGroup],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<VlanGroupRecord>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxVlanGroupRepository {
    pool: PgPool,
}

/// Selected columns; `vid_ranges` is cast to `text[]` because `int4range[]` has
/// no native sqlx decoder.
macro_rules! vlan_group_select_columns {
    () => {
        r#"
    id, external_id, name, slug, scope_id, scope_type_id,
    vid_ranges::text[] AS vid_ranges, tenant_id, description, owner_id, tags,
    custom_field_data, piping_synced_at
"#
    };
}

impl SqlxVlanGroupRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<VlanGroupRecord, AppError> {
        Ok(VlanGroupRecord {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read vlan_group id: {}", e)))?,
            external_id: row.try_get::<Option<i64>, _>("external_id").map_err(|e| {
                AppError::Database(format!("Failed to read vlan_group external_id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read vlan_group name: {}", e))
            })?,
            slug: row.try_get("slug").map_err(|e| {
                AppError::Database(format!("Failed to read vlan_group slug: {}", e))
            })?,
            scope_id: row.try_get::<Option<Uuid>, _>("scope_id").ok().flatten(),
            scope_type_id: row
                .try_get::<Option<Uuid>, _>("scope_type_id")
                .ok()
                .flatten(),
            vid_ranges: row
                .try_get::<Vec<String>, _>("vid_ranges")
                .unwrap_or_default(),
            tenant_id: row.try_get::<Option<Uuid>, _>("tenant_id").ok().flatten(),
            description: row
                .try_get::<Option<String>, _>("description")
                .ok()
                .flatten(),
            owner_id: row.try_get::<Option<Uuid>, _>("owner_id").map_err(|e| {
                AppError::Database(format!("Failed to read vlan_group owner_id: {}", e))
            })?,
            tags: row.try_get::<Vec<String>, _>("tags").unwrap_or_default(),
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
            piping_synced_at: row
                .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("piping_synced_at")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read vlan_group piping_synced_at: {}", e))
                })?,
        })
    }

    fn definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(VLAN_GROUP_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("VLAN group content type is not registered".into()))
    }

    /// The caller's row predicate rendered against the `ipam_vlangroup` row under
    /// the canonical `t` alias. `ipam.vlangroup` derives its coarse public policy
    /// row from the content-type registry and declares no attribute keys, so the
    /// projection carries no facet column: only the row id decides a row, exactly
    /// as the registry states.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::definition()?),
        );
        Ok(())
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        filter: &VlanGroupFilter,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let mut where_state = WhereState::new();
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(VLAN_GROUP_COLUMNS, "vlan group", "scope_id")?.sql,
            &filter.scope_id,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(VLAN_GROUP_COLUMNS, "vlan group", "scope_type_id")?.sql,
            &filter.scope_type_id,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(VLAN_GROUP_COLUMNS, "vlan group", "tenant_id")?.sql,
            &filter.tenant_id,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            filter_column(VLAN_GROUP_COLUMNS, "vlan group", "owner_id")?.sql,
            &filter.owner_id,
        );
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "external_id",
                "name",
                "slug",
                "vid_ranges::text",
                "description",
                "tags",
            ],
            filter.search.as_deref(),
        );
        if let Some(predicate) = visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    async fn count_filtered(
        &self,
        filter: &VlanGroupFilter,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::new("SELECT COUNT(*) FROM ipam_vlangroup t");
        Self::push_list_filters(&mut builder, filter, visibility)?;
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count vlan_groups: {}", e)))
    }

    /// The exact policy projection: `ipam.vlangroup` is a registered coarse
    /// public type, so its closed projection is the `object_type` discriminator
    /// and the registry declares no additional attribute keys. The candidate,
    /// the locked original and the stored result project identically.
    fn projection() -> Value {
        serde_json::json!({ "object_type": VLAN_GROUP_CONTENT_TYPE })
    }

    /// The one canonical VLAN-group write transaction. Isolation and the shared
    /// membership/graph/field-catalog locks match every other native Inventory
    /// writer, so the request decides against authority that is current when its
    /// row and reference locks are granted.
    async fn begin_mutation(&self) -> Result<sqlx::Transaction<'static, Postgres>, AppError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *transaction)
            .await?;
        crate::inventory::infrastructure::persistence::repositories::write_transaction::initialize(
            &mut transaction,
        )
        .await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for which values the request actually changes.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<VlanGroupRecord>, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            vlan_group_select_columns!(),
            " FROM ipam_vlangroup t WHERE t.id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock vlan_group: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds rather than what the payload asked for.
    async fn stored_row(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<VlanGroupRecord, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            vlan_group_select_columns!(),
            " FROM ipam_vlangroup t WHERE t.id = $1"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to reload vlan_group: {}", e)))?
        .ok_or_else(|| AppError::NotFound("VLAN group not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// The stored scope pair an update keeps, or the supplied pair. The pair is
    /// stored together, so a half-supplied pair is refused instead of persisted
    /// as a mismatched type/id combination.
    fn apply_scope(
        original: &VlanGroupRecord,
        changes: &UpdateVlanGroup,
    ) -> Result<(Option<Uuid>, Option<Uuid>), AppError> {
        match (changes.scope_type_id, changes.scope_id) {
            (None, None) => Ok((original.scope_type_id, original.scope_id)),
            (Some(type_id), Some(id)) => Ok((Some(type_id), Some(id))),
            _ => Err(AppError::Internal(
                "VLAN group scope pair is inconsistent".to_string(),
            )),
        }
    }

    /// The stored polymorphic pair, or `None` for a global scope. A stored
    /// half-pair is treated as global only for comparison here; the write path
    /// refuses to create one, and the read path keeps the structural columns.
    fn scope_pair(record: &VlanGroupRecord) -> Option<(Uuid, Uuid)> {
        match (record.scope_type_id, record.scope_id) {
            (Some(type_id), Some(id)) => Some((type_id, id)),
            _ => None,
        }
    }

    /// The row one update payload describes, resolved against the locked
    /// preimage: an omitted column keeps its stored value.
    fn candidate(
        original: &VlanGroupRecord,
        changes: &UpdateVlanGroup,
    ) -> Result<VlanGroupRecord, AppError> {
        let (scope_type_id, scope_id) = Self::apply_scope(original, changes)?;
        Ok(VlanGroupRecord {
            id: original.id,
            external_id: original.external_id,
            name: changes
                .name
                .clone()
                .unwrap_or_else(|| original.name.clone()),
            slug: changes
                .slug
                .clone()
                .unwrap_or_else(|| original.slug.clone()),
            scope_id,
            scope_type_id,
            vid_ranges: changes
                .vid_ranges
                .clone()
                .unwrap_or_else(|| original.vid_ranges.clone()),
            tenant_id: changes.tenant_id.or(original.tenant_id),
            description: if changes.description.is_some() {
                changes.description.clone()
            } else {
                original.description.clone()
            },
            owner_id: original.owner_id,
            tags: original.tags.clone(),
            custom_fields: original.custom_fields.clone(),
            piping_synced_at: original.piping_synced_at,
        })
    }

    /// The canonical type token of a stored scope content-type id. An id no
    /// registry row names is a refused scope, never a guessed identity.
    async fn scope_token(connection: &mut PgConnection, type_id: Uuid) -> Result<String, AppError> {
        let (app_label, model): (String, String) =
            sqlx::query_as("SELECT app_label, model FROM inventory_content_type WHERE id = $1")
                .bind(type_id)
                .fetch_optional(&mut *connection)
                .await?
                .ok_or_else(|| AppError::Validation("scope_type_id does not exist".to_string()))?;
        Ok(format!("{app_label}.{model}"))
    }

    /// Lock and authorize the supplied reference rows of one canonical type for
    /// `Read` on their own persisted identity.
    ///
    /// The rows are locked `FOR SHARE` in sorted UUID order so two writers
    /// sharing a reference cannot deadlock; the canonical registry names the
    /// table and the declared facet keys, so the referenced row's persisted
    /// values reach the evaluator rather than an untyped payload shape. A
    /// supplied id with no row is a refused request, not a silent NULL.
    async fn authorize_typed_references(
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
            let id: Uuid = row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read {field} id: {}", e)))?;
            let record: Value = row.try_get("record").map_err(|e| {
                AppError::Database(format!("Failed to read {field} projection: {}", e))
            })?;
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
            let attributes = Value::Object(attributes);
            authorize
                .authorize(connection, Action::Read, id, attributes.clone())
                .await?;
            references.push((id, attributes));
        }
        Ok(references)
    }

    /// Decide the polymorphic scope this write attaches. An unchanged pair needs
    /// no new read right; only a newly attached pair is locked, existence-checked
    /// and read-authorized against the referenced row's actual type.
    async fn authorize_scope_reference(
        connection: &mut PgConnection,
        authorize: &mut dyn InventoryMutationAuthorizer,
        original: Option<(Uuid, Uuid)>,
        candidate: Option<(Uuid, Uuid)>,
    ) -> Result<Vec<(Uuid, Value)>, AppError> {
        let Some((type_id, object_id)) = candidate else {
            return Ok(Vec::new());
        };
        if original == Some((type_id, object_id)) {
            return Ok(Vec::new());
        }
        let token = Self::scope_token(connection, type_id).await?;
        if !VLAN_GROUP_SCOPE_OBJECT_TYPES.contains(&token.as_str()) {
            return Err(AppError::Validation(format!(
                "Unsupported VLAN group scope type {token:?}"
            )));
        }
        Self::authorize_typed_references(connection, authorize, &token, "scope", &[object_id]).await
    }

    /// Decide one optional foreign-key reference this write newly attaches.
    async fn authorize_optional_reference(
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
        Self::authorize_typed_references(connection, authorize, token, field, &[id]).await
    }

    /// Replay one recorded reference decision immediately before commit, after
    /// the row write has run and may have waited on a trigger or row lock.
    async fn replay_reference(
        connection: &mut PgConnection,
        authorize: &mut dyn InventoryMutationAuthorizer,
        id: Uuid,
        attributes: &Value,
    ) -> Result<(), AppError> {
        authorize
            .authorize(connection, Action::Read, id, attributes.clone())
            .await
    }

    async fn replay_references(
        connection: &mut PgConnection,
        authorize: &mut dyn InventoryMutationAuthorizer,
        references: &[(Uuid, Value)],
    ) -> Result<(), AppError> {
        for (id, attributes) in references {
            Self::replay_reference(connection, authorize, *id, attributes).await?;
        }
        Ok(())
    }

    /// Insert the scalar `ipam_vlangroup` row. Only the payload's columns and the
    /// `NOT NULL` columns without a schema default (`custom_field_data`,
    /// `comments`) are named: `tags`, `owner_id`, `external_id` and
    /// `piping_synced_at` keep the defaults of their own owners. The scope is one
    /// polymorphic pair, so a half-supplied pair is refused.
    async fn insert_scalar(
        connection: &mut PgConnection,
        item: &NewVlanGroup,
    ) -> Result<(), AppError> {
        if item.scope_type_id.is_some() != item.scope_id.is_some() {
            return Err(AppError::Internal(
                "VLAN group scope pair is inconsistent".to_string(),
            ));
        }
        let description = item.description.clone().unwrap_or_default();

        sqlx::query(
            r#"
            INSERT INTO ipam_vlangroup (
                id, custom_field_data, name, slug, scope_id, scope_type_id,
                vid_ranges, _total_vlan_ids, tenant_id, description, comments,
                owner_id, tags
            )
            VALUES (
                $1, '{}'::jsonb, $2, $3, $4, $5, $6::text[]::int4range[], 0, $7, $8,
                '', $9, '{}'
            )
            "#,
        )
        .bind(item.id)
        .bind(&item.name)
        .bind(&item.slug)
        .bind(item.scope_id)
        .bind(item.scope_type_id)
        .bind(&item.vid_ranges)
        .bind(item.tenant_id)
        .bind(&description)
        .bind(item.owner_id)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create vlan_group: {}", e)))?;
        Ok(())
    }
}

impl VlanGroupRepository for SqlxVlanGroupRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<VlanGroupRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(vlan_group_select_columns!());
        builder.push(" FROM ipam_vlangroup t WHERE t.id = ");
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load vlan_group: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list(
        &self,
        filter: VlanGroupFilter,
        visibility: Option<&VisibilityPredicate>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<VlanGroupRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::new(concat!(
            r#"
            SELECT "#,
            vlan_group_select_columns!(),
            r#", COUNT(*) OVER() AS total_count
            FROM ipam_vlangroup t
            "#,
        ));
        Self::push_list_filters(&mut builder, &filter, visibility)?;
        push_order_by(
            &mut builder,
            VLAN_GROUP_COLUMNS,
            filter.sort.as_ref(),
            "name",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list vlan_groups: {}", e)))?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read vlan_group total_count: {}", e))
            })?,
            // The empty page must report the same filtered total, never the
            // unfiltered row count.
            None => self.count_filtered(&filter, visibility).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<VlanGroupRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_group: &NewVlanGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VlanGroupRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The object decision precedes every data-dependent guard, so an
        // unauthorized caller cannot probe a reference's existence.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_group.id,
                Self::projection(),
            )
            .await?;

        let scope = match (new_group.scope_type_id, new_group.scope_id) {
            (Some(type_id), Some(id)) => Some((type_id, id)),
            (None, None) => None,
            _ => {
                return Err(AppError::Internal(
                    "VLAN group scope pair is inconsistent".to_string(),
                ));
            }
        };
        // A create has no preimage, so every supplied reference is one this write
        // attaches.
        let mut references =
            Self::authorize_scope_reference(&mut *transaction, authorize, None, scope).await?;
        references.extend(
            Self::authorize_optional_reference(
                &mut *transaction,
                authorize,
                VLAN_GROUP_TENANT_REFERENCE_CONTENT_TYPE,
                "tenant_id",
                None,
                new_group.tenant_id,
            )
            .await?,
        );

        Self::insert_scalar(&mut *transaction, new_group).await?;
        // The insert and its trigger waits can outlive the first decisions;
        // replay the stored row and every attached reference before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_group.id,
                Self::projection(),
            )
            .await?;
        Self::replay_references(&mut *transaction, authorize, &references).await?;
        let stored = Self::stored_row(&mut *transaction, new_group.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateVlanGroup,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VlanGroupRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *transaction, id).await? else {
            return Ok(None);
        };
        // The object decision precedes every data-dependent guard.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;

        let candidate = Self::candidate(&original, changes)?;
        // Only a newly attached reference is an actual reference decision: the
        // stored value the payload does not change needs no new right.
        let mut references = Self::authorize_scope_reference(
            &mut *transaction,
            authorize,
            Self::scope_pair(&original),
            Self::scope_pair(&candidate),
        )
        .await?;
        references.extend(
            Self::authorize_optional_reference(
                &mut *transaction,
                authorize,
                VLAN_GROUP_TENANT_REFERENCE_CONTENT_TYPE,
                "tenant_id",
                original.tenant_id,
                candidate.tenant_id,
            )
            .await?,
        );

        let result = sqlx::query(
            r#"
            UPDATE ipam_vlangroup
            SET name = $2, slug = $3, scope_id = $4, scope_type_id = $5,
                vid_ranges = $6::text[]::int4range[], tenant_id = $7, description = $8
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&candidate.name)
        .bind(&candidate.slug)
        .bind(candidate.scope_id)
        .bind(candidate.scope_type_id)
        .bind(&candidate.vid_ranges)
        .bind(candidate.tenant_id)
        .bind(candidate.description.clone().unwrap_or_default())
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update vlan_group: {}", e)))?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("VLAN group not found".to_string()));
        }

        // Replay the stored row and every attached reference immediately before
        // commit; the write may have waited on a trigger or row lock.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        Self::replay_references(&mut *transaction, authorize, &references).await?;
        let stored = Self::stored_row(&mut *transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn bulk_create(
        &self,
        items: &[NewVlanGroup],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<VlanGroupRecord>, AppError> {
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
            if item.scope_type_id.is_some() != item.scope_id.is_some() {
                return Err(AppError::Internal(
                    "VLAN group scope pair is inconsistent".to_string(),
                ));
            }
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    item.id,
                    Self::projection(),
                )
                .await?;
        }

        // Each distinct polymorphic scope pair is locked and decided once; the
        // recorded decision is replayed for the rows that actually persist.
        let mut scopes: Vec<((Uuid, Uuid), Value)> = Vec::new();
        for item in items {
            let (Some(type_id), Some(id)) = (item.scope_type_id, item.scope_id) else {
                continue;
            };
            let pair = (type_id, id);
            if scopes.iter().any(|(decided, _)| *decided == pair) {
                continue;
            }
            let references =
                Self::authorize_scope_reference(&mut *transaction, authorize, None, Some(pair))
                    .await?;
            if let Some((_, attributes)) = references.into_iter().next() {
                scopes.push((pair, attributes));
            }
        }
        let tenants: Vec<Uuid> = items.iter().filter_map(|item| item.tenant_id).collect();
        let tenant_references = Self::authorize_typed_references(
            &mut *transaction,
            authorize,
            VLAN_GROUP_TENANT_REFERENCE_CONTENT_TYPE,
            "tenant_id",
            &tenants,
        )
        .await?;

        let created = super::super::bulk_insert::execute_in_transaction(
            &mut transaction,
            items,
            |connection, item| {
                Box::pin(async move {
                    if let Err(error) =
                        SqlxVlanGroupRepository::insert_scalar(connection, item).await
                    {
                        return Err(format!(
                            "Failed to insert vlan_group '{}': {error}",
                            item.name
                        ));
                    }
                    SqlxVlanGroupRepository::stored_row(connection, item.id)
                        .await
                        .map_err(|error| {
                            format!("Failed to insert vlan_group '{}': {error}", item.name)
                        })
                })
            },
        )
        .await?;

        // Only the ids that actually persisted are replayed, together with the
        // references this batch decided for them.
        for row in &created.created {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    row.id,
                    Self::projection(),
                )
                .await?;
        }
        for row in &created.created {
            if let Some(pair) = Self::scope_pair(row)
                && let Some((_, attributes)) = scopes.iter().find(|(decided, _)| *decided == pair)
            {
                Self::replay_reference(&mut *transaction, authorize, pair.1, attributes).await?;
            }
            if let Some(tenant) = row.tenant_id
                && let Some((_, attributes)) =
                    tenant_references.iter().find(|(id, _)| *id == tenant)
            {
                Self::replay_reference(&mut *transaction, authorize, tenant, attributes).await?;
            }
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk vlan_group insert: {}", e))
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
        // `ipam_vlan.group_id` is a real blocking foreign key. The guard reports
        // that inbound block instead of detaching, rewriting or cascading the
        // member VLANs, and the scope pair has no dependent rows to clean up.
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "ipam_vlangroup",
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
