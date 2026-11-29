//! Circuit termination repository — CRUD over `circuits_circuittermination`.
//!
//! Runtime sqlx only (`sqlx::query` + `.bind`) so the crate type-checks and the
//! contract verifies via `cargo check` without a database.
//!
//! `circuits.circuittermination` is a registered coarse public content type: its
//! closed projection is the `object_type` discriminator, the registry declares no
//! additional attribute keys, and the row addresses itself plus its required
//! `circuit_id` parent. The row predicate is therefore the row id. The parent is
//! not a hydrated label on this surface: a circuit the caller may not read
//! contributes no label while the structural `circuit_id` stays visible, exactly
//! as the circuit collection already treats its own required references.
//!
//! `circuit_id` carries no foreign key, so the schema does not protect a
//! termination from a missing or unreadable parent. The writer therefore decides
//! the required parent's existence and `Read` right itself, `FOR SHARE` on the
//! persisted circuit row, and only for a create or an update that actually
//! changes the parent — an unchanged reference attaches nothing and needs no new
//! read right. `UNIQUE (circuit_id, term_side)` stays the database contract: the
//! writer does not pre-check it, so a conflict is the classified `409`.
//!
//! Every mutation is decided by the canonical [`InventoryMutationAuthorizer`]
//! inside the write transaction, and the returned record is read back from the
//! database inside that transaction, so the response is the stored row rather
//! than an echo of the payload. The write transaction takes the canonical
//! membership → hardware-graph → field-catalog order every native Inventory
//! writer shares, because the circuit graph writers reference these rows
//! `FOR SHARE` and the shared delete guard participates in the same graph.
//!
//! The payload owns `term_side`, `circuit_id`, `xconnect_id`, `pp_info`,
//! `port_speed`, `upstream_speed`, `mark_connected` and `description` only:
//! `tags`, the stored `custom_field_data`, `external_id`/`piping_synced_at`, the
//! cable and termination columns keep their own owners and are never rewritten
//! here. `Circuit.termination_a_id`/`termination_z_id` are unconstrained
//! pointers, so a termination delete still leaves them in place: that dangling
//! pointer gap is preserved, not cleaned up, cascaded or repaired by this
//! writer.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::super::{ListColumn, SortSpec, push_order_by, push_string_in, push_uuid_in};
use super::super::object_ref_resolver::object_ref_visibility_columns;
use super::super::visibility_sql::push_visibility_expr;
use super::circuit_repository::CIRCUIT_CONTENT_TYPE;
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::CircuitTermination;
use crate::inventory::domain::content_type;
use crate::shared::list_query::{WhereState, push_search_ilike};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

/// The canonical content type of a circuit termination row.
pub const CIRCUIT_TERMINATION_CONTENT_TYPE: &str = "circuits.circuittermination";

/// The explicit target content types a circuit termination may attach to.
pub const ALLOWED_CIRCUIT_TERMINATION_TARGET_TYPES: &[&str] = &[
    "dcim.site",
    "dcim.location",
    "dcim.region",
    "dcim.sitegroup",
    "circuits.providernetwork",
];

/// Validate `term_side` and the optional explicit `(termination_type, termination_id)` target pair.
///
/// Rejects half-specified targets (type without id or id without type) and unknown target types
/// so ambiguous or untyped terminations cannot be saved.
pub fn validate_circuit_termination_target(
    term_side: &str,
    termination_type: Option<&str>,
    termination_id: Option<Uuid>,
) -> Result<Option<(&'static str, Uuid)>, AppError> {
    let side = term_side.trim();
    if side != "A" && side != "Z" {
        return Err(AppError::Validation(
            "term_side must be 'A' or 'Z'".to_string(),
        ));
    }
    let normalized_type = termination_type.map(str::trim).filter(|s| !s.is_empty());
    match (normalized_type, termination_id) {
        (None, None) => Ok(None),
        (Some(_), None) => Err(AppError::Validation(
            "termination_id is required when termination_type is set".to_string(),
        )),
        (None, Some(_)) => Err(AppError::Validation(
            "termination_type is required when termination_id is set".to_string(),
        )),
        (Some(raw_type), Some(target_id)) => {
            let canonical = ALLOWED_CIRCUIT_TERMINATION_TARGET_TYPES
                .iter()
                .copied()
                .find(|allowed| *allowed == raw_type)
                .ok_or_else(|| {
                    AppError::Validation(format!(
                        "Unsupported termination_type '{raw_type}'; allowed: {}",
                        ALLOWED_CIRCUIT_TERMINATION_TARGET_TYPES.join(", ")
                    ))
                })?;
            Ok(Some((canonical, target_id)))
        }
    }
}

/// Map the validated explicit termination target to the five denormalized scope columns
/// `(_site_id, _location_id, _region_id, _site_group_id, _provider_network_id)`.
fn denormalized_target_ids(
    target: Option<(&str, Uuid)>,
) -> (
    Option<Uuid>,
    Option<Uuid>,
    Option<Uuid>,
    Option<Uuid>,
    Option<Uuid>,
) {
    match target {
        Some(("dcim.site", id)) => (Some(id), None, None, None, None),
        Some(("dcim.location", id)) => (None, Some(id), None, None, None),
        Some(("dcim.region", id)) => (None, None, Some(id), None, None),
        Some(("dcim.sitegroup", id)) => (None, None, None, Some(id), None),
        Some(("circuits.providernetwork", id)) => (None, None, None, None, Some(id)),
        _ => (None, None, None, None, None),
    }
}

const CIRCUIT_TERMINATION_TABLE: &str = "circuits_circuittermination";

pub const CIRCUIT_TERMINATION_COLUMNS: &[ListColumn] = &[
    ListColumn::enum_filter(
        "term_side",
        "q.term_side",
        "q.term_side",
        "inventory.circuitTerminations.columns.termSide",
    ),
    ListColumn::fk_filter(
        "circuit_id",
        "q.circuit_id",
        "circuit_id",
        "q.circuit_id",
        "circuits",
        "inventory.circuitTerminations.columns.circuit",
    ),
    ListColumn::sortable(
        "xconnect_id",
        "q.xconnect_id",
        "inventory.circuitTerminations.columns.xconnect",
    ),
    ListColumn::sortable(
        "pp_info",
        "q.pp_info",
        "inventory.circuitTerminations.columns.ppInfo",
    ),
    ListColumn::sortable(
        "port_speed",
        "q.port_speed",
        "inventory.circuitTerminations.columns.portSpeed",
    ),
    ListColumn::sortable(
        "upstream_speed",
        "q.upstream_speed",
        "inventory.circuitTerminations.columns.upstreamSpeed",
    ),
    ListColumn::enum_filter(
        "mark_connected",
        "q.mark_connected",
        "q.mark_connected::text",
        "inventory.circuitTerminations.columns.markConnected",
    ),
    ListColumn::sortable(
        "description",
        "q.description",
        "inventory.circuitTerminations.columns.description",
    ),
];

/// Selection, paging, filtering and ordering for the termination collection,
/// plus the caller's typed Inventory row predicate.
///
/// The page, its total and an empty page are all built from this one filtered
/// set: a hidden row is absent from the items and from the count, and an offset
/// past the last row still reports the visible total.
pub struct CircuitTerminationListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub term_side: Vec<String>,
    pub circuit_id: Vec<Uuid>,
    pub mark_connected: Vec<String>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    pub visibility: Option<&'a VisibilityPredicate>,
}

/// Input for creating a new `circuits_circuittermination` row.
///
/// Every column the payload owns is concrete: the route resolves an omitted
/// optional JSON field to the same stored value the endpoint already writes
/// (`''` for the two text columns, `false` for the flag, `null` for the two
/// speeds).
#[derive(Debug, Clone)]
pub struct NewCircuitTermination {
    pub id: Uuid,
    pub term_side: String,
    pub circuit_id: Uuid,
    pub termination_type: Option<String>,
    pub termination_id: Option<Uuid>,
    pub xconnect_id: String,
    pub pp_info: String,
    pub port_speed: Option<i32>,
    pub upstream_speed: Option<i32>,
    pub mark_connected: bool,
    pub description: String,
}

/// The payload columns one `PUT` replaces on an existing row.
///
/// `PUT` keeps its existing full-replace contract: all payload columns are
/// written, and a JSON field the request omits resolves to the same default the
/// endpoint already stored.
#[derive(Debug, Clone)]
pub struct UpdateCircuitTermination {
    pub term_side: String,
    pub circuit_id: Uuid,
    pub termination_type: Option<String>,
    pub termination_id: Option<Uuid>,
    pub xconnect_id: String,
    pub pp_info: String,
    pub port_speed: Option<i32>,
    pub upstream_speed: Option<i32>,
    pub mark_connected: bool,
    pub description: String,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait CircuitTerminationRepository: Send + Sync {
    /// The one termination read. `visibility` is the caller's typed Inventory
    /// row predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<CircuitTermination>, AppError>;
    /// The filtered candidate set of one termination page. The caller's row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list_page(
        &self,
        params: CircuitTerminationListParams<'_>,
    ) -> Result<(Vec<CircuitTermination>, i64), AppError>;
    async fn create(
        &self,
        new_termination: &NewCircuitTermination,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CircuitTermination, AppError>;
    /// Replace the payload's own columns on the locked row after the `Update`
    /// decision and, only for a newly attached parent, its `Read` decision.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateCircuitTermination,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<CircuitTermination>, AppError>;
    /// Delete the requested identity after the `Delete` decision and the shared
    /// guard. A missing row keeps this endpoint's existing `404`.
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxCircuitTerminationRepository {
    pool: PgPool,
}

// The row projection shared by the list page and the detail read. The stored
// custom-field document is read so the response carries the caller-scoped
// masked view; no read statement rewrites it. `port_speed`/`upstream_speed` are
// plain `integer` columns and decode directly, so no numeric cast is needed.
macro_rules! termination_row_columns {
    () => {
        r#"
    ct.id, ct.term_side, ct.circuit_id,
    (SELECT app_label || '.' || model FROM inventory_content_type WHERE id = ct.termination_type_id) AS termination_type,
    ct.termination_id,
    ct.xconnect_id, ct.pp_info,
    ct.port_speed, ct.upstream_speed, ct.mark_connected, ct.description,
    ct.custom_field_data
"#
    };
}

impl SqlxCircuitTerminationRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(CIRCUIT_TERMINATION_CONTENT_TYPE).ok_or_else(|| {
            AppError::Internal("Circuit termination content type is not registered".into())
        })
    }

    fn definition_of(
        token: &'static str,
        what: &str,
    ) -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(token)
            .ok_or_else(|| AppError::Internal(format!("{what} content type is not registered")))
    }

    /// The exact policy projection: `circuits.circuittermination` is a registered
    /// coarse public type, so its closed projection is the `object_type`
    /// discriminator and the registry declares no additional attribute keys. The
    /// create, the locked original, the stored result and every replay project
    /// identically.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": CIRCUIT_TERMINATION_CONTENT_TYPE })
    }

    /// The one canonical termination write transaction.
    ///
    /// Isolation and the shared membership/hardware-graph/field-catalog locks
    /// match every other native Inventory writer. The hardware-graph lock is not
    /// conditional on a trigger on this table: the circuit writers reference a
    /// termination `FOR SHARE` while they hold that graph, and the shared delete
    /// guard participates in it too, so a termination mutation has to serialize
    /// with the same graph mutations rather than with its own table only.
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

    /// Authorize the required parent circuit for `Read` on its persisted
    /// identity, locked `FOR SHARE` first so authority is decided on the row that
    /// will actually be referenced. The column carries no foreign key, so a
    /// missing parent is this writer's own validation refusal for every caller
    /// that has already passed the object decision.
    async fn authorize_parent_circuit(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        circuit_id: Uuid,
    ) -> Result<(), AppError> {
        let definition = Self::definition_of(CIRCUIT_CONTENT_TYPE, "Circuit parent")?;
        let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
        query
            .push(definition.table)
            .push(" t WHERE t.id = ")
            .push_bind(circuit_id)
            .push(" FOR SHARE");
        let row: Option<serde_json::Value> = query
            .build_query_scalar()
            .fetch_optional(&mut **transaction)
            .await?;
        let row =
            row.ok_or_else(|| AppError::Validation("circuit_id does not exist".to_string()))?;
        let declared = content_type::inventory_type_attribute_keys(CIRCUIT_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("Circuit parent has no inventory policy".into()))?;
        let mut attributes = serde_json::Map::new();
        attributes.insert(
            "object_type".to_string(),
            serde_json::json!(CIRCUIT_CONTENT_TYPE),
        );
        for key in declared {
            let value = row.get(*key).ok_or_else(|| {
                AppError::Internal(format!(
                    "Circuit parent projection omits declared key {key}"
                ))
            })?;
            attributes.insert((*key).to_string(), value.clone());
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Read,
                circuit_id,
                serde_json::Value::Object(attributes),
            )
            .await
    }

    async fn resolve_content_type_id(
        connection: &mut PgConnection,
        token: &str,
    ) -> Result<Uuid, AppError> {
        let (app_label, model) = token.split_once('.').ok_or_else(|| {
            AppError::Validation(format!("Invalid termination_type '{token}'"))
        })?;
        let id: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM inventory_content_type WHERE app_label = $1 AND model = $2",
        )
        .bind(app_label)
        .bind(model)
        .fetch_optional(connection)
        .await?;
        id.ok_or_else(|| {
            AppError::Internal(format!(
                "Content type '{token}' is missing from inventory_content_type"
            ))
        })
    }

    /// Authorize an explicit termination target (`dcim.site`, `dcim.location`,
    /// `dcim.region`, `dcim.sitegroup`, or `circuits.providernetwork`) for `Read`
    /// on its persisted row (`FOR SHARE`), returning its `inventory_content_type.id`.
    async fn authorize_termination_target(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &'static str,
        target_id: Uuid,
    ) -> Result<Uuid, AppError> {
        let definition = Self::definition_of(token, "Circuit termination target")?;
        let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
        query
            .push(definition.table)
            .push(" t WHERE t.id = ")
            .push_bind(target_id)
            .push(" FOR SHARE");
        let row: Option<serde_json::Value> = query
            .build_query_scalar()
            .fetch_optional(&mut **transaction)
            .await?;
        let row = row.ok_or_else(|| {
            AppError::Validation(format!("termination_id does not exist for {token}"))
        })?;
        let declared = content_type::inventory_type_attribute_keys(token).ok_or_else(|| {
            AppError::Internal(format!(
                "Circuit termination target '{token}' has no inventory policy"
            ))
        })?;
        let mut attributes = serde_json::Map::new();
        attributes.insert("object_type".to_string(), serde_json::json!(token));
        for key in declared {
            let value = row.get(*key).ok_or_else(|| {
                AppError::Internal(format!(
                    "Circuit termination target '{token}' projection omits declared key {key}"
                ))
            })?;
            attributes.insert((*key).to_string(), value.clone());
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Read,
                target_id,
                serde_json::Value::Object(attributes),
            )
            .await?;
        Self::resolve_content_type_id(&mut **transaction, token).await
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for which values the request actually changes.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<CircuitTermination>, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            termination_row_columns!(),
            " FROM circuits_circuittermination ct WHERE ct.id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock circuit termination: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds rather than what the payload asked for.
    async fn stored_row(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<CircuitTermination, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            termination_row_columns!(),
            " FROM circuits_circuittermination ct WHERE ct.id = $1"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to reload circuit termination: {}", e)))?
        .ok_or_else(|| AppError::NotFound("Circuit termination not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Insert the payload row. Only the payload's columns and the `NOT NULL`
    /// column without a schema default (`custom_field_data`) are named: tags,
    /// the import watermark, the cable and the generic termination columns keep
    /// the defaults of their own owners.
    async fn insert_row(
        connection: &mut PgConnection,
        termination: &NewCircuitTermination,
        termination_type_id: Option<Uuid>,
        target: Option<(&str, Uuid)>,
    ) -> Result<(), sqlx::Error> {
        let (site_id, location_id, region_id, site_group_id, provider_network_id) =
            denormalized_target_ids(target);
        sqlx::query(
            r#"
            INSERT INTO circuits_circuittermination (
                id, custom_field_data, term_side, circuit_id,
                termination_type_id, termination_id,
                _site_id, _location_id, _region_id, _site_group_id, _provider_network_id,
                xconnect_id, pp_info,
                port_speed, upstream_speed, mark_connected, description
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
            "#,
        )
        .bind(termination.id)
        .bind(&termination.term_side)
        .bind(termination.circuit_id)
        .bind(termination_type_id)
        .bind(target.map(|(_, id)| id))
        .bind(site_id)
        .bind(location_id)
        .bind(region_id)
        .bind(site_group_id)
        .bind(provider_network_id)
        .bind(&termination.xconnect_id)
        .bind(&termination.pp_info)
        .bind(termination.port_speed)
        .bind(termination.upstream_speed)
        .bind(termination.mark_connected)
        .bind(&termination.description)
        .execute(connection)
        .await
        .map(|_| ())
    }

    /// The caller's row predicate as a correlated `EXISTS` over the same
    /// `circuits_circuittermination` row under the canonical `t` alias, so the
    /// shared visibility columns render unchanged while the candidate query keeps
    /// its own `ct` alias.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        builder.push("EXISTS (SELECT 1 FROM circuits_circuittermination t WHERE t.id = ct.id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::definition()?),
        );
        builder.push(")");
        Ok(())
    }

    /// The one candidate projection: row columns, every non-search filter and
    /// the caller's row predicate. The page, its total and an empty page are all
    /// built from this same filtered set.
    fn push_candidates(
        builder: &mut QueryBuilder<Postgres>,
        params: &CircuitTerminationListParams<'_>,
    ) -> Result<(), AppError> {
        builder.push("SELECT ");
        builder.push(termination_row_columns!());
        builder.push(" FROM circuits_circuittermination ct");
        let mut where_state = WhereState::new();
        push_string_in(builder, &mut where_state, "ct.term_side", &params.term_side);
        push_uuid_in(
            builder,
            &mut where_state,
            "ct.circuit_id",
            &params.circuit_id,
        );
        push_string_in(
            builder,
            &mut where_state,
            "ct.mark_connected::text",
            &params.mark_connected,
        );
        if let Some(predicate) = params.visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    /// The free-text search runs over the projected row aliases only, so it can
    /// neither match nor disclose anything the response does not already carry.
    /// The two speeds keep matching through the projection's text cast, exactly
    /// as before.
    fn push_search(builder: &mut QueryBuilder<Postgres>, search: Option<&str>) {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "q.term_side",
                "q.xconnect_id",
                "q.pp_info",
                "q.port_speed",
                "q.upstream_speed",
                "q.description",
            ],
            search,
        );
    }

    async fn count_filtered(
        &self,
        params: &CircuitTerminationListParams<'_>,
    ) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM (");
        Self::push_candidates(&mut builder, params)?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| {
                AppError::Database(format!(
                    "Failed to count circuits_circuittermination: {}",
                    e
                ))
            })
    }

    fn parse_row(row: &PgRow) -> Result<CircuitTermination, AppError> {
        Ok(CircuitTermination {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuittermination id: {}",
                    e
                ))
            })?,
            term_side: row.try_get("term_side").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuittermination term_side: {}",
                    e
                ))
            })?,
            circuit_id: row.try_get("circuit_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuittermination circuit_id: {}",
                    e
                ))
            })?,
            termination_type: row.try_get("termination_type").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuittermination termination_type: {}",
                    e
                ))
            })?,
            termination_id: row.try_get("termination_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuittermination termination_id: {}",
                    e
                ))
            })?,
            xconnect_id: row.try_get("xconnect_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuittermination xconnect_id: {}",
                    e
                ))
            })?,
            pp_info: row.try_get("pp_info").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuittermination pp_info: {}",
                    e
                ))
            })?,
            port_speed: row.try_get("port_speed").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuittermination port_speed: {}",
                    e
                ))
            })?,
            upstream_speed: row.try_get("upstream_speed").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuittermination upstream_speed: {}",
                    e
                ))
            })?,
            mark_connected: row.try_get("mark_connected").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuittermination mark_connected: {}",
                    e
                ))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuittermination description: {}",
                    e
                ))
            })?,
            custom_fields: col(row, "custom_field_data")?,
        })
    }
}

impl CircuitTerminationRepository for SqlxCircuitTerminationRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<CircuitTermination>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(termination_row_columns!());
        builder.push(" FROM circuits_circuittermination ct WHERE ct.id = ");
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
                AppError::Database(format!("Failed to load circuit termination: {}", e))
            })?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_page(
        &self,
        params: CircuitTerminationListParams<'_>,
    ) -> Result<(Vec<CircuitTermination>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;
        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT q.*, COUNT(*) OVER() AS total_count FROM (");
        Self::push_candidates(&mut builder, &params)?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        push_order_by(
            &mut builder,
            CIRCUIT_TERMINATION_COLUMNS,
            params.sort.as_ref(),
            "q.term_side ASC, q.id",
        );
        if params.sort.is_some() {
            builder.push(", q.id");
        }
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);
        let rows = builder.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!("Failed to list circuits_circuittermination: {}", e))
        })?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_circuittermination total_count: {}",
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
            .collect::<Result<Vec<CircuitTermination>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_termination: &NewCircuitTermination,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CircuitTermination, AppError> {
        let target = validate_circuit_termination_target(
            &new_termination.term_side,
            new_termination.termination_type.as_deref(),
            new_termination.termination_id,
        )?;
        let mut transaction = self.begin_mutation().await?;
        // The object decision precedes every data-dependent guard, so an
        // unauthorized caller cannot probe the parent row, a conflict or any
        // stored state.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_termination.id,
                Self::projection(),
            )
            .await?;
        // A create has no preimage, so the required parent and any explicit
        // termination target are newly attached.
        Self::authorize_parent_circuit(&mut transaction, authorize, new_termination.circuit_id)
            .await?;
        let termination_type_id = match target {
            Some((token, target_id)) => Some(
                Self::authorize_termination_target(&mut transaction, authorize, token, target_id)
                    .await?,
            ),
            None => None,
        };

        Self::insert_row(&mut *transaction, new_termination, termination_type_id, target)
            .await
            .map_err(classify_sqlx_error_owned)?;
        // The insert and its unique-index and graph waits can outlive the first
        // decisions; replay the stored identity and the attached refs before
        // commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_termination.id,
                Self::projection(),
            )
            .await?;
        Self::authorize_parent_circuit(&mut transaction, authorize, new_termination.circuit_id)
            .await?;
        if let Some((token, target_id)) = target {
            Self::authorize_termination_target(&mut transaction, authorize, token, target_id)
                .await?;
        }
        let stored = Self::stored_row(&mut *transaction, new_termination.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateCircuitTermination,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<CircuitTermination>, AppError> {
        let target = validate_circuit_termination_target(
            &changes.term_side,
            changes.termination_type.as_deref(),
            changes.termination_id,
        )?;
        let mut transaction = self.begin_mutation().await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row before the write, so an
        // unauthorized caller can never observe stored state through a conflict
        // or a data error.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        // Only a parent or termination target the payload actually changes is
        // newly attached; an unchanged reference keeps its row and needs no new
        // read right.
        if changes.circuit_id != original.circuit_id {
            Self::authorize_parent_circuit(&mut transaction, authorize, changes.circuit_id).await?;
        }
        let target_changed = target.map(|(t, tid)| (t.to_string(), tid))
            != original
                .termination_type
                .as_ref()
                .zip(original.termination_id)
                .map(|(t, tid)| (t.clone(), tid));
        let termination_type_id = match target {
            Some((token, target_id)) if target_changed => Some(
                Self::authorize_termination_target(&mut transaction, authorize, token, target_id)
                    .await?,
            ),
            Some((token, _)) => Some(Self::resolve_content_type_id(&mut *transaction, token).await?),
            None => None,
        };
        let (site_id, location_id, region_id, site_group_id, provider_network_id) =
            denormalized_target_ids(target);

        // The payload replaces its own columns. Tags, the custom-field
        // document and the import metadata belong to other owners and are never
        // reset here.
        let result = sqlx::query(
            r#"
            UPDATE circuits_circuittermination
            SET term_side = $2, circuit_id = $3,
                termination_type_id = $4, termination_id = $5,
                _site_id = $6, _location_id = $7, _region_id = $8,
                _site_group_id = $9, _provider_network_id = $10,
                xconnect_id = $11, pp_info = $12,
                port_speed = $13, upstream_speed = $14, mark_connected = $15,
                description = $16
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&changes.term_side)
        .bind(changes.circuit_id)
        .bind(termination_type_id)
        .bind(target.map(|(_, tid)| tid))
        .bind(site_id)
        .bind(location_id)
        .bind(region_id)
        .bind(site_group_id)
        .bind(provider_network_id)
        .bind(&changes.xconnect_id)
        .bind(&changes.pp_info)
        .bind(changes.port_speed)
        .bind(changes.upstream_speed)
        .bind(changes.mark_connected)
        .bind(&changes.description)
        .execute(&mut *transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound(
                "Circuit termination not found".to_string(),
            ));
        }

        // Replay immediately before commit; the update may have waited on a row
        // lock or the unique index.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        if changes.circuit_id != original.circuit_id {
            Self::authorize_parent_circuit(&mut transaction, authorize, changes.circuit_id).await?;
        }
        if target_changed {
            if let Some((token, target_id)) = target {
                Self::authorize_termination_target(&mut transaction, authorize, token, target_id)
                    .await?;
            }
        }
        let stored = Self::stored_row(&mut *transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        // Delete authority is decided on the requested identity even when the
        // row is absent, so an unauthorized caller gets the same refusal either
        // way.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        // The shared guard retires the row's custom-field consumers and reports
        // an inbound `NO ACTION`/`RESTRICT` reference. `Circuit.termination_a_id`
        // and `termination_z_id` are unconstrained pointers with no foreign key,
        // and no schema object references this table, so the guard's own
        // zero-row result is this endpoint's existing `404`.
        let deleted = super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            CIRCUIT_TERMINATION_TABLE,
            id,
        )
        .await?;
        if deleted == 0 {
            return Err(AppError::NotFound(
                "Circuit termination not found".to_string(),
            ));
        }
        // The guard scans referencing rows after the first decision; re-authorize
        // the same identity before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_none_or_allowed_explicit_target_pairs() {
        let id = Uuid::now_v7();
        assert_eq!(
            validate_circuit_termination_target("A", None, None).expect("empty target ok"),
            None
        );
        for token in ALLOWED_CIRCUIT_TERMINATION_TARGET_TYPES {
            let parsed = validate_circuit_termination_target("Z", Some(token), Some(id))
                .expect("allowed target ok");
            assert_eq!(parsed, Some((*token, id)));
        }
    }

    #[test]
    fn rejects_ambiguous_or_half_specified_or_unknown_targets() {
        let id = Uuid::now_v7();
        assert!(validate_circuit_termination_target("A", Some("dcim.site"), None).is_err());
        assert!(validate_circuit_termination_target("A", None, Some(id)).is_err());
        assert!(validate_circuit_termination_target("A", Some("dcim.device"), Some(id)).is_err());
        assert!(validate_circuit_termination_target("X", None, None).is_err());
    }

    #[test]
    fn maps_denormalized_columns_exclusively_per_target_type() {
        let id = Uuid::now_v7();
        assert_eq!(
            denormalized_target_ids(Some(("dcim.site", id))),
            (Some(id), None, None, None, None)
        );
        assert_eq!(
            denormalized_target_ids(Some(("dcim.location", id))),
            (None, Some(id), None, None, None)
        );
        assert_eq!(
            denormalized_target_ids(Some(("dcim.region", id))),
            (None, None, Some(id), None, None)
        );
        assert_eq!(
            denormalized_target_ids(Some(("dcim.sitegroup", id))),
            (None, None, None, Some(id), None)
        );
        assert_eq!(
            denormalized_target_ids(Some(("circuits.providernetwork", id))),
            (None, None, None, None, Some(id))
        );
        assert_eq!(denormalized_target_ids(None), (None, None, None, None, None));
    }
}
