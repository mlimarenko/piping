//! Circuit group repository — typed Inventory read scope over
//! `circuits_circuitgroup`, and the canonical per-object write decisions.
//!
//! `circuits.circuitgroup` is a registered coarse public content type: the
//! object-reference registry resolves the row and declares no attribute keys, so
//! the caller's typed read predicate decides on the row id. The list page, its
//! total, the search and an empty page are rendered from the same candidate
//! builder, so all four describe one visible set.
//!
//! The collection read takes the caller's predicate directly instead of a coarse
//! Inventory veto: an object-scoped `inventory:<id>` read grant therefore reads
//! exactly that row and any hidden row reads like a missing one.
//!
//! Every mutation is decided by the canonical [`InventoryMutationAuthorizer`]
//! inside the write transaction: create on the candidate, update on the locked
//! original and the effective candidate, delete on the requested id before the
//! missing fast path, and the same decision is replayed immediately before
//! commit so authority committed while the writer waited is observed. The
//! payload owns `name`, `slug`, `description`, `tenant_id` and `comments` only;
//! `owner_id`, `tags`, the custom-field document and the import watermark
//! (`external_id`, `piping_synced_at`) belong to other owners and are never
//! rewritten here. The returned record is read back from the database inside that
//! transaction, so the response is the stored row rather than an echo of the
//! payload.
//!
//! A tenant reference the payload attaches, or changes, is decided as a `Read` on
//! its own persisted identity (and must exist); an unchanged tenant keeps its row
//! and needs no new read right. Deletion goes through the shared inventory guard,
//! which holds the circuit-group graph, retires the row's secret consumers and
//! lets the database cascade the group's own membership rows exactly as the
//! schema declares.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::CircuitGroup;
use crate::inventory::domain::content_type;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

use super::super::object_ref_resolver::object_ref_visibility_columns;
use super::super::visibility_sql::push_visibility_expr;

/// The canonical content type of a circuit-group row.
pub const CIRCUIT_GROUP_CONTENT_TYPE: &str = "circuits.circuitgroup";

/// The content type of the optional tenant: the reference the payload may attach
/// or change. The token belongs to the class that owns it.
pub const CIRCUIT_GROUP_TENANT_CONTENT_TYPE: &str = "tenancy.tenant";

pub const CIRCUIT_GROUP_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "t.name", "inventory.resources.fields.name"),
    ListColumn::sortable("slug", "t.slug", "inventory.resources.fields.slug"),
    ListColumn::fk_filter(
        "tenant",
        "t.tenant_id",
        "tenant_id",
        "t.tenant_id",
        "Tenants",
        "inventory.resources.fields.tenant",
    ),
    ListColumn::sortable(
        "description",
        "t.description",
        "inventory.resources.fields.description",
    ),
    ListColumn::sortable(
        "comments",
        "t.comments",
        "inventory.resources.fields.comments",
    ),
];

/// The row projection shared by the list page, the single read, the locked
/// preimage and the stored result of a write. Under the `t` alias the typed
/// predicate compiler, the search, the ordering and the row lock all name the
/// same row.
macro_rules! circuit_group_row_columns {
    () => {
        r#"
    t.id, t.name, t.slug, t.description, t.tenant_id, t.comments, t.custom_field_data
"#
    };
}

/// Selection, paging, filtering and ordering for the circuit-group collection,
/// plus the caller's typed Inventory row predicate.
pub struct CircuitGroupListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub tenant_ids: &'a [Uuid],
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    pub visibility: Option<&'a VisibilityPredicate>,
}

/// The columns one circuit-group write owns.
///
/// The custom-field document, `owner_id`, `tags` and the import watermark are
/// absent by construction: no statement here rewrites them.
#[derive(Debug, Clone)]
pub struct CircuitGroupWrite {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub description: String,
    pub tenant_id: Option<Uuid>,
    pub comments: String,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait CircuitGroupRepository: Send + Sync {
    /// The one circuit-group read. `visibility` is the caller's typed Inventory
    /// row predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<CircuitGroup>, AppError>;
    /// The filtered candidate set of one circuit-group page. The caller's typed
    /// row predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list_paginated(
        &self,
        params: CircuitGroupListParams<'_>,
    ) -> Result<(Vec<CircuitGroup>, i64), AppError>;
    /// Insert one circuit group, decided by the canonical authorizer on the
    /// candidate row, and return the stored read-back.
    async fn create(
        &self,
        new_circuit_group: &CircuitGroupWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CircuitGroup, AppError>;
    /// Replace the payload's own columns on the locked row after the `Update`
    /// decision and return the stored read-back. A missing row is `None`.
    async fn update(
        &self,
        id: Uuid,
        circuit_group: &CircuitGroupWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<CircuitGroup>, AppError>;
    /// Delete the requested identity after the `Delete` decision and the shared
    /// FK/secret guard, and report how many rows the guard removed.
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<u64, AppError>;
}

#[derive(Clone)]
pub struct SqlxCircuitGroupRepository {
    pool: PgPool,
}

impl SqlxCircuitGroupRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<CircuitGroup, AppError> {
        Ok(CircuitGroup {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read circuits_circuitgroup id: {}", e))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read circuits_circuitgroup name: {}", e))
            })?,
            slug: row.try_get("slug").map_err(|e| {
                AppError::Database(format!("Failed to read circuits_circuitgroup slug: {}", e))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuitgroup description: {}",
                    e
                ))
            })?,
            tenant_id: row.try_get("tenant_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuitgroup tenant_id: {}",
                    e
                ))
            })?,
            comments: row.try_get("comments").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuitgroup comments: {}",
                    e
                ))
            })?,
            custom_fields: col(row, "custom_field_data")?,
        })
    }

    fn definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(CIRCUIT_GROUP_CONTENT_TYPE).ok_or_else(|| {
            AppError::Internal("Circuit group content type is not registered".into())
        })
    }

    fn definition_of(
        token: &'static str,
        what: &str,
    ) -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(token)
            .ok_or_else(|| AppError::Internal(format!("{what} content type is not registered")))
    }

    /// The exact policy projection: `circuits.circuitgroup` is a registered
    /// coarse public type, so its closed projection is the `object_type`
    /// discriminator and the registry declares no additional attribute keys. The
    /// candidate, the locked original and every replay project identically.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": CIRCUIT_GROUP_CONTENT_TYPE })
    }

    /// The caller's row predicate rendered against the `circuits_circuitgroup`
    /// row under the canonical `t` alias. The declared projection carries no
    /// attribute key, so only the row id decides a row, exactly as the registry
    /// states.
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

    /// The one candidate builder of the collection read: search, the tenant
    /// filter and the caller's typed row predicate.
    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        params: &CircuitGroupListParams<'_>,
    ) -> Result<(), AppError> {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &["t.name", "t.slug", "t.description", "t.comments"],
            params.search.as_deref(),
        );
        push_uuid_in(builder, &mut where_state, "t.tenant_id", params.tenant_ids);
        if let Some(predicate) = params.visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    async fn count_filtered(&self, params: &CircuitGroupListParams<'_>) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::new("SELECT COUNT(*) FROM circuits_circuitgroup t");
        Self::push_list_filters(&mut builder, params)?;
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to count circuits_circuitgroups: {}", e))
            })
    }

    /// The one canonical circuit-group write transaction. Isolation and the
    /// shared membership/graph/field-catalog order match every other native
    /// Inventory writer and the group's own delete guard: the circuit-group graph
    /// owner (hardware graph plus its advisory key) is entered before the field
    /// catalog, so a request decides against authority that is current when its
    /// row and intent locks are granted.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *transaction)
            .await?;
        crate::inventory::application::tag_authorization::authorize_native_memberships(
            &mut transaction,
        )
        .await?;
        super::circuit_group_assignment_repository::lock_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// Authorize one reference row for `Read` on its persisted identity, locked
    /// `FOR SHARE` first so authority is decided on the row that will actually be
    /// referenced. The canonical content-type registry names the table and the
    /// declared facet keys, so the reference reaches the evaluator as its closed
    /// projection; a missing row is a validation refusal.
    async fn authorize_reference(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &'static str,
        field: &str,
        id: Uuid,
    ) -> Result<(), AppError> {
        let definition = Self::definition_of(token, "Circuit group reference")?;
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
        let row = row.ok_or_else(|| AppError::Validation(format!("{field} does not exist")))?;
        let declared = content_type::inventory_type_attribute_keys(token).ok_or_else(|| {
            AppError::Internal("Circuit group reference has no inventory policy".into())
        })?;
        let mut attributes = serde_json::Map::new();
        attributes.insert("object_type".to_string(), serde_json::json!(token));
        for key in declared {
            let value = row.get(*key).ok_or_else(|| {
                AppError::Internal(format!(
                    "Circuit group reference projection omits declared key {key}"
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

    /// The `Read` decision of the tenant a create attaches, when it names one.
    async fn authorize_attached_tenant(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        circuit_group: &CircuitGroupWrite,
    ) -> Result<(), AppError> {
        if let Some(id) = circuit_group.tenant_id {
            Self::authorize_reference(
                transaction,
                authorize,
                CIRCUIT_GROUP_TENANT_CONTENT_TYPE,
                "tenant_id",
                id,
            )
            .await?;
        }
        Ok(())
    }

    /// The `Read` decision of the tenant an update actually changes. An unchanged
    /// tenant keeps its row and needs no new read right; a removed one attaches
    /// nothing.
    async fn authorize_changed_tenant(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        original: &CircuitGroup,
        circuit_group: &CircuitGroupWrite,
    ) -> Result<(), AppError> {
        match (circuit_group.tenant_id, original.tenant_id) {
            (Some(new_id), Some(old_id)) if new_id == old_id => Ok(()),
            (Some(new_id), _) => {
                Self::authorize_reference(
                    transaction,
                    authorize,
                    CIRCUIT_GROUP_TENANT_CONTENT_TYPE,
                    "tenant_id",
                    new_id,
                )
                .await
            }
            (None, _) => Ok(()),
        }
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for which values the request actually changes.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<CircuitGroup>, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            circuit_group_row_columns!(),
            " FROM circuits_circuitgroup t WHERE t.id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock circuits_circuitgroup: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds rather than what the payload asked for.
    async fn stored_row(connection: &mut PgConnection, id: Uuid) -> Result<CircuitGroup, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            circuit_group_row_columns!(),
            " FROM circuits_circuitgroup t WHERE t.id = $1"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to reload circuits_circuitgroup: {}", e)))?
        .ok_or_else(|| AppError::NotFound("Circuit group not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Insert the payload row. Only the payload's columns and the `NOT NULL`
    /// column without a schema default (`custom_field_data`) are named: tags, the
    /// owner and the import metadata keep the defaults of their own owners.
    async fn insert_row(
        connection: &mut PgConnection,
        circuit_group: &CircuitGroupWrite,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"
            INSERT INTO circuits_circuitgroup (
                id, custom_field_data, name, slug, description, tenant_id, comments
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6)
            "#,
        )
        .bind(circuit_group.id)
        .bind(&circuit_group.name)
        .bind(&circuit_group.slug)
        .bind(&circuit_group.description)
        .bind(circuit_group.tenant_id)
        .bind(&circuit_group.comments)
        .execute(connection)
        .await?;
        Ok(())
    }
}

impl CircuitGroupRepository for SqlxCircuitGroupRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<CircuitGroup>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(circuit_group_row_columns!());
        builder.push(" FROM circuits_circuitgroup t WHERE t.id = ");
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to load circuits_circuitgroup: {}", e))
            })?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_paginated(
        &self,
        params: CircuitGroupListParams<'_>,
    ) -> Result<(Vec<CircuitGroup>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder
            .push(circuit_group_row_columns!())
            .push(", COUNT(*) OVER() AS total_count FROM circuits_circuitgroup t");
        Self::push_list_filters(&mut builder, &params)?;
        push_order_by(
            &mut builder,
            CIRCUIT_GROUP_COLUMNS,
            params.sort.as_ref(),
            "t.name",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!("Failed to list circuits_circuitgroups: {}", e))
        })?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuitgroup total_count: {}",
                    e
                ))
            })?,
            // The empty page must report the same filtered total, never the
            // unfiltered row count.
            None => self.count_filtered(&params).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<CircuitGroup>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_circuit_group: &CircuitGroupWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CircuitGroup, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The object decision precedes every data-dependent guard, so an
        // unauthorized caller cannot probe a referenced tenant or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_circuit_group.id,
                Self::projection(),
            )
            .await?;
        // A create has no preimage, so the tenant it names is newly attached.
        Self::authorize_attached_tenant(&mut transaction, authorize, new_circuit_group).await?;

        Self::insert_row(&mut *transaction, new_circuit_group)
            .await
            .map_err(classify_sqlx_error_owned)?;
        // The insert and its FK/trigger waits can outlive the first decisions;
        // replay the stored identity and the attached reference before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_circuit_group.id,
                Self::projection(),
            )
            .await?;
        Self::authorize_attached_tenant(&mut transaction, authorize, new_circuit_group).await?;
        let stored = Self::stored_row(&mut *transaction, new_circuit_group.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        circuit_group: &CircuitGroupWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<CircuitGroup>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision. The payload owns every
        // column it writes, so the effective candidate is the payload itself; the
        // row lock is what makes the decision and the write see one row.
        let Some(original) = Self::locked_original(&mut *transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row before the write, so an
        // unauthorized caller can never observe stored state through a conflict
        // or a data error.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        Self::authorize_changed_tenant(&mut transaction, authorize, &original, circuit_group)
            .await?;

        // The payload edits only its own columns. Tags, the owner, the
        // custom-field document and the import metadata belong to other owners
        // and are never reset here.
        let result = sqlx::query(
            r#"
            UPDATE circuits_circuitgroup
            SET name = $2, slug = $3, description = $4, tenant_id = $5, comments = $6
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&circuit_group.name)
        .bind(&circuit_group.slug)
        .bind(&circuit_group.description)
        .bind(circuit_group.tenant_id)
        .bind(&circuit_group.comments)
        .execute(&mut *transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Circuit group not found".to_string()));
        }

        // Replay immediately before commit; the update may have waited on a
        // trigger or row lock.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        Self::authorize_changed_tenant(&mut transaction, authorize, &original, circuit_group)
            .await?;
        let stored = Self::stored_row(&mut *transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<u64, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // Delete authority is decided on the requested identity even when the row
        // is absent, so an unauthorized caller gets the same refusal either way,
        // while an authorized request keeps its existing zero-row answer.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        // The shared guard holds the circuit-group graph, refuses an inbound
        // `NO ACTION`/`RESTRICT` reference and retires the row's own secret
        // consumers through the canonical lifecycle. The group's membership rows
        // are removed by the schema's own deferred `ON DELETE CASCADE`: this does
        // not detach, cascade or clean up assignments itself.
        let deleted = super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "circuits_circuitgroup",
            id,
        )
        .await?;
        // The guard scans referencing rows after the first decision; re-authorize
        // the same identity before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        transaction.commit().await?;
        Ok(deleted)
    }
}
