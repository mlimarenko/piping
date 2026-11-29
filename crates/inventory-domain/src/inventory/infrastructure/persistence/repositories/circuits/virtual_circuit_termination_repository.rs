//! Virtual circuit termination repository — CRUD over
//! `circuits_virtualcircuittermination`.
//!
//! `circuits.virtualcircuittermination` is a registered coarse public content
//! type: its closed projection is the `object_type` discriminator, the registry
//! declares no additional attribute keys, and the row addresses itself. The
//! caller's typed Inventory row predicate therefore selects the row, and the page,
//! its total and an empty offset are all built from that one filtered candidate
//! set inside the same `REPEATABLE READ READ ONLY` transaction.
//!
//! The row hydrates two names: the parent virtual circuit's `cid` and the
//! interface's `name`. Neither is inherited from the termination row's own right:
//! each is decided on the referenced class's own read predicate, so a reference
//! the caller may not read contributes `NULL` while its structural id stays
//! visible. An interface belongs to a Device, and a Device is also a connection
//! target, so the interface label additionally requires the canonical Device
//! `Read × Inventory` predicate ANDed with the `Read × CONNECTION_TARGET` ceiling
//! the host lists apply — but only when the interface actually has a host. An
//! interface with no `device_id` needs no synthetic host: its own class read is
//! the whole label decision.
//!
//! Search runs over the projected row and label aliases only, so a reference the
//! caller cannot read can neither be matched nor disclosed. Ordering stays on the
//! structural, non-sensitive columns.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Transaction};
use uuid::Uuid;

use super::super::object_ref_resolver::object_ref_visibility_columns;
use super::super::visibility_sql::push_visibility_expr;
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::current_reference_read;
use crate::inventory::domain::circuits::virtual_circuit_termination::{
    VirtualCircuitTermination, validate_role,
};
use crate::inventory::domain::content_type;
use crate::inventory::domain::native::dataflow::{DataflowEndpoint, EndpointType};
use crate::secrets::application::{
    ApplySecretFieldIntentInput, INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE, SecretFieldIntentService,
};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_string_in,
    push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a virtual-circuit-termination row.
pub const VIRTUAL_CIRCUIT_TERMINATION_CONTENT_TYPE: &str = "circuits.virtualcircuittermination";

/// The parent class whose `cid` the row label hydrates.
pub const VIRTUAL_CIRCUIT_PARENT_CONTENT_TYPE: &str = "circuits.virtualcircuit";

/// The interface class whose `name` the row label hydrates.
pub const INTERFACE_CONTENT_TYPE: &str = "dcim.interface";

/// The interface's host class. A Device is also a connection target, so its label
/// decision is the combined typed Inventory predicate plus the connection-target
/// ceiling, exactly as the host lists compile it.
pub const INTERFACE_HOST_CONTENT_TYPE: &str = "dcim.device";

const TERMINATION_TABLE: &str = "circuits_virtualcircuittermination";

/// Ordering stays on the structural, non-sensitive columns; no label is
/// sortable, so a hidden or visible reference name can never become an ordering
/// oracle. The expressions address the projected candidate alias `q`.
pub const VIRTUAL_CIRCUIT_TERMINATION_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "virtual_circuit_id",
        "q.virtual_circuit_id",
        "inventory.resources.fields.virtualCircuit",
    ),
    ListColumn::sortable(
        "interface_id",
        "q.interface_id",
        "inventory.resources.fields.interface",
    ),
    ListColumn::sortable("role", "q.role", "inventory.resources.fields.role"),
    ListColumn::sortable(
        "description",
        "q.description",
        "inventory.resources.fields.description",
    ),
    ListColumn::sortable("created", "q.created", "inventory.resources.fields.created"),
    ListColumn::sortable(
        "last_updated",
        "q.last_updated",
        "inventory.resources.fields.last_updated",
    ),
];

/// The separate read scopes of one virtual-circuit-termination request.
///
/// No scope is inherited from the termination rows: the row predicate decides
/// which terminations exist for the caller, each label is decided on the
/// referenced class's own predicate, and `interface_host` is the interface's
/// Device scope. A missing grant for a class stays the constant `Never` (label
/// withheld), which is why every field is `Option<&VisibilityPredicate>` and
/// `None` means "every row of that class passes".
#[derive(Debug, Clone, Copy, Default)]
pub struct VirtualCircuitTerminationReadScope<'a> {
    /// The termination row predicate; a hidden row is absent from the page, the
    /// total and the detail.
    pub visibility: Option<&'a VisibilityPredicate>,
    /// The parent virtual circuit label scope.
    pub virtual_circuit: Option<&'a VisibilityPredicate>,
    /// The interface class label scope (`dcim.interface`).
    pub interface: Option<&'a VisibilityPredicate>,
    /// The interface's host scope: Device `Read × Inventory` combined with the
    /// `Read × CONNECTION_TARGET` ceiling. Applied only to an interface that
    /// points at a device.
    pub interface_host: Option<&'a VisibilityPredicate>,
}

/// Selection, paging, filtering and ordering for the termination collection, plus
/// the caller's separate read scopes.
pub struct VirtualCircuitTerminationListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub virtual_circuit_id: Vec<Uuid>,
    pub interface_id: Vec<Uuid>,
    pub role: Vec<String>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    pub scope: VirtualCircuitTerminationReadScope<'a>,
}

#[derive(Debug, Default)]
pub struct VirtualCircuitTerminationChanges {
    pub virtual_circuit_id: Option<Uuid>,
    pub interface_id: Option<Uuid>,
    pub role: Option<String>,
    pub description: Option<String>,
    pub tags: Option<Vec<String>>,
}

impl VirtualCircuitTerminationChanges {
    pub fn validate(&self) -> Result<(), AppError> {
        validate_role(self.role.as_deref().unwrap_or("peer"))?;
        if let Some(description) = &self.description {
            if description.chars().count() > 200 {
                return Err(AppError::Validation(
                    "description must be at most 200 characters".into(),
                ));
            }
        }
        Ok(())
    }
}

/// The stored-document custom-field merge of one update payload.
pub struct MergedVirtualCircuitTerminationCustomFields {
    /// The sanitized non-secret map the row persists; stored keys the payload
    /// does not name are already carried over.
    pub custom_fields: Value,
    /// The validated secret intents, keyed to the entity and applied in the
    /// same transaction.
    pub secret_intents: Vec<ApplySecretFieldIntentInput>,
}

/// The canonical custom-field owner, borrowed by the termination writer for the
/// one stored-document merge an update needs.
///
/// The merge depends on the row's stored document, so it runs inside the write
/// transaction after the locked preimage and the `Update` decision: an
/// unauthorized caller can never reach a validation error that reflects stored
/// state. Validation, required-field completeness, defaults, explicit clears and
/// secret routing stay with the custom-field service; this trait only names the
/// capability the writer borrows.
pub trait VirtualCircuitTerminationCustomFieldMerge: Send + Sync {
    fn merge<'a>(
        &'a self,
        id: Uuid,
        stored: &'a Value,
        incoming: Value,
    ) -> BoxFuture<'a, Result<MergedVirtualCircuitTerminationCustomFields, AppError>>;
}

#[derive(Clone)]
pub struct SqlxVirtualCircuitTerminationRepository {
    pool: PgPool,
}

impl SqlxVirtualCircuitTerminationRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn definition_of(
        token: &'static str,
        what: &str,
    ) -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(token)
            .ok_or_else(|| AppError::Internal(format!("{what} content type is not registered")))
    }

    /// The row predicate as a correlated `EXISTS` over the same termination row
    /// under the canonical `t` alias, so the shared visibility columns render
    /// unchanged while the candidate query keeps its own `vct` alias.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        let definition =
            Self::definition_of(VIRTUAL_CIRCUIT_TERMINATION_CONTENT_TYPE, "Termination")?;
        builder.push("EXISTS (SELECT 1 FROM ");
        builder.push(TERMINATION_TABLE);
        builder.push(" t WHERE t.id = vct.id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(")");
        Ok(())
    }

    /// The parent virtual circuit label under that class's own scope. A reference
    /// the caller may not read contributes `NULL` while the structural
    /// `virtual_circuit_id` and the termination row stay visible.
    fn push_virtual_circuit_label(
        builder: &mut QueryBuilder<Postgres>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let Some(predicate) = visibility else {
            builder.push("vc.cid::text AS virtual_circuit_name");
            return Ok(());
        };
        let definition =
            Self::definition_of(VIRTUAL_CIRCUIT_PARENT_CONTENT_TYPE, "Virtual circuit")?;
        builder.push("CASE WHEN EXISTS (SELECT 1 FROM ");
        builder.push(definition.table);
        builder.push(" t WHERE t.id = vct.virtual_circuit_id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(") THEN vc.cid::text ELSE NULL END AS virtual_circuit_name");
        Ok(())
    }

    /// The interface label under the interface class's own scope AND, when the
    /// interface points at a Device, that host's combined Inventory and
    /// connection-target scope. An interface with no `device_id` carries no host,
    /// so its own class read is the whole decision — no synthetic host gate is
    /// invented for it.
    fn push_interface_label(
        builder: &mut QueryBuilder<Postgres>,
        class_visibility: Option<&VisibilityPredicate>,
        host_visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        if class_visibility.is_none() && host_visibility.is_none() {
            builder.push("i.name::text AS interface_name");
            return Ok(());
        }
        builder.push("CASE WHEN ");
        let mut joined = false;
        if let Some(predicate) = class_visibility {
            let definition = Self::definition_of(INTERFACE_CONTENT_TYPE, "Interface")?;
            builder.push("EXISTS (SELECT 1 FROM ");
            builder.push(definition.table);
            builder.push(" t WHERE t.id = vct.interface_id AND ");
            push_visibility_expr(
                builder,
                predicate,
                &object_ref_visibility_columns(definition),
            );
            builder.push(")");
            joined = true;
        }
        // A host scope that admits every Device row (`None`) omits the host leg
        // entirely, so a device-attached interface then needs only its own class
        // read.
        if let Some(predicate) = host_visibility {
            if joined {
                builder.push(" AND ");
            }
            let definition = Self::definition_of(INTERFACE_HOST_CONTENT_TYPE, "Device")?;
            builder.push("(i.device_id IS NULL OR EXISTS (SELECT 1 FROM ");
            builder.push(definition.table);
            builder.push(" t WHERE t.id = i.device_id AND ");
            push_visibility_expr(
                builder,
                predicate,
                &object_ref_visibility_columns(definition),
            );
            builder.push("))");
        }
        builder.push(" THEN i.name::text ELSE NULL END AS interface_name");
        Ok(())
    }

    /// The one read projection: the row columns, the two scoped label aliases and
    /// the joins they read. The list page, its total, the detail and the
    /// post-mutation read-back all use it.
    fn push_select(
        builder: &mut QueryBuilder<Postgres>,
        scope: &VirtualCircuitTerminationReadScope<'_>,
    ) -> Result<(), AppError> {
        builder.push(
            "SELECT vct.id, vct.virtual_circuit_id, vct.interface_id, vct.role, \
             vct.description, vct.tags, vct.custom_field_data AS custom_fields, \
             vct.created, vct.last_updated, ",
        );
        Self::push_virtual_circuit_label(builder, scope.virtual_circuit)?;
        builder.push(", ");
        Self::push_interface_label(builder, scope.interface, scope.interface_host)?;
        builder.push(
            " FROM circuits_virtualcircuittermination vct \
             JOIN circuits_virtualcircuit vc ON vc.id = vct.virtual_circuit_id \
             JOIN dcim_interface i ON i.id = vct.interface_id",
        );
        Ok(())
    }

    /// The one candidate projection: the read projection plus every non-search
    /// filter and the caller's row predicate. The page, its total and an empty
    /// offset are all built from this same filtered set.
    fn push_candidates(
        builder: &mut QueryBuilder<Postgres>,
        params: &VirtualCircuitTerminationListParams<'_>,
    ) -> Result<(), AppError> {
        Self::push_select(builder, &params.scope)?;
        let mut state = WhereState::new();
        push_uuid_in(
            builder,
            &mut state,
            "vct.virtual_circuit_id",
            &params.virtual_circuit_id,
        );
        push_uuid_in(
            builder,
            &mut state,
            "vct.interface_id",
            &params.interface_id,
        );
        push_string_in(builder, &mut state, "vct.role", &params.role);
        if let Some(predicate) = params.scope.visibility {
            state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    /// The free-text search runs over the projected row and label aliases only, so
    /// it can neither match nor disclose a reference the caller cannot read.
    fn push_search(builder: &mut QueryBuilder<Postgres>, search: Option<&str>) {
        let mut state = WhereState::new();
        push_search_ilike(
            builder,
            &mut state,
            &[
                "q.virtual_circuit_name",
                "q.interface_name",
                "q.role",
                "q.description",
            ],
            search,
        );
    }

    async fn count_filtered(
        &self,
        connection: &mut PgConnection,
        params: &VirtualCircuitTerminationListParams<'_>,
    ) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM (");
        Self::push_candidates(&mut builder, params)?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&mut *connection)
            .await
            .map_err(classify_sqlx_error_owned)
    }

    /// The current label decisions of one stored termination on the writer's own
    /// connection, taken after the final replay.
    ///
    /// The route's preflight label scopes are resolved before the transaction and
    /// can be stale: authority revoked while the writer waited on its locks must
    /// withhold a label, while the mutation itself stays allowed. Each label is a
    /// current `Read` of its own class — the parent virtual circuit, the interface
    /// and, only for a device-attached interface, that Device's Inventory `Read`
    /// plus its `Read × CONNECTION_TARGET` ceiling. Only a refusal withholds a
    /// label and an absent row is an absent label; other failures propagate.
    async fn stored_labels(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        row: &VirtualCircuitTermination,
    ) -> Result<(Option<String>, Option<String>), AppError> {
        let virtual_circuit_name = current_reference_read(
            transaction.as_mut(),
            authorize,
            VIRTUAL_CIRCUIT_PARENT_CONTENT_TYPE,
            row.virtual_circuit_id,
        )
        .await?
        .and_then(|reference| reference["cid"].as_str().map(str::to_owned));
        let Some(interface) = current_reference_read(
            transaction.as_mut(),
            authorize,
            INTERFACE_CONTENT_TYPE,
            row.interface_id,
        )
        .await?
        else {
            return Ok((virtual_circuit_name, None));
        };
        if let Some(device_id) = interface["device_id"]
            .as_str()
            .and_then(|raw| Uuid::parse_str(raw).ok())
        {
            if current_reference_read(
                transaction.as_mut(),
                authorize,
                INTERFACE_HOST_CONTENT_TYPE,
                device_id,
            )
            .await?
            .is_none()
            {
                return Ok((virtual_circuit_name, None));
            }
            match authorize
                .authorize_connection_target(
                    transaction.as_mut(),
                    Action::Read,
                    DataflowEndpoint {
                        object_type: EndpointType::Device,
                        object_id: device_id,
                    },
                )
                .await
            {
                Ok(()) => {}
                Err(AppError::Forbidden(_)) => return Ok((virtual_circuit_name, None)),
                Err(error) => return Err(error),
            }
        }
        Ok((
            virtual_circuit_name,
            interface["name"].as_str().map(str::to_owned),
        ))
    }

    /// The post-mutation read-back: the stored row read on the writer's own
    /// transaction plus the current label decisions above. No preflight scope is
    /// restated and no row predicate is claimed — the mutation decision is the
    /// writer's authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualCircuitTermination, AppError> {
        let mut row = sqlx::query_as::<_, VirtualCircuitTermination>(
            "SELECT vct.id, vct.virtual_circuit_id, NULL::text AS virtual_circuit_name, \
             vct.interface_id, NULL::text AS interface_name, vct.role, vct.description, \
             vct.tags, vct.custom_field_data AS custom_fields, vct.created, vct.last_updated \
             FROM circuits_virtualcircuittermination vct WHERE vct.id = $1",
        )
        .bind(id)
        .fetch_one(&mut **transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        let (virtual_circuit_name, interface_name) =
            Self::stored_labels(transaction, authorize, &row).await?;
        row.virtual_circuit_name = virtual_circuit_name;
        row.interface_name = interface_name;
        Ok(row)
    }

    /// The exact policy projection: `circuits.virtualcircuittermination` is a
    /// registered coarse public type, so its closed projection is the
    /// `object_type` discriminator and the registry declares no additional
    /// attribute keys. The candidate, the locked original, the stored result and
    /// every replay project identically; the mutation adapter refuses a
    /// projection that omits a declared key, so a future typed key cannot be
    /// silently dropped here.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": VIRTUAL_CIRCUIT_TERMINATION_CONTENT_TYPE })
    }

    /// The one canonical termination write transaction: READ COMMITTED and the
    /// shared membership → hardware-graph → field-catalog lock order every native
    /// Inventory writer takes, before the owner advisory and the row.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// Authorize one persisted reference row for `Read` on its own identity,
    /// locked `FOR SHARE` first so authority is decided on the row that will
    /// actually be referenced. The canonical registry names the table and the
    /// declared attribute keys, so the row reaches the evaluator as its closed
    /// projection — never the full stored row.
    async fn authorize_reference(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &'static str,
        field: &str,
        id: Uuid,
    ) -> Result<Value, AppError> {
        let definition = Self::definition_of(token, "Virtual circuit termination reference")?;
        let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
        query
            .push(definition.table)
            .push(" t WHERE t.id = ")
            .push_bind(id)
            .push(" FOR SHARE");
        let row: Option<Value> = query
            .build_query_scalar()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(classify_sqlx_error_owned)?;
        let row = row.ok_or_else(|| AppError::Validation(format!("{field} does not exist")))?;
        let declared = content_type::inventory_type_attribute_keys(token).ok_or_else(|| {
            AppError::Internal(
                "Virtual circuit termination reference has no inventory policy".into(),
            )
        })?;
        let mut attributes = serde_json::Map::new();
        attributes.insert("object_type".to_string(), serde_json::json!(token));
        for key in declared {
            let value = row.get(*key).ok_or_else(|| {
                AppError::Internal(format!(
                    "Virtual circuit termination reference projection omits declared key {key}"
                ))
            })?;
            attributes.insert((*key).to_string(), value.clone());
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Read,
                id,
                Value::Object(attributes),
            )
            .await?;
        Ok(row)
    }

    /// Authorize one interface reference: the interface class's own `Read` on the
    /// persisted row, then the existing virtual/LAG/bridge constraint, and — only
    /// when the interface really carries a Device — that host's canonical
    /// `Read × Inventory` and `Read × CONNECTION_TARGET` decisions. An interface
    /// with no `device_id` needs no synthetic host.
    async fn authorize_interface(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        id: Uuid,
    ) -> Result<(), AppError> {
        let row = Self::authorize_reference(
            transaction,
            authorize,
            INTERFACE_CONTENT_TYPE,
            "interface_id",
            id,
        )
        .await?;
        if !matches!(row["type"].as_str(), Some("virtual" | "lag" | "bridge")) {
            return Err(AppError::Validation(
                "interface_id must reference a DCIM virtual, LAG or bridge interface".into(),
            ));
        }
        let Some(device_id) = row["device_id"]
            .as_str()
            .and_then(|raw| Uuid::parse_str(raw).ok())
        else {
            return Ok(());
        };
        Self::authorize_reference(
            transaction,
            authorize,
            INTERFACE_HOST_CONTENT_TYPE,
            "interface device",
            device_id,
        )
        .await?;
        authorize
            .authorize_connection_target(
                transaction.as_mut(),
                Action::Read,
                DataflowEndpoint {
                    object_type: EndpointType::Device,
                    object_id: device_id,
                },
            )
            .await
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for which references the request actually changes.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<VirtualCircuitTermination>, AppError> {
        sqlx::query_as::<_, VirtualCircuitTermination>(
            "SELECT vct.id, vct.virtual_circuit_id, NULL::text AS virtual_circuit_name, \
             vct.interface_id, NULL::text AS interface_name, vct.role, vct.description, \
             vct.tags, vct.custom_field_data AS custom_fields, vct.created, vct.last_updated \
             FROM circuits_virtualcircuittermination vct WHERE vct.id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|error| {
            AppError::Database(format!(
                "Failed to lock virtual circuit termination: {error}"
            ))
        })
    }

    /// The one termination read. `scope.visibility` is the caller's typed
    /// Inventory row predicate; a hidden row reads as missing. The two labels are
    /// projected under their own scopes.
    pub async fn get_by_id(
        &self,
        id: Uuid,
        scope: &VirtualCircuitTerminationReadScope<'_>,
    ) -> Result<Option<VirtualCircuitTermination>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_select(&mut builder, scope)?;
        builder.push(" WHERE vct.id = ").push_bind(id);
        if let Some(predicate) = scope.visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        builder
            .build_query_as()
            .fetch_optional(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)
    }

    /// The filtered candidate set of one termination page, counted and paged in
    /// the same `REPEATABLE READ READ ONLY` transaction so the items and the total
    /// describe one snapshot of the same visible set.
    pub async fn list_page(
        &self,
        params: VirtualCircuitTerminationListParams<'_>,
    ) -> Result<(Vec<VirtualCircuitTermination>, i64), AppError> {
        for role in &params.role {
            validate_role(role)?;
        }
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        let total = self.count_filtered(&mut *tx, &params).await?;
        let mut builder = QueryBuilder::<Postgres>::new("SELECT q.* FROM (");
        Self::push_candidates(&mut builder, &params)?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        push_order_by(
            &mut builder,
            VIRTUAL_CIRCUIT_TERMINATION_COLUMNS,
            params.sort.as_ref(),
            "q.virtual_circuit_id ASC, q.role ASC",
        );
        builder
            .push(", q.id ASC LIMIT ")
            .push_bind(limit)
            .push(" OFFSET ")
            .push_bind(offset);
        let items = builder
            .build_query_as()
            .fetch_all(&mut *tx)
            .await
            .map_err(classify_sqlx_error_owned)?;
        tx.commit().await.map_err(classify_sqlx_error_owned)?;
        Ok((items, total))
    }

    pub async fn create_with_secret_intents(
        &self,
        item: &VirtualCircuitTermination,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualCircuitTermination, AppError> {
        item.validate()?;
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        // The object decision precedes every reference and data-dependent guard,
        // so an unauthorized caller cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                Self::projection(),
            )
            .await?;
        // A create has no preimage: both references are newly attached.
        Self::authorize_reference(
            &mut transaction,
            authorize,
            VIRTUAL_CIRCUIT_PARENT_CONTENT_TYPE,
            "virtual_circuit_id",
            item.virtual_circuit_id,
        )
        .await?;
        Self::authorize_interface(&mut transaction, authorize, item.interface_id).await?;

        sqlx::query("INSERT INTO circuits_virtualcircuittermination (id,virtual_circuit_id,interface_id,role,description,tags,custom_field_data,created,last_updated) VALUES ($1,$2,$3,$4,$5,$6,$7,NOW(),NOW())")
            .bind(item.id).bind(item.virtual_circuit_id).bind(item.interface_id).bind(&item.role).bind(&item.description).bind(&item.tags).bind(&item.custom_fields)
            .execute(&mut *transaction).await.map_err(classify_sqlx_error_owned)?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        // The insert and its intent waits can outlive the first decisions; replay
        // the stored identity and both attached references before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                Self::projection(),
            )
            .await?;
        Self::authorize_reference(
            &mut transaction,
            authorize,
            VIRTUAL_CIRCUIT_PARENT_CONTENT_TYPE,
            "virtual_circuit_id",
            item.virtual_circuit_id,
        )
        .await?;
        Self::authorize_interface(&mut transaction, authorize, item.interface_id).await?;
        let result = Self::stored_row(&mut transaction, item.id, authorize).await?;
        transaction.commit().await?;
        Ok(result)
    }

    pub async fn update_with_secret_intents(
        &self,
        id: Uuid,
        changes: &VirtualCircuitTerminationChanges,
        custom_fields: Option<Value>,
        merge: &dyn VirtualCircuitTerminationCustomFieldMerge,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VirtualCircuitTermination>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The canonical secret-field contract takes the consumer's owner-scope
        // advisory lock before the consumer row; the intent batch lock later
        // re-enters the same transaction-scoped locks.
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .lock_field_owners_in_transaction(
                &mut transaction,
                &[(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE, id)],
            )
            .await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row before any
        // stored-state-dependent guard.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        changes.validate()?;
        let effective_parent = changes
            .virtual_circuit_id
            .unwrap_or(original.virtual_circuit_id);
        let effective_interface = changes.interface_id.unwrap_or(original.interface_id);
        // Only a reference the payload actually changes is newly attached; an
        // unchanged reference keeps its row and needs no new read right.
        if effective_parent != original.virtual_circuit_id {
            Self::authorize_reference(
                &mut transaction,
                authorize,
                VIRTUAL_CIRCUIT_PARENT_CONTENT_TYPE,
                "virtual_circuit_id",
                effective_parent,
            )
            .await?;
        }
        if effective_interface != original.interface_id {
            Self::authorize_interface(&mut transaction, authorize, effective_interface).await?;
        }

        let mut inputs = Vec::new();
        let custom_fields = if let Some(incoming) = custom_fields {
            // The merge of the payload into the locked document, with required
            // completeness, defaults, explicit clears and secret routing, stays
            // the custom-field owner's. The row lock and the field-catalog share
            // lock are already held, so no stale-base re-check is needed.
            let stored = original.custom_fields.clone();
            let merged = merge.merge(id, &stored, incoming).await?;
            inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(
                merged.secret_intents,
            )?;
            if !inputs.is_empty() {
                lock_field_intent_batch(&mut transaction, &inputs).await?;
            }
            Some(merged.custom_fields)
        } else {
            None
        };

        let changed = sqlx::query("UPDATE circuits_virtualcircuittermination SET virtual_circuit_id=COALESCE($2,virtual_circuit_id), interface_id=COALESCE($3,interface_id), role=COALESCE($4,role), description=COALESCE($5,description), tags=COALESCE($6,tags), custom_field_data=COALESCE($7,custom_field_data), last_updated=NOW() WHERE id=$1")
            .bind(id).bind(changes.virtual_circuit_id).bind(changes.interface_id).bind(&changes.role).bind(&changes.description).bind(&changes.tags).bind(custom_fields)
            .execute(&mut *transaction).await.map_err(classify_sqlx_error_owned)?;
        if changed.rows_affected() == 0 {
            return Err(AppError::NotFound(
                "Virtual circuit termination not found".into(),
            ));
        }
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;

        // Replay immediately before commit; the write may have waited on a row
        // lock, a trigger or the unique index.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        if effective_parent != original.virtual_circuit_id {
            Self::authorize_reference(
                &mut transaction,
                authorize,
                VIRTUAL_CIRCUIT_PARENT_CONTENT_TYPE,
                "virtual_circuit_id",
                effective_parent,
            )
            .await?;
        }
        if effective_interface != original.interface_id {
            Self::authorize_interface(&mut transaction, authorize, effective_interface).await?;
        }
        let result = Self::stored_row(&mut transaction, id, authorize).await?;
        transaction.commit().await?;
        Ok(Some(result))
    }

    pub async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        // Delete authority is decided on the requested identity inside the write
        // transaction, before the shared guard scans the graph.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        if super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            TERMINATION_TABLE,
            id,
        )
        .await?
            == 0
        {
            return Err(AppError::NotFound(
                "Virtual circuit termination not found".into(),
            ));
        }
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
