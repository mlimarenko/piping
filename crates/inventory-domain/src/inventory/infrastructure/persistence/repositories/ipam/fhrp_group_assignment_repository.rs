//! FHRP group assignment (`ipam.fhrpgroupassignment`) persistence.
//!
//! An assignment is its own registered policy class and row identity: the
//! closed projection is the `object_type` discriminator, because the registry
//! declares no attribute keys for it. The parent group and the attached
//! interface are reference `Read`s, never replacement `Create`/`Update`/`Delete`
//! identities.
//!
//! Reads carry the caller's typed row predicate, so the page, its total, an
//! empty page and the detail share one visible set. Writers take the canonical
//! transaction-bound [`InventoryMutationAuthorizer`]: the assignment identity is
//! decided on the candidate (create) or the locked stored row (update), and a
//! reference is locked `FOR SHARE` and decided with its own closed registered
//! projection. Only a reference the payload actually changes is newly read. The
//! response is read back from the writer's own connection.

use serde_json::Value;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::closed_reference_projection;
use crate::inventory::domain::{FhrpGroupAssignment, content_type};
use crate::inventory::infrastructure::persistence::repositories::content_type_lookup::lookup_content_type_id_tx;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::{
    VisibilityColumns, push_visibility_expr,
};
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, filter_column, push_order_by, push_search_ilike,
    push_string_in, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of an FHRP group assignment row.
pub const FHRP_GROUP_ASSIGNMENT_CONTENT_TYPE: &str = "ipam.fhrpgroupassignment";

/// The parent group reference token.
const FHRP_GROUP_CONTENT_TYPE: &str = "ipam.fhrpgroup";

pub const FHRP_GROUP_ASSIGNMENT_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "group_id",
        "a.group_id",
        "group_id",
        "a.group_id",
        "fhrp_groups",
        "inventory.resources.fields.group_id",
    ),
    ListColumn::fk_filter(
        "interface_id",
        "a.interface_id",
        "interface_id",
        "a.interface_id",
        "interfaces",
        "inventory.resources.fields.interface_id",
    ),
    ListColumn::enum_filter(
        "interface_type",
        "ct.app_label || '.' || ct.model",
        "ct.app_label || '.' || ct.model",
        "inventory.resources.fields.interface_type",
    ),
    ListColumn::sortable(
        "priority",
        "a.priority",
        "inventory.resources.fields.priority",
    ),
];

macro_rules! assignment_from { () => { " FROM ipam_fhrpgroupassignment a JOIN inventory_content_type ct ON ct.id=a.interface_type_id" }; }
macro_rules! assignment_select { () => { "SELECT a.id, a.group_id, ct.app_label || '.' || ct.model AS interface_type, a.interface_id, a.priority, a.created, a.last_updated, a.external_id, a.piping_synced_at" }; }

#[derive(Debug, Clone, Default)]
pub struct FhrpGroupAssignmentFilter {
    pub group_id: Vec<Uuid>,
    pub interface_id: Vec<Uuid>,
    pub interface_type: Vec<String>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
}

/// The row predicate of `ipam.fhrpgroupassignment` under the canonical `a`
/// alias. The class declares no attribute keys, so only the discriminator and
/// the row id participate; no facet is invented.
fn assignment_visibility_columns() -> VisibilityColumns {
    VisibilityColumns {
        id: "a.id",
        object_type: "'ipam.fhrpgroupassignment'",
        role_id: "NULL::text",
        site_id: "NULL::text",
        region_id: "NULL::text",
        tenant_id: "NULL::text",
        platform_id: "NULL::text",
        cluster_id: "NULL::text",
        status: "NULL::text",
        inventory_attributes: None,
    }
}

#[expect(
    async_fn_in_trait,
    reason = "Matches the inventory repository ports; consumers use the concrete SQLx repository"
)]
pub trait FhrpGroupAssignmentRepository: Send + Sync {
    /// The raw identity read kept for the in-file schema test.
    async fn get_by_id(&self, id: Uuid) -> Result<Option<FhrpGroupAssignment>, AppError>;
    /// The scoped detail read: a hidden row reads as missing.
    async fn get_scoped(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<FhrpGroupAssignment>, AppError>;
    /// The filtered page, its total and an empty page all carry the same row
    /// predicate.
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: FhrpGroupAssignmentFilter,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<FhrpGroupAssignment>, i64), AppError>;
    async fn create(
        &self,
        item: &FhrpGroupAssignment,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<FhrpGroupAssignment, AppError>;
    async fn update(
        &self,
        item: &FhrpGroupAssignment,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<FhrpGroupAssignment>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxFhrpGroupAssignmentRepository {
    pool: PgPool,
}

fn parse_row(row: &PgRow) -> Result<FhrpGroupAssignment, sqlx::Error> {
    Ok(FhrpGroupAssignment {
        id: row.try_get("id")?,
        group_id: row.try_get("group_id")?,
        interface_type: row.try_get("interface_type")?,
        interface_id: row.try_get("interface_id")?,
        priority: row.try_get("priority")?,
        created: row.try_get("created")?,
        last_updated: row.try_get("last_updated")?,
        external_id: row.try_get("external_id")?,
        piping_synced_at: row.try_get("piping_synced_at")?,
    })
}

fn push_filters(
    builder: &mut QueryBuilder<Postgres>,
    filter: &FhrpGroupAssignmentFilter,
    visibility: Option<&VisibilityPredicate>,
) -> Result<(), AppError> {
    let mut state = WhereState::new();
    push_uuid_in(
        builder,
        &mut state,
        filter_column(FHRP_GROUP_ASSIGNMENT_COLUMNS, "FHRP assignment", "group_id")?.sql,
        &filter.group_id,
    );
    push_uuid_in(
        builder,
        &mut state,
        filter_column(
            FHRP_GROUP_ASSIGNMENT_COLUMNS,
            "FHRP assignment",
            "interface_id",
        )?
        .sql,
        &filter.interface_id,
    );
    push_string_in(
        builder,
        &mut state,
        filter_column(
            FHRP_GROUP_ASSIGNMENT_COLUMNS,
            "FHRP assignment",
            "interface_type",
        )?
        .sql,
        &filter.interface_type,
    );
    push_search_ilike(
        builder,
        &mut state,
        &[
            "a.group_id",
            "a.interface_id",
            "a.priority",
            "ct.app_label || '.' || ct.model",
        ],
        filter.search.as_deref(),
    );
    if let Some(predicate) = visibility {
        state.and(builder);
        push_visibility_expr(builder, predicate, &assignment_visibility_columns());
    }
    Ok(())
}

/// Authorize one reference row for `Read` on its persisted identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. The canonical registry names the table and the declared keys, so
/// the evaluator receives the row's closed projection.
async fn authorize_reference(
    tx: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &str,
    field: &str,
    id: Uuid,
) -> Result<Value, AppError> {
    let definition = content_type::by_token(token)
        .ok_or_else(|| AppError::Validation(format!("unregistered reference type: {token}")))?;
    let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(definition.table)
        .push(" t WHERE id=")
        .push_bind(id)
        .push(" FOR SHARE");
    let row: Option<Value> = query
        .build_query_scalar()
        .fetch_optional(&mut **tx)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let row = row.ok_or_else(|| AppError::Validation(format!("{field} does not exist")))?;
    authorize
        .authorize(
            tx.as_mut(),
            Action::Read,
            id,
            closed_reference_projection(token, &row)?,
        )
        .await?;
    Ok(row)
}

/// The typed interface row and its registry content-type id. The table comes
/// from the canonical registry after the domain's closed allowlist, and the row
/// is locked `FOR SHARE` because the polymorphic UUID has no database FK.
async fn lock_typed_interface(
    tx: &mut Transaction<'_, Postgres>,
    item: &FhrpGroupAssignment,
) -> Result<(Uuid, Value), AppError> {
    item.validate()?;
    let definition = content_type::by_token(&item.interface_type)
        .ok_or_else(|| AppError::Validation("Interface content type is not registered".into()))?;
    let type_id = lookup_content_type_id_tx(tx, definition.app_label, definition.model)
        .await?
        .ok_or_else(|| AppError::Validation("Interface content type is not seeded".into()))?;
    let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(definition.table)
        .push(" t WHERE id=")
        .push_bind(item.interface_id)
        .push(" FOR SHARE");
    let row: Option<Value> = query
        .build_query_scalar()
        .fetch_optional(&mut **tx)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let row = row.ok_or_else(|| {
        AppError::Validation("Interface does not exist for the selected interface_type".into())
    })?;
    Ok((type_id, row))
}

/// The candidate interface reference decision, shared by create and the changed
/// branch of update. The interface is a structural reference: only its own
/// registered class `Read` is required, exactly as the accepted association
/// target contract does. The interface's host is not an attachment prerequisite;
/// the assignment response carries no host or interface label, so no Device/VM
/// Inventory or connection-target decision applies here.
async fn authorize_interface(
    tx: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    item: &FhrpGroupAssignment,
    row: &Value,
) -> Result<(), AppError> {
    authorize
        .authorize(
            tx.as_mut(),
            Action::Read,
            item.interface_id,
            closed_reference_projection(&item.interface_type, row)?,
        )
        .await
}

impl SqlxFhrpGroupAssignmentRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The exact policy projection: an assignment is a registered coarse class
    /// with no declared attribute keys, so its closed projection is the
    /// discriminator alone.
    fn projection() -> Value {
        serde_json::json!({ "object_type": FHRP_GROUP_ASSIGNMENT_CONTENT_TYPE })
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. An assignment stores neither tags
    /// nor custom fields, so it takes no field-catalog lock.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    /// Lock the persisted row the payload replaces, including its persisted
    /// interface token.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<FhrpGroupAssignment>, AppError> {
        sqlx::query(concat!(
            assignment_select!(),
            assignment_from!(),
            " WHERE a.id=$1 FOR UPDATE OF a"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(classify_sqlx_error_owned)?
        .as_ref()
        .map(parse_row)
        .transpose()
        .map_err(classify_sqlx_error_owned)
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds rather than what the payload asked for.
    async fn stored_row(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<FhrpGroupAssignment, AppError> {
        sqlx::query(concat!(
            assignment_select!(),
            assignment_from!(),
            " WHERE a.id=$1"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(classify_sqlx_error_owned)?
        .as_ref()
        .map(parse_row)
        .transpose()
        .map_err(classify_sqlx_error_owned)?
        .ok_or_else(|| AppError::NotFound("FHRP group assignment not found".into()))
    }

    async fn count_filtered(
        &self,
        filter: &FhrpGroupAssignmentFilter,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<i64, AppError> {
        let mut builder =
            QueryBuilder::<Postgres>::new(concat!("SELECT COUNT(*)", assignment_from!()));
        push_filters(&mut builder, filter, visibility)?;
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)
    }
}

impl FhrpGroupAssignmentRepository for SqlxFhrpGroupAssignmentRepository {
    async fn get_by_id(&self, id: Uuid) -> Result<Option<FhrpGroupAssignment>, AppError> {
        sqlx::query(concat!(
            assignment_select!(),
            assignment_from!(),
            " WHERE a.id=$1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(classify_sqlx_error_owned)?
        .as_ref()
        .map(parse_row)
        .transpose()
        .map_err(classify_sqlx_error_owned)
    }

    async fn get_scoped(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<FhrpGroupAssignment>, AppError> {
        let mut query =
            QueryBuilder::<Postgres>::new(concat!(assignment_select!(), assignment_from!()));
        query.push(" WHERE a.id=").push_bind(id);
        if let Some(predicate) = visibility {
            query.push(" AND ");
            push_visibility_expr(&mut query, predicate, &assignment_visibility_columns());
        }
        query
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)?
            .as_ref()
            .map(parse_row)
            .transpose()
            .map_err(classify_sqlx_error_owned)
    }

    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: FhrpGroupAssignmentFilter,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<FhrpGroupAssignment>, i64), AppError> {
        let mut query = QueryBuilder::<Postgres>::new(concat!(
            assignment_select!(),
            ", COUNT(*) OVER() AS total_count",
            assignment_from!()
        ));
        push_filters(&mut query, &filter, visibility)?;
        push_order_by(
            &mut query,
            FHRP_GROUP_ASSIGNMENT_COLUMNS,
            filter.sort.as_ref(),
            "a.priority",
        );
        query
            .push(", a.id LIMIT ")
            .push_bind(i64::from(clamp_limit(limit)))
            .push(" OFFSET ")
            .push_bind(i64::from(clamp_offset(offset)));
        let rows = query
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)?;
        let total = match rows.first() {
            Some(row) => row
                .try_get("total_count")
                .map_err(classify_sqlx_error_owned)?,
            None => self.count_filtered(&filter, visibility).await?,
        };
        let items = rows
            .iter()
            .map(parse_row)
            .collect::<Result<Vec<_>, _>>()
            .map_err(classify_sqlx_error_owned)?;
        Ok((items, total))
    }

    async fn create(
        &self,
        item: &FhrpGroupAssignment,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<FhrpGroupAssignment, AppError> {
        item.validate()?;
        let mut tx = self.begin_mutation().await?;
        // The candidate assignment identity is decided first.
        authorize
            .authorize(tx.as_mut(), Action::Create, item.id, Self::projection())
            .await?;
        // The group is a reference Read on its own class.
        authorize_reference(
            &mut tx,
            authorize,
            FHRP_GROUP_CONTENT_TYPE,
            "group_id",
            item.group_id,
        )
        .await?;
        // The interface is validated through the canonical registry inside this
        // transaction and read as its own typed reference.
        let (type_id, interface_row) = lock_typed_interface(&mut tx, item).await?;
        authorize_interface(&mut tx, authorize, item, &interface_row).await?;
        sqlx::query("INSERT INTO ipam_fhrpgroupassignment (id,group_id,interface_type_id,interface_id,priority,external_id,piping_synced_at,created,last_updated) VALUES ($1,$2,$3,$4,$5,$6,$7,NOW(),NOW())")
            .bind(item.id).bind(item.group_id).bind(type_id).bind(item.interface_id).bind(item.priority)
            .bind(item.external_id).bind(item.piping_synced_at)
            .execute(&mut *tx).await.map_err(classify_sqlx_error_owned)?;
        // Replay the stored identity and every attached reference before commit.
        authorize
            .authorize(tx.as_mut(), Action::Create, item.id, Self::projection())
            .await?;
        authorize_reference(
            &mut tx,
            authorize,
            FHRP_GROUP_CONTENT_TYPE,
            "group_id",
            item.group_id,
        )
        .await?;
        authorize_interface(&mut tx, authorize, item, &interface_row).await?;
        let stored = Self::stored_row(&mut *tx, item.id).await?;
        tx.commit().await.map_err(classify_sqlx_error_owned)?;
        Ok(stored)
    }

    async fn update(
        &self,
        item: &FhrpGroupAssignment,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<FhrpGroupAssignment>, AppError> {
        let mut tx = self.begin_mutation().await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *tx, item.id).await? else {
            return Ok(None);
        };
        authorize
            .authorize(tx.as_mut(), Action::Update, item.id, Self::projection())
            .await?;
        let (type_id, interface_row) = lock_typed_interface(&mut tx, item).await?;
        let group_changed = item.group_id != original.group_id;
        let interface_changed = item.interface_id != original.interface_id
            || item.interface_type != original.interface_type;
        // Only a reference the payload actually changes is newly attached; an
        // unchanged pair keeps its row and needs no new read right.
        if group_changed {
            authorize_reference(
                &mut tx,
                authorize,
                FHRP_GROUP_CONTENT_TYPE,
                "group_id",
                item.group_id,
            )
            .await?;
        }
        if interface_changed {
            authorize_interface(&mut tx, authorize, item, &interface_row).await?;
        }
        let result = sqlx::query("UPDATE ipam_fhrpgroupassignment SET group_id=$2, interface_type_id=$3, interface_id=$4, priority=$5, external_id=$6, piping_synced_at=$7, last_updated=NOW() WHERE id=$1")
            .bind(item.id).bind(item.group_id).bind(type_id).bind(item.interface_id).bind(item.priority)
            .bind(item.external_id).bind(item.piping_synced_at)
            .execute(&mut *tx).await.map_err(classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("FHRP group assignment not found".into()));
        }
        // Replay immediately before commit; the write may have waited on a row
        // lock or a trigger.
        authorize
            .authorize(tx.as_mut(), Action::Update, item.id, Self::projection())
            .await?;
        if group_changed {
            authorize_reference(
                &mut tx,
                authorize,
                FHRP_GROUP_CONTENT_TYPE,
                "group_id",
                item.group_id,
            )
            .await?;
        }
        if interface_changed {
            authorize_interface(&mut tx, authorize, item, &interface_row).await?;
        }
        let stored = Self::stored_row(&mut *tx, item.id).await?;
        tx.commit().await.map_err(classify_sqlx_error_owned)?;
        Ok(Some(stored))
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut tx = self.begin_mutation().await?;
        authorize
            .authorize(tx.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        let deleted = super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut tx,
            "ipam_fhrpgroupassignment",
            id,
        )
        .await?;
        if deleted == 0 {
            return Err(AppError::NotFound("FHRP group assignment not found".into()));
        }
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(tx.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        tx.commit().await.map_err(classify_sqlx_error_owned)?;
        Ok(())
    }
}
