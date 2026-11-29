//! Circuit repository — CRUD over `circuits_circuit`.
//!
//! Runtime sqlx only (`sqlx::query` + `.bind`) so the crate type-checks and the
//! contract verifies via `cargo check` without a database.
//!
//! `circuits.circuit` is a registered coarse public content type: its closed
//! projection is the `object_type` discriminator, the registry declares no
//! additional attribute keys, and the row addresses itself plus its required
//! `provider` and `type` references. Its read predicate is therefore the row id.
//! The hydrated `provider_name`, `type_name` and `tenant_name` labels are decided
//! separately through each referenced class's own predicate, so a reference the
//! caller may not read contributes no name while the structural FK ids and the
//! circuit row stay visible. `provider_account_id` is a structural id only: the
//! collection row carries no account label.
//!
//! Every mutation is decided by the canonical [`InventoryMutationAuthorizer`]
//! inside the write transaction, and the returned record is read back from the
//! database inside that transaction, so the response is the stored row rather
//! than an echo of the payload. A mutation only ever authorizes the circuit
//! itself plus the references a create/update newly attaches: it never demands a
//! standalone read of the circuit being written and never substitutes a parent
//! read. `termination_a_id`/`termination_z_id` are pointers with no foreign key,
//! so the writer verifies each named termination row exists and is readable
//! without inventing a reciprocal `circuit_id`/`term_side` relationship.
//!
//! The collection DTO has no custom-field column and the detail DTO does not
//! expose the stored document either; `custom_field_data` is read only so the
//! existing update merge keeps its stored value and a write response reflects the
//! stored row.

use chrono::NaiveDate;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::super::{ListColumn, SortSpec, push_order_by, push_string_in, push_uuid_in};
use super::super::object_ref_resolver::object_ref_visibility_columns;
use super::super::visibility_sql::push_visibility_expr;
use super::circuit_termination_repository::CIRCUIT_TERMINATION_CONTENT_TYPE;
use super::circuit_type_repository::CIRCUIT_TYPE_CONTENT_TYPE;
use super::provider_account_repository::PROVIDER_ACCOUNT_CONTENT_TYPE;
use super::provider_repository::PROVIDER_CONTENT_TYPE;
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::shared::list_query::WhereState;
use crate::shared::list_query::push_search_ilike;
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

/// The canonical content type of a circuit row.
pub const CIRCUIT_CONTENT_TYPE: &str = "circuits.circuit";

/// The content type of the optional tenant, used for the hydrated `tenant_name`
/// label. The provider and circuit-type labels reuse the constant of the class
/// that owns each token (`circuits.provider`, `circuits.circuittype`).
pub const CIRCUIT_TENANT_CONTENT_TYPE: &str = "tenancy.tenant";

// The optional `termination_a_id`/`termination_z_id` pointers reference the
// circuit-termination class's registered coarse public type. Its token is
// declared by that class's own repository (`circuit_termination_repository`) and
// imported above, so the pointer legs reuse the single owner instead of
// restating the token. The pointers carry no foreign key, so existence and
// readability are decided here rather than left to the schema.

pub const CIRCUIT_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("cid", "q.cid", "inventory.circuits.columns.cid"),
    ListColumn::enum_filter(
        "status",
        "q.status",
        "c.status",
        "inventory.circuits.columns.status",
    ),
    // The reference columns sort by the projected label alias, never by the
    // joined raw name: a reference the caller may not read projects `NULL`
    // there, so the ordering cannot compare a name that is not visible.
    ListColumn::fk_filter(
        "provider",
        "q.provider_name",
        "provider_id",
        "c.provider_id",
        "providers",
        "inventory.circuits.columns.provider",
    ),
    ListColumn::fk_filter(
        "circuit_type",
        "q.type_name",
        "type_id",
        "c.type_id",
        "circuit-types",
        "inventory.circuits.columns.circuitType",
    ),
    ListColumn::fk_filter(
        "tenant",
        "q.tenant_name",
        "tenant_id",
        "c.tenant_id",
        "tenants",
        "inventory.circuits.columns.tenant",
    ),
    ListColumn::sortable(
        "install_date",
        "q.install_date",
        "inventory.circuits.columns.installDate",
    ),
    ListColumn::sortable(
        "termination_date",
        "q.termination_date",
        "inventory.circuits.columns.terminationDate",
    ),
    ListColumn::sortable(
        "commit_rate",
        "q.commit_rate",
        "inventory.circuits.columns.commitRate",
    ),
    ListColumn::sortable(
        "distance",
        "q.distance",
        "inventory.circuits.columns.distance",
    ),
    ListColumn::sortable(
        "distance_unit",
        "q.distance_unit",
        "inventory.circuits.columns.distanceUnit",
    ),
    ListColumn::sortable(
        "description",
        "q.description",
        "inventory.circuits.columns.description",
    ),
    ListColumn::sortable(
        "comments",
        "q.comments",
        "inventory.circuits.columns.comments",
    ),
];

/// Representation of a `circuits_circuit` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct CircuitRecord {
    pub id: Uuid,
    pub cid: String,
    pub status: String,
    pub provider_id: Uuid,
    pub type_id: Uuid,
    pub tenant_id: Option<Uuid>,
    pub provider_account_id: Option<Uuid>,
    pub termination_a_id: Option<Uuid>,
    pub termination_z_id: Option<Uuid>,
    pub install_date: Option<NaiveDate>,
    pub termination_date: Option<NaiveDate>,
    pub commit_rate: Option<i32>,
    pub description: String,
    pub comments: String,
    pub distance: Option<f64>,
    pub distance_unit: Option<String>,
    pub custom_field_data: Option<serde_json::Value>,
}

/// Hydrated list row for `circuits_circuit` — includes provider/type/tenant
/// names resolved via LEFT JOIN for the collection list endpoint.
#[derive(Debug, Clone)]
pub struct CircuitListItem {
    pub record: CircuitRecord,
    pub provider_name: Option<String>,
    pub type_name: Option<String>,
    pub tenant_name: Option<String>,
}

/// Input for creating a new `circuits_circuit` row.
#[derive(Debug, Clone)]
pub struct NewCircuit {
    pub id: Uuid,
    pub cid: String,
    pub status: Option<String>,
    pub provider_id: Uuid,
    pub type_id: Uuid,
    pub tenant_id: Option<Uuid>,
    pub provider_account_id: Option<Uuid>,
    pub termination_a_id: Option<Uuid>,
    pub termination_z_id: Option<Uuid>,
    pub install_date: Option<NaiveDate>,
    pub termination_date: Option<NaiveDate>,
    pub commit_rate: Option<i32>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub distance: Option<f64>,
    pub distance_unit: Option<String>,
}

/// Fields that may be updated on an existing `circuits_circuit` row.
#[derive(Debug, Clone)]
pub struct UpdateCircuit {
    pub cid: Option<String>,
    pub status: Option<String>,
    pub provider_id: Option<Uuid>,
    pub type_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub provider_account_id: Option<Uuid>,
    pub termination_a_id: Option<Uuid>,
    pub termination_z_id: Option<Uuid>,
    pub install_date: Option<NaiveDate>,
    pub termination_date: Option<NaiveDate>,
    pub commit_rate: Option<i32>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub distance: Option<f64>,
    pub distance_unit: Option<String>,
}

/// Result of a bulk-create operation.
#[derive(Debug, Clone)]
pub struct BulkCircuitResult {
    pub created: Vec<CircuitRecord>,
    pub errors: Vec<String>,
}

/// The separate read scopes of the three labels a circuit collection row
/// hydrates. No scope is inherited from the circuit rows: each label is decided
/// on the referenced class's own predicate, and a missing grant stays the
/// constant `Never` (label withheld).
#[derive(Debug, Clone, Copy, Default)]
pub struct CircuitLabelVisibility<'a> {
    pub provider: Option<&'a VisibilityPredicate>,
    pub circuit_type: Option<&'a VisibilityPredicate>,
    pub tenant: Option<&'a VisibilityPredicate>,
}

/// Selection, paging, filtering and ordering for the circuit collection, plus
/// the caller's typed Inventory row predicate and the separate predicates of the
/// labels it hydrates.
pub struct CircuitListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub provider_ids: Vec<Uuid>,
    pub tenant_ids: Vec<Uuid>,
    pub type_ids: Vec<Uuid>,
    pub status: Vec<String>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    /// The circuit row predicate; a hidden row is absent from page and total.
    pub visibility: Option<&'a VisibilityPredicate>,
    /// The three label predicates; a hidden reference keeps its structural id
    /// but contributes no name.
    pub labels: CircuitLabelVisibility<'a>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait CircuitRepository: Send + Sync {
    /// The one circuit read. `visibility` is the caller's typed Inventory row
    /// predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<CircuitRecord>, AppError>;
    /// The filtered candidate set of one circuit page. The caller's row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list_hydrated(
        &self,
        params: CircuitListParams<'_>,
    ) -> Result<(Vec<CircuitListItem>, i64), AppError>;
    async fn create(
        &self,
        new_circuit: &NewCircuit,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CircuitRecord, AppError>;
    /// Replace the payload's own columns on the locked row after the `Update`
    /// decision and, only for newly attached references, their `Read` decisions.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateCircuit,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<CircuitRecord>, AppError>;
    /// Insert every candidate after one batch-wide `Create`/reference decision
    /// and report per-item SQL outcomes inside one transaction.
    async fn bulk_create(
        &self,
        items: &[NewCircuit],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkCircuitResult, AppError>;
    /// Delete the requested identity after the `Delete` decision and the shared
    /// guard. A member of a circuit group stays a structured blocker; the
    /// termination pointers and `circuits_circuittermination.circuit_id` have no
    /// foreign key, so deleting a circuit still leaves those rows in place.
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxCircuitRepository {
    pool: PgPool,
}

// `distance` is NUMERIC in the schema but `f64` in the domain, and sqlx does
// not decode NUMERIC into f64 — the cast is what makes the column readable at
// all. Without it the read failed, `.ok()` turned the failure into `None`, and
// `update()` (which merges unspecified fields from the row it just read) wrote
// that `None` back: an operator-entered circuit length was destroyed by the
// next unrelated edit.
//
// The block is the row projection shared by the list page and the detail read.
// The stored custom-field document is read only so the update merge keeps it;
// no read statement rewrites it and neither response exposes it.
macro_rules! circuit_row_columns {
    () => {
        r#"
    c.id, c.cid, c.status, c.provider_id, c.type_id, c.tenant_id,
    c.provider_account_id, c.termination_a_id, c.termination_z_id,
    c.install_date, c.termination_date, c.commit_rate, c.description,
    c.comments, c.distance::float8 AS distance, c.distance_unit,
    c.custom_field_data
"#
    };
}

impl SqlxCircuitRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(CIRCUIT_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("Circuit content type is not registered".into()))
    }

    fn definition_of(
        token: &'static str,
        what: &str,
    ) -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(token)
            .ok_or_else(|| AppError::Internal(format!("{what} content type is not registered")))
    }

    /// The exact policy projection: `circuits.circuit` is a registered coarse
    /// public type, so its closed projection is the `object_type` discriminator
    /// and the registry declares no additional attribute keys. The create, the
    /// locked original, the stored result and every replay project identically.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": CIRCUIT_CONTENT_TYPE })
    }

    /// The one canonical circuit write transaction. Isolation and the shared
    /// membership/graph/field-catalog locks match every other native Inventory
    /// writer, and the circuit-group owner is entered before its assignment rows
    /// (its statement triggers take the same graph and advisory locks), so the
    /// request decides against authority that is current when its row locks are
    /// granted.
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

    /// The `Read` decisions and existence checks of the references a create
    /// attaches: the two required rows and the four optional ones the payload
    /// names, including the termination pointers that carry no foreign key.
    async fn authorize_new_references(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        circuit: &NewCircuit,
    ) -> Result<(), AppError> {
        Self::authorize_reference(
            transaction,
            authorize,
            PROVIDER_CONTENT_TYPE,
            "provider_id",
            circuit.provider_id,
        )
        .await?;
        Self::authorize_reference(
            transaction,
            authorize,
            CIRCUIT_TYPE_CONTENT_TYPE,
            "type_id",
            circuit.type_id,
        )
        .await?;
        if let Some(id) = circuit.provider_account_id {
            Self::authorize_reference(
                transaction,
                authorize,
                PROVIDER_ACCOUNT_CONTENT_TYPE,
                "provider_account_id",
                id,
            )
            .await?;
        }
        if let Some(id) = circuit.tenant_id {
            Self::authorize_reference(
                transaction,
                authorize,
                CIRCUIT_TENANT_CONTENT_TYPE,
                "tenant_id",
                id,
            )
            .await?;
        }
        if let Some(id) = circuit.termination_a_id {
            Self::authorize_reference(
                transaction,
                authorize,
                CIRCUIT_TERMINATION_CONTENT_TYPE,
                "termination_a_id",
                id,
            )
            .await?;
        }
        if let Some(id) = circuit.termination_z_id {
            Self::authorize_reference(
                transaction,
                authorize,
                CIRCUIT_TERMINATION_CONTENT_TYPE,
                "termination_z_id",
                id,
            )
            .await?;
        }
        Ok(())
    }

    /// The `Read` decisions of the references an update actually changes. An
    /// unchanged reference keeps its row and needs no new read right; a removed
    /// optional reference attaches nothing.
    async fn authorize_changed_references(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        original: &CircuitRecord,
        candidate: &CircuitRecord,
    ) -> Result<(), AppError> {
        if candidate.provider_id != original.provider_id {
            Self::authorize_reference(
                transaction,
                authorize,
                PROVIDER_CONTENT_TYPE,
                "provider_id",
                candidate.provider_id,
            )
            .await?;
        }
        if candidate.type_id != original.type_id {
            Self::authorize_reference(
                transaction,
                authorize,
                CIRCUIT_TYPE_CONTENT_TYPE,
                "type_id",
                candidate.type_id,
            )
            .await?;
        }
        match (candidate.provider_account_id, original.provider_account_id) {
            (Some(new_id), Some(old_id)) if new_id == old_id => {}
            (Some(new_id), _) => {
                Self::authorize_reference(
                    transaction,
                    authorize,
                    PROVIDER_ACCOUNT_CONTENT_TYPE,
                    "provider_account_id",
                    new_id,
                )
                .await?;
            }
            (None, _) => {}
        }
        match (candidate.tenant_id, original.tenant_id) {
            (Some(new_id), Some(old_id)) if new_id == old_id => {}
            (Some(new_id), _) => {
                Self::authorize_reference(
                    transaction,
                    authorize,
                    CIRCUIT_TENANT_CONTENT_TYPE,
                    "tenant_id",
                    new_id,
                )
                .await?;
            }
            (None, _) => {}
        }
        if candidate.termination_a_id != original.termination_a_id {
            if let Some(id) = candidate.termination_a_id {
                Self::authorize_reference(
                    transaction,
                    authorize,
                    CIRCUIT_TERMINATION_CONTENT_TYPE,
                    "termination_a_id",
                    id,
                )
                .await?;
            }
        }
        if candidate.termination_z_id != original.termination_z_id {
            if let Some(id) = candidate.termination_z_id {
                Self::authorize_reference(
                    transaction,
                    authorize,
                    CIRCUIT_TERMINATION_CONTENT_TYPE,
                    "termination_z_id",
                    id,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Authorize one reference row for `Read` on its persisted identity, locked
    /// `FOR SHARE` first so authority is decided on the row that will actually be
    /// referenced. The canonical content-type registry names the table and the
    /// declared facet keys, so the reference reaches the evaluator as its closed
    /// projection; a missing row is the same validation refusal for every
    /// reference, including the pointers the schema does not protect with a FK.
    async fn authorize_reference(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &'static str,
        field: &str,
        id: Uuid,
    ) -> Result<(), AppError> {
        let definition = Self::definition_of(token, "Circuit reference")?;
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
            AppError::Internal("Circuit reference has no inventory policy".into())
        })?;
        let mut attributes = serde_json::Map::new();
        attributes.insert("object_type".to_string(), serde_json::json!(token));
        for key in declared {
            let value = row.get(*key).ok_or_else(|| {
                AppError::Internal(format!(
                    "Circuit reference projection omits declared key {key}"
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

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for which values the request actually changes.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<CircuitRecord>, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            circuit_row_columns!(),
            " FROM circuits_circuit c WHERE c.id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock circuit: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds rather than what the payload asked for.
    async fn stored_row(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<CircuitRecord, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            circuit_row_columns!(),
            " FROM circuits_circuit c WHERE c.id = $1"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to reload circuit: {}", e)))?
        .ok_or_else(|| AppError::NotFound("Circuit not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Insert the scalar payload row. Only the payload's columns and the
    /// `NOT NULL` column without a schema default (`custom_field_data`) are
    /// named: tags, the owner and the import metadata keep the defaults of their
    /// own owners. `status`, `description` and `comments` are `NOT NULL` without
    /// a schema default, so an omitted value is stored as the route resolves it.
    async fn insert_row(
        connection: &mut PgConnection,
        circuit: &NewCircuit,
    ) -> Result<(), sqlx::Error> {
        let status = circuit
            .status
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or("active");
        let description = circuit.description.clone().unwrap_or_default();
        let comments = circuit.comments.clone().unwrap_or_default();
        sqlx::query(
            r#"
            INSERT INTO circuits_circuit (
                id, custom_field_data, cid, status, provider_id, type_id,
                tenant_id, provider_account_id, termination_a_id, termination_z_id,
                install_date, termination_date, commit_rate, description, comments,
                distance, distance_unit
            )
            VALUES (
                $1, '{}'::jsonb, $2, $3, $4, $5,
                $6, $7, $8, $9,
                $10, $11, $12, $13, $14,
                $15, $16
            )
            "#,
        )
        .bind(circuit.id)
        .bind(&circuit.cid)
        .bind(status)
        .bind(circuit.provider_id)
        .bind(circuit.type_id)
        .bind(circuit.tenant_id)
        .bind(circuit.provider_account_id)
        .bind(circuit.termination_a_id)
        .bind(circuit.termination_z_id)
        .bind(circuit.install_date)
        .bind(circuit.termination_date)
        .bind(circuit.commit_rate)
        .bind(&description)
        .bind(&comments)
        .bind(circuit.distance)
        .bind(circuit.distance_unit.as_deref())
        .execute(connection)
        .await
        .map(|_| ())
    }

    /// The row one update payload describes, resolved against the locked
    /// preimage: an omitted column keeps its stored value, which is also why an
    /// explicit `null` on these plain options cannot clear an optional column
    /// today.
    fn candidate(original: &CircuitRecord, changes: &UpdateCircuit) -> CircuitRecord {
        CircuitRecord {
            id: original.id,
            cid: changes.cid.clone().unwrap_or_else(|| original.cid.clone()),
            status: changes
                .status
                .clone()
                .unwrap_or_else(|| original.status.clone()),
            provider_id: changes.provider_id.unwrap_or(original.provider_id),
            type_id: changes.type_id.unwrap_or(original.type_id),
            tenant_id: if changes.tenant_id.is_some() {
                changes.tenant_id
            } else {
                original.tenant_id
            },
            provider_account_id: if changes.provider_account_id.is_some() {
                changes.provider_account_id
            } else {
                original.provider_account_id
            },
            termination_a_id: if changes.termination_a_id.is_some() {
                changes.termination_a_id
            } else {
                original.termination_a_id
            },
            termination_z_id: if changes.termination_z_id.is_some() {
                changes.termination_z_id
            } else {
                original.termination_z_id
            },
            install_date: if changes.install_date.is_some() {
                changes.install_date
            } else {
                original.install_date
            },
            termination_date: if changes.termination_date.is_some() {
                changes.termination_date
            } else {
                original.termination_date
            },
            commit_rate: if changes.commit_rate.is_some() {
                changes.commit_rate
            } else {
                original.commit_rate
            },
            description: changes
                .description
                .clone()
                .unwrap_or_else(|| original.description.clone()),
            comments: changes
                .comments
                .clone()
                .unwrap_or_else(|| original.comments.clone()),
            distance: if changes.distance.is_some() {
                changes.distance
            } else {
                original.distance
            },
            distance_unit: if changes.distance_unit.is_some() {
                changes.distance_unit.clone()
            } else {
                original.distance_unit.clone()
            },
            custom_field_data: original.custom_field_data.clone(),
        }
    }

    /// The caller's row predicate as a correlated `EXISTS` over the same
    /// `circuits_circuit` row under the canonical `t` alias, so the shared
    /// visibility columns render unchanged while the candidate query keeps its
    /// own `c` alias.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        builder.push("EXISTS (SELECT 1 FROM circuits_circuit t WHERE t.id = c.id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::definition()?),
        );
        builder.push(")");
        Ok(())
    }

    /// One hydrated label under its referenced class's own scope. A reference the
    /// caller may not read contributes `NULL` while its structural FK id and the
    /// circuit row stay visible; the alias is also the only expression search and
    /// ordering see. A referenced row that no longer exists is covered by the
    /// same `EXISTS`: the row keeps rendering with no label.
    fn push_label(
        builder: &mut QueryBuilder<Postgres>,
        token: &'static str,
        table: &str,
        foreign_key: &str,
        joined_alias: &str,
        label_alias: &str,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let Some(predicate) = visibility else {
            builder.push(joined_alias);
            builder.push(".name::text AS ");
            builder.push(label_alias);
            return Ok(());
        };
        let definition = Self::definition_of(token, "Circuit label")?;
        builder.push("CASE WHEN EXISTS (SELECT 1 FROM ");
        builder.push(table);
        builder.push(" t WHERE t.id = c.");
        builder.push(foreign_key);
        builder.push(" AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(") THEN ");
        builder.push(joined_alias);
        builder.push(".name::text ELSE NULL END AS ");
        builder.push(label_alias);
        Ok(())
    }

    /// The one hydrated-candidate projection: row columns, the three scoped
    /// label aliases, the joins they read, and every non-search filter plus the
    /// caller's row predicate. The page, its total and an empty page are all
    /// built from this same filtered set.
    fn push_candidates(
        builder: &mut QueryBuilder<Postgres>,
        params: &CircuitListParams<'_>,
    ) -> Result<(), AppError> {
        builder.push("SELECT ");
        builder.push(circuit_row_columns!());
        builder.push(", ");
        Self::push_label(
            builder,
            PROVIDER_CONTENT_TYPE,
            "circuits_provider",
            "provider_id",
            "p",
            "provider_name",
            params.labels.provider,
        )?;
        builder.push(", ");
        Self::push_label(
            builder,
            CIRCUIT_TYPE_CONTENT_TYPE,
            "circuits_circuittype",
            "type_id",
            "ct",
            "type_name",
            params.labels.circuit_type,
        )?;
        builder.push(", ");
        Self::push_label(
            builder,
            CIRCUIT_TENANT_CONTENT_TYPE,
            "tenancy_tenant",
            "tenant_id",
            "tt",
            "tenant_name",
            params.labels.tenant,
        )?;
        builder.push(
            r#"
            FROM circuits_circuit c
            LEFT JOIN circuits_provider p ON p.id = c.provider_id
            LEFT JOIN circuits_circuittype ct ON ct.id = c.type_id
            LEFT JOIN tenancy_tenant tt ON tt.id = c.tenant_id
            "#,
        );
        let mut where_state = WhereState::new();
        push_uuid_in(
            builder,
            &mut where_state,
            "c.provider_id",
            &params.provider_ids,
        );
        push_uuid_in(builder, &mut where_state, "c.tenant_id", &params.tenant_ids);
        push_uuid_in(builder, &mut where_state, "c.type_id", &params.type_ids);
        push_string_in(builder, &mut where_state, "c.status", &params.status);
        if let Some(predicate) = params.visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    /// The free-text search runs over the projected row and label aliases only,
    /// so it can neither match nor disclose a reference the caller cannot read.
    /// Dates, the commit rate and the distance keep matching through the
    /// projection's text cast, exactly as before.
    fn push_search(builder: &mut QueryBuilder<Postgres>, search: Option<&str>) {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "q.cid",
                "q.status",
                "q.install_date",
                "q.termination_date",
                "q.commit_rate",
                "q.description",
                "q.comments",
                "q.distance",
                "q.distance_unit",
                "q.provider_name",
                "q.type_name",
                "q.tenant_name",
            ],
            search,
        );
    }

    async fn count_filtered(&self, params: &CircuitListParams<'_>) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM (");
        Self::push_candidates(&mut builder, params)?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count circuits: {}", e)))
    }

    fn parse_row(row: &PgRow) -> Result<CircuitRecord, AppError> {
        Ok(CircuitRecord {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read circuit id: {}", e)))?,
            cid: row
                .try_get("cid")
                .map_err(|e| AppError::Database(format!("Failed to read circuit cid: {}", e)))?,
            status: row
                .try_get("status")
                .map_err(|e| AppError::Database(format!("Failed to read circuit status: {}", e)))?,
            provider_id: row.try_get("provider_id").map_err(|e| {
                AppError::Database(format!("Failed to read circuit provider_id: {}", e))
            })?,
            type_id: row.try_get("type_id").map_err(|e| {
                AppError::Database(format!("Failed to read circuit type_id: {}", e))
            })?,
            tenant_id: row.try_get::<Option<Uuid>, _>("tenant_id").map_err(|e| {
                AppError::Database(format!("Failed to read circuit tenant_id: {}", e))
            })?,
            provider_account_id: row
                .try_get::<Option<Uuid>, _>("provider_account_id")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read circuit provider_account_id: {}", e))
                })?,
            termination_a_id: row
                .try_get::<Option<Uuid>, _>("termination_a_id")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read circuit termination_a_id: {}", e))
                })?,
            termination_z_id: row
                .try_get::<Option<Uuid>, _>("termination_z_id")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read circuit termination_z_id: {}", e))
                })?,
            install_date: row
                .try_get::<Option<NaiveDate>, _>("install_date")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read circuit install_date: {}", e))
                })?,
            termination_date: row
                .try_get::<Option<NaiveDate>, _>("termination_date")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read circuit termination_date: {}", e))
                })?,
            commit_rate: row.try_get::<Option<i32>, _>("commit_rate").map_err(|e| {
                AppError::Database(format!("Failed to read circuit commit_rate: {}", e))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!("Failed to read circuit description: {}", e))
            })?,
            comments: row.try_get("comments").map_err(|e| {
                AppError::Database(format!("Failed to read circuit comments: {}", e))
            })?,
            distance: row
                .try_get::<Option<f64>, _>("distance")
                .map_err(|e| AppError::Database(format!("Failed to read circuit distance: {e}")))?,
            distance_unit: row
                .try_get::<Option<String>, _>("distance_unit")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read circuit distance_unit: {e}"))
                })?,
            custom_field_data: col(row, "custom_field_data")?,
        })
    }
}

impl CircuitRepository for SqlxCircuitRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<CircuitRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(circuit_row_columns!());
        builder.push(" FROM circuits_circuit c WHERE c.id = ");
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load circuit: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_hydrated(
        &self,
        params: CircuitListParams<'_>,
    ) -> Result<(Vec<CircuitListItem>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;
        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT q.*, COUNT(*) OVER() AS total_count FROM (");
        Self::push_candidates(&mut builder, &params)?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        push_order_by(
            &mut builder,
            CIRCUIT_COLUMNS,
            params.sort.as_ref(),
            "q.cid ASC, q.id",
        );
        if params.sort.is_some() {
            builder.push(", q.id");
        }
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);
        let rows =
            builder.build().fetch_all(&self.pool).await.map_err(|e| {
                AppError::Database(format!("Failed to list circuits hydrated: {}", e))
            })?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read circuit total_count: {}", e))
            })?,
            // The empty page must report the same filtered total, never the
            // unfiltered row count.
            None => self.count_filtered(&params).await?,
        };
        let items = rows
            .iter()
            .map(|row| {
                Ok(CircuitListItem {
                    record: Self::parse_row(row)?,
                    provider_name: col(row, "provider_name")?,
                    type_name: col(row, "type_name")?,
                    tenant_name: col(row, "tenant_name")?,
                })
            })
            .collect::<Result<Vec<CircuitListItem>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_circuit: &NewCircuit,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CircuitRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The object decision precedes every data-dependent guard, so an
        // unauthorized caller cannot probe a referenced row or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_circuit.id,
                Self::projection(),
            )
            .await?;
        // A create has no preimage, so every reference it names is newly
        // attached.
        Self::authorize_new_references(&mut transaction, authorize, new_circuit).await?;

        Self::insert_row(&mut *transaction, new_circuit)
            .await
            .map_err(classify_sqlx_error_owned)?;
        // The insert and its FK/trigger waits can outlive the first decisions;
        // replay the stored identity and the attached references before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_circuit.id,
                Self::projection(),
            )
            .await?;
        Self::authorize_new_references(&mut transaction, authorize, new_circuit).await?;
        let stored = Self::stored_row(&mut *transaction, new_circuit.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateCircuit,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<CircuitRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *transaction, id).await? else {
            return Ok(None);
        };
        let candidate = Self::candidate(&original, changes);
        // The object decision is taken on the locked row before the write, so an
        // unauthorized caller can never observe stored state through a conflict
        // or a data error.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        Self::authorize_changed_references(&mut transaction, authorize, &original, &candidate)
            .await?;

        // The payload edits only the columns it owns. Tags, the owner, the
        // custom-field document and the import metadata belong to other owners
        // and are never reset here.
        let result = sqlx::query(
            r#"
            UPDATE circuits_circuit
            SET cid = $2, status = $3, provider_id = $4, type_id = $5,
                tenant_id = $6, provider_account_id = $7, termination_a_id = $8,
                termination_z_id = $9, install_date = $10, termination_date = $11,
                commit_rate = $12, description = $13, comments = $14,
                distance = $15, distance_unit = $16
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&candidate.cid)
        .bind(&candidate.status)
        .bind(candidate.provider_id)
        .bind(candidate.type_id)
        .bind(candidate.tenant_id)
        .bind(candidate.provider_account_id)
        .bind(candidate.termination_a_id)
        .bind(candidate.termination_z_id)
        .bind(candidate.install_date)
        .bind(candidate.termination_date)
        .bind(candidate.commit_rate)
        .bind(&candidate.description)
        .bind(&candidate.comments)
        .bind(candidate.distance)
        .bind(candidate.distance_unit.as_deref())
        .execute(&mut *transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Circuit not found".to_string()));
        }

        // Replay immediately before commit; the update may have waited on a
        // trigger or row lock.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        Self::authorize_changed_references(&mut transaction, authorize, &original, &candidate)
            .await?;
        let stored = Self::stored_row(&mut *transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn bulk_create(
        &self,
        items: &[NewCircuit],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkCircuitResult, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // A deferred unique/foreign-key violation would otherwise surface at the
        // final commit and roll back valid items too, so this batch checks its
        // constraints per item, exactly like every partial-success bulk insert.
        super::super::bulk_insert::prepare(&mut transaction).await?;

        // Every concrete candidate and every reference it attaches is decided
        // before the first insert. A refusal is a request error and the whole
        // batch is rolled back: a partially authorized batch would let an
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
            Self::authorize_new_references(&mut transaction, authorize, item).await?;
        }

        let created = super::super::bulk_insert::execute_in_transaction_with_savepoint(
            &mut transaction,
            items,
            |savepoint, item| {
                Box::pin(async move {
                    match SqlxCircuitRepository::insert_row(&mut **savepoint, item).await {
                        Ok(()) => SqlxCircuitRepository::stored_row(&mut **savepoint, item.id)
                            .await
                            .map_err(|error| error.to_string()),
                        Err(error) => Err(format!(
                            "Failed to insert circuit '{}': {}",
                            item.cid, error
                        )),
                    }
                })
            },
        )
        .await?;

        // Only the ids that actually persisted are replayed; a candidate rejected
        // by its own savepoint inserted nothing and is not re-authorized.
        for row in &created.created {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    row.id,
                    Self::projection(),
                )
                .await?;
            if let Some(item) = items.iter().find(|item| item.id == row.id) {
                Self::authorize_new_references(&mut transaction, authorize, item).await?;
            }
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk circuit insert: {}", e))
        })?;

        Ok(BulkCircuitResult {
            created: created.created,
            errors: created.errors,
        })
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        // Delete authority is decided on the requested identity even when the
        // row is absent, so an unauthorized caller gets the same refusal either
        // way, while an authorized request keeps the existing zero-row 204.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        // The shared guard holds the circuit-group graph and refuses a member
        // deletion, then retires the row's custom-field consumers and reports an
        // inbound `NO ACTION`/`RESTRICT` reference. The termination pointers and
        // `circuits_circuittermination.circuit_id` carry no foreign key, so a
        // circuit delete leaves those rows in place: the legacy orphan gap is
        // preserved, not detached, cascaded or cleaned up here.
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "circuits_circuit",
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
