use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use super::super::object_ref_resolver::object_ref_visibility_columns;
use super::super::visibility_sql::push_visibility_expr;
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::circuits::circuit_group_assignment::{
    CircuitGroupAssignment, normalize_priority, validate_member_type,
};
use crate::inventory::domain::{
    content_type,
    object_ref::{ObjectRef, ObjectRefInput},
};
use crate::inventory::infrastructure::persistence::repositories::content_type_lookup::lookup_content_type_id_tx;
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

pub const CIRCUIT_GROUP_ASSIGNMENT_CONTENT_TYPE: &str = "circuits.circuitgroupassignment";
const CIRCUIT_GROUP_CONTENT_TYPE: &str = "circuits.circuitgroup";
const MEMBER_CIRCUIT_CONTENT_TYPE: &str = "circuits.circuit";
const MEMBER_VIRTUAL_CIRCUIT_CONTENT_TYPE: &str = "circuits.virtualcircuit";

pub const CIRCUIT_GROUP_ASSIGNMENT_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "group_id",
        "q.group_name",
        "group_id",
        "a.group_id",
        "circuit-groups",
        "inventory.resources.fields.circuitGroup",
    ),
    ListColumn::sortable(
        "member_id",
        "q.member_id",
        "inventory.resources.fields.member",
    ),
    ListColumn::enum_filter(
        "member_type",
        "q.member_type",
        "ct.app_label || '.' || ct.model",
        "inventory.resources.fields.memberType",
    ),
    ListColumn::enum_filter(
        "priority",
        "q.priority",
        "a.priority",
        "inventory.resources.fields.priority",
    ),
];
#[derive(Debug, Default)]
pub struct CircuitGroupAssignmentChanges {
    pub group_id: Option<Uuid>,
    pub member: Option<ObjectRefInput>,
    pub priority: Option<Option<String>>,
    pub tags: Option<Vec<String>>,
}
#[derive(Debug, Default)]
pub struct CircuitGroupAssignmentFilter {
    pub group_id: Vec<Uuid>,
    pub member_id: Vec<Uuid>,
    pub member_type: Vec<String>,
    pub priority: Vec<String>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
}

/// The separate read scopes of one assignment read. The assignment rows are
/// decided by `visibility`; each hydrated label is decided on its referenced
/// class's own predicate, so a grant for assignments never renders a group or
/// member name the caller cannot read. A missing grant for a class stays the
/// constant `Never` (that label is withheld).
#[derive(Debug, Clone, Copy, Default)]
pub struct CircuitGroupAssignmentReadScope<'a> {
    /// The assignment row predicate; a hidden row is absent from page and total.
    pub visibility: Option<&'a VisibilityPredicate>,
    /// The owning circuit-group label.
    pub group: Option<&'a VisibilityPredicate>,
    /// The physical-circuit member label.
    pub circuit: Option<&'a VisibilityPredicate>,
    /// The virtual-circuit member label.
    pub virtual_circuit: Option<&'a VisibilityPredicate>,
}

/// Selection, paging, filtering and ordering for the assignment collection, plus
/// the caller's row predicate and the separate predicates of the labels it
/// hydrates.
pub struct CircuitGroupAssignmentListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub filter: CircuitGroupAssignmentFilter,
    pub read: CircuitGroupAssignmentReadScope<'a>,
}

/// Structural writers and target deletion take this before any entity/catalogue
/// row locks. SQL triggers apply the same lock to non-native structural writers.
pub(crate) async fn lock_graph(tx: &mut Transaction<'_, Postgres>) -> Result<(), AppError> {
    super::super::dcim::hardware_graph::lock_hardware_graph(tx).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('circuits-group-assignments',0))")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn reject_member_deletion(
    tx: &mut Transaction<'_, Postgres>,
    table: &str,
    id: Uuid,
) -> Result<(), AppError> {
    use crate::errors::app_error::{
        DeleteBlockedDetails, DeleteBlockedExample, DeleteBlockedGroup,
    };
    let model = match table {
        "circuits_circuit" => "circuit",
        "circuits_virtualcircuit" => "virtualcircuit",
        _ => return Ok(()),
    };
    let rows: Vec<(Uuid,String,i64)> = sqlx::query_as("SELECT a.id,g.name,COUNT(*) OVER() FROM circuits_circuitgroupassignment a JOIN circuits_circuitgroup g ON g.id=a.group_id JOIN inventory_content_type ct ON ct.id=a.member_type_id WHERE a.member_id=$1 AND ct.app_label='circuits' AND ct.model=$2 ORDER BY a.id LIMIT 3")
        .bind(id).bind(model).fetch_all(&mut **tx).await?;
    if let Some((_, _, count)) = rows.first() {
        return Err(AppError::DeleteBlocked(DeleteBlockedDetails {
            total_count: *count,
            blockers: vec![DeleteBlockedGroup {
                table: "circuits_circuitgroupassignment".into(),
                entity_key: Some("Circuit Group Assignments".into()),
                count: *count,
                examples: rows
                    .iter()
                    .map(|(id, label, _)| DeleteBlockedExample {
                        id: Some(*id),
                        label: label.clone(),
                    })
                    .collect(),
            }],
        }));
    }
    Ok(())
}

fn parse_row(row: &PgRow) -> Result<CircuitGroupAssignment, AppError> {
    Ok(CircuitGroupAssignment {
        id: row.try_get("id")?,
        group_id: row.try_get("group_id")?,
        group_name: row.try_get("group_name")?,
        member: ObjectRef {
            object_type: row.try_get("member_type")?,
            object_id: row.try_get("member_id")?,
            label: row.try_get("member_label")?,
        },
        priority: row.try_get("priority")?,
        tags: row.try_get("tags")?,
        custom_fields: row.try_get("custom_field_data")?,
        created: row.try_get("created")?,
        last_updated: row.try_get("last_updated")?,
        external_id: row.try_get("external_id")?,
        piping_synced_at: row.try_get("piping_synced_at")?,
    })
}

/// The candidate projection is built from the assignment alias `a`, the member
/// content type alias `ct` and the two optional member aliases `c`/`v`. A label
/// is a separate read decision of its referenced class: a reference the caller
/// may not read renders `NULL` while the structural id and the assignment row
/// stay visible, and the projected alias is the only expression search and
/// ordering see.
impl SqlxCircuitGroupAssignmentRepository {
    fn definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(CIRCUIT_GROUP_ASSIGNMENT_CONTENT_TYPE).ok_or_else(|| {
            AppError::Internal("Circuit group assignment content type is not registered".into())
        })
    }

    fn definition_of(
        token: &'static str,
        what: &str,
    ) -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(token)
            .ok_or_else(|| AppError::Internal(format!("{what} content type is not registered")))
    }

    /// The caller's row predicate as a correlated `EXISTS` over the same
    /// assignment row under the canonical `t` alias, so the shared visibility
    /// columns render unchanged while the candidate query keeps its `a` alias.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        builder
            .push("EXISTS (SELECT 1 FROM circuits_circuitgroupassignment t WHERE t.id = a.id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::definition()?),
        );
        builder.push(")");
        Ok(())
    }

    /// One scoped reference label: `NULL` unless the caller may read the
    /// referenced row under its own class predicate. A dangling reference is
    /// covered by the same `EXISTS` and keeps rendering without a label.
    fn push_scoped_label(
        builder: &mut QueryBuilder<Postgres>,
        token: &'static str,
        table: &str,
        foreign_key: &str,
        joined_alias: &str,
        column: &str,
        visibility: Option<&VisibilityPredicate>,
        what: &str,
    ) -> Result<(), AppError> {
        let Some(predicate) = visibility else {
            builder.push(joined_alias);
            builder.push(".");
            builder.push(column);
            builder.push("::text");
            return Ok(());
        };
        let definition = Self::definition_of(token, what)?;
        builder.push("CASE WHEN EXISTS (SELECT 1 FROM ");
        builder.push(table);
        builder.push(" t WHERE t.id = a.");
        builder.push(foreign_key);
        builder.push(" AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(") THEN ");
        builder.push(joined_alias);
        builder.push(".");
        builder.push(column);
        builder.push("::text ELSE NULL END");
        Ok(())
    }

    fn push_group_label(
        builder: &mut QueryBuilder<Postgres>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        Self::push_scoped_label(
            builder,
            CIRCUIT_GROUP_CONTENT_TYPE,
            "circuits_circuitgroup",
            "group_id",
            "g",
            "name",
            visibility,
            "Circuit group label",
        )?;
        builder.push(" AS group_name");
        Ok(())
    }

    fn push_member_label(
        builder: &mut QueryBuilder<Postgres>,
        circuit: Option<&VisibilityPredicate>,
        virtual_circuit: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        builder.push("CASE WHEN ct.app_label = 'circuits' AND ct.model = 'circuit' THEN ");
        Self::push_scoped_label(
            builder,
            MEMBER_CIRCUIT_CONTENT_TYPE,
            "circuits_circuit",
            "member_id",
            "c",
            "cid",
            circuit,
            "Circuit member label",
        )?;
        builder.push(" WHEN ct.app_label = 'circuits' AND ct.model = 'virtualcircuit' THEN ");
        Self::push_scoped_label(
            builder,
            MEMBER_VIRTUAL_CIRCUIT_CONTENT_TYPE,
            "circuits_virtualcircuit",
            "member_id",
            "v",
            "cid",
            virtual_circuit,
            "Virtual circuit member label",
        )?;
        builder.push(" ELSE NULL END AS member_label");
        Ok(())
    }

    /// The one candidate projection of the collection and detail reads: the
    /// stored row columns, the two scoped labels, the joins they read, every
    /// non-search filter and the caller's row predicate. The page, its total and
    /// an empty page are all built from this same filtered set.
    fn push_candidates(
        builder: &mut QueryBuilder<Postgres>,
        filter: &CircuitGroupAssignmentFilter,
        read: &CircuitGroupAssignmentReadScope<'_>,
    ) -> Result<(), AppError> {
        builder.push("SELECT a.id,a.group_id,");
        Self::push_group_label(builder, read.group)?;
        builder.push(",ct.app_label || '.' || ct.model AS member_type,a.member_id,");
        Self::push_member_label(builder, read.circuit, read.virtual_circuit)?;
        builder.push(
            ",a.priority,a.tags,a.custom_field_data,a.created,a.last_updated,\
             a.external_id,a.piping_synced_at\
             \n FROM circuits_circuitgroupassignment a \
             JOIN circuits_circuitgroup g ON g.id=a.group_id \
             JOIN inventory_content_type ct ON ct.id=a.member_type_id \
             LEFT JOIN circuits_circuit c ON ct.app_label='circuits' AND ct.model='circuit' AND c.id=a.member_id \
             LEFT JOIN circuits_virtualcircuit v ON ct.app_label='circuits' AND ct.model='virtualcircuit' AND v.id=a.member_id",
        );
        filters(builder, filter, read.visibility)
    }

    /// The free-text search runs over the projected row and label aliases only,
    /// so it can neither match nor disclose a reference the caller cannot read.
    fn push_search(builder: &mut QueryBuilder<Postgres>, search: Option<&str>) {
        let mut state = WhereState::new();
        push_search_ilike(
            builder,
            &mut state,
            &["q.group_name", "q.member_label", "q.priority"],
            search,
        );
    }
}

fn filters(
    builder: &mut QueryBuilder<Postgres>,
    filter: &CircuitGroupAssignmentFilter,
    visibility: Option<&VisibilityPredicate>,
) -> Result<(), AppError> {
    let mut state = WhereState::new();
    push_uuid_in(builder, &mut state, "a.group_id", &filter.group_id);
    push_uuid_in(builder, &mut state, "a.member_id", &filter.member_id);
    push_string_in(
        builder,
        &mut state,
        "ct.app_label || '.' || ct.model",
        &filter.member_type,
    );
    push_string_in(builder, &mut state, "a.priority", &filter.priority);
    if let Some(predicate) = visibility {
        state.and(builder);
        SqlxCircuitGroupAssignmentRepository::push_row_visibility(builder, predicate)?;
    }
    Ok(())
}

/// The seeded content-type identity of a member kind. The member row itself is
/// locked and proven to exist by the reference `Read` decision, so this only
/// resolves the registry id the tagged relationship stores.
async fn member_type_id(
    tx: &mut Transaction<'_, Postgres>,
    member: &ObjectRefInput,
) -> Result<Uuid, AppError> {
    validate_member_type(&member.object_type)?;
    let definition = content_type::by_token(&member.object_type)
        .ok_or_else(|| AppError::Validation("Member type is not registered".into()))?;
    lookup_content_type_id_tx(tx, definition.app_label, definition.model)
        .await?
        .ok_or_else(|| AppError::Validation("Member type is not seeded".into()))
}

/// The stored-document custom-field merge of one update payload.
pub struct MergedCircuitGroupAssignmentCustomFields {
    /// The sanitized non-secret map the row persists; stored keys the payload
    /// does not name are already carried over.
    pub custom_fields: Value,
    /// The validated secret intents, keyed to the entity and applied in the same
    /// transaction.
    pub secret_intents: Vec<ApplySecretFieldIntentInput>,
}

/// The canonical custom-field owner, borrowed by the assignment writer for the
/// one stored-document merge an update needs.
///
/// The merge depends on the row's stored document, so it runs inside the write
/// transaction after the locked preimage and the `Update` decision: an
/// unauthorized caller can never reach a validation error that reflects stored
/// state. Validation, required-field completeness, defaults, explicit clears,
/// unknown-key refusal and secret routing stay with the custom-field service;
/// this trait only names the capability the writer borrows.
pub trait CircuitGroupAssignmentCustomFieldMerge: Send + Sync {
    fn merge<'a>(
        &'a self,
        id: Uuid,
        stored: &'a Value,
        incoming: Value,
    ) -> BoxFuture<'a, Result<MergedCircuitGroupAssignmentCustomFields, AppError>>;
}

/// The locked preimage of one assignment row: the references a payload may
/// change and the stored custom-field document the update merge depends on.
struct LockedAssignment {
    group_id: Uuid,
    member_type: String,
    member_id: Uuid,
    custom_field_data: Value,
}

#[derive(Clone)]
pub struct SqlxCircuitGroupAssignmentRepository {
    pool: PgPool,
}
impl SqlxCircuitGroupAssignmentRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The exact policy projection: `circuits.circuitgroupassignment` is a
    /// registered coarse public type, so its closed projection is the
    /// `object_type` discriminator and the registry declares no additional
    /// attribute keys. The create candidate, the locked original, the stored
    /// result and every replay project identically.
    fn projection() -> Value {
        serde_json::json!({ "object_type": CIRCUIT_GROUP_ASSIGNMENT_CONTENT_TYPE })
    }

    /// The one canonical assignment write transaction. The shared membership
    /// (tag) authority and catalogue lock come first, then the circuit-group
    /// graph owner the membership triggers use, then the field catalog; the
    /// caller adds its consumer-scope advisory before the row it locks.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        lock_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// Lock a reference and build only its registry-declared policy attributes.
    /// Absence is handled separately for a new attachment and a response label.
    async fn reference_attributes(
        transaction: &mut Transaction<'_, Postgres>,
        token: &str,
        field: &str,
        id: Uuid,
    ) -> Result<Option<Value>, AppError> {
        let definition = content_type::by_token(token)
            .ok_or_else(|| AppError::Internal(format!("{field} type is not registered")))?;
        let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
        query
            .push(definition.table)
            .push(" t WHERE t.id = ")
            .push_bind(id)
            .push(" FOR SHARE");
        let row: Option<Value> = query
            .build_query_scalar()
            .fetch_optional(&mut **transaction)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let declared = content_type::inventory_type_attribute_keys(token)
            .ok_or_else(|| AppError::Internal(format!("{field} type has no inventory policy")))?;
        let mut attributes = serde_json::Map::new();
        attributes.insert("object_type".to_string(), serde_json::json!(token));
        for key in declared {
            let value = row.get(*key).ok_or_else(|| {
                AppError::Internal(format!("{field} projection omits declared key {key}"))
            })?;
            attributes.insert((*key).to_string(), value.clone());
        }
        Ok(Some(Value::Object(attributes)))
    }

    async fn authorize_reference(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &str,
        field: &str,
        id: Uuid,
    ) -> Result<(), AppError> {
        let attributes = Self::reference_attributes(transaction, token, field, id)
            .await?
            .ok_or_else(|| AppError::Validation(format!("{field} does not exist")))?;
        authorize
            .authorize(transaction.as_mut(), Action::Read, id, attributes)
            .await
    }

    /// An unchanged reference need not remain readable for a mutation to succeed.
    /// Its label is withheld on the current Read denial or an absent target.
    async fn reference_label_is_readable(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &str,
        field: &str,
        id: Uuid,
    ) -> Result<bool, AppError> {
        let Some(attributes) = Self::reference_attributes(transaction, token, field, id).await?
        else {
            return Ok(false);
        };
        match authorize
            .authorize(transaction.as_mut(), Action::Read, id, attributes)
            .await
        {
            Ok(()) => Ok(true),
            Err(AppError::Forbidden(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// The `Read` decisions of the references a create attaches. A create has no
    /// preimage, so both required references are newly attached.
    async fn authorize_new_references(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        group_id: Uuid,
        member: &ObjectRefInput,
    ) -> Result<(), AppError> {
        Self::authorize_reference(
            transaction,
            authorize,
            CIRCUIT_GROUP_CONTENT_TYPE,
            "group_id",
            group_id,
        )
        .await?;
        Self::authorize_reference(
            transaction,
            authorize,
            &member.object_type,
            "member",
            member.object_id,
        )
        .await
    }

    /// The `Read` decisions of only the references the payload actually changes:
    /// an unchanged reference keeps its row and needs no new read right.
    async fn authorize_changed_references(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        original: &LockedAssignment,
        effective_group_id: Uuid,
        effective_member_type: &str,
        effective_member_id: Uuid,
    ) -> Result<(), AppError> {
        if effective_group_id != original.group_id {
            Self::authorize_reference(
                transaction,
                authorize,
                CIRCUIT_GROUP_CONTENT_TYPE,
                "group_id",
                effective_group_id,
            )
            .await?;
        }
        if effective_member_type != original.member_type
            || effective_member_id != original.member_id
        {
            Self::authorize_reference(
                transaction,
                authorize,
                effective_member_type,
                "member",
                effective_member_id,
            )
            .await?;
        }
        Ok(())
    }

    /// The locked preimage the payload replaces. The locked row is the only
    /// authority for which references the request actually changes and for the
    /// stored custom-field document an update merges into.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<LockedAssignment>, AppError> {
        let row = sqlx::query(
            "SELECT a.group_id, ct.app_label || '.' || ct.model AS member_type, a.member_id, \
             a.custom_field_data \
             FROM circuits_circuitgroupassignment a \
             JOIN inventory_content_type ct ON ct.id = a.member_type_id \
             WHERE a.id = $1 FOR UPDATE OF a",
        )
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock circuit-group assignment: {e}")))?;
        row.map(|row| {
            Ok(LockedAssignment {
                group_id: row.try_get("group_id")?,
                member_type: row.try_get("member_type")?,
                member_id: row.try_get("member_id")?,
                custom_field_data: row.try_get("custom_field_data")?,
            })
        })
        .transpose()
    }

    /// One assignment under the caller's row and label scopes on a borrowed
    /// connection. `None` means the row is missing or hidden.
    async fn fetch_by_id(
        connection: &mut PgConnection,
        id: Uuid,
        read: &CircuitGroupAssignmentReadScope<'_>,
    ) -> Result<Option<CircuitGroupAssignment>, AppError> {
        let mut query = QueryBuilder::new("SELECT * FROM (");
        Self::push_candidates(&mut query, &CircuitGroupAssignmentFilter::default(), read)?;
        query.push(") q WHERE q.id = ").push_bind(id);
        let row = query
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(classify_sqlx_error_owned)?;
        row.as_ref().map(parse_row).transpose()
    }

    /// Read back the authorized mutation without requiring assignment Read.
    /// Label decisions use current authority on this same locked transaction,
    /// never the request's preflight predicates.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CircuitGroupAssignment, AppError> {
        let mut item = Self::fetch_by_id(
            transaction.as_mut(),
            id,
            &CircuitGroupAssignmentReadScope::default(),
        )
        .await?
        .ok_or_else(|| AppError::NotFound("Circuit group assignment not found".into()))?;
        if !Self::reference_label_is_readable(
            transaction,
            authorize,
            CIRCUIT_GROUP_CONTENT_TYPE,
            "group_id",
            item.group_id,
        )
        .await?
        {
            item.group_name = None;
        }
        if !Self::reference_label_is_readable(
            transaction,
            authorize,
            &item.member.object_type,
            "member",
            item.member.object_id,
        )
        .await?
        {
            item.member.label = None;
        }
        Ok(item)
    }

    /// The one assignment read. `read` carries the caller's row predicate and the
    /// separate predicates of the two labels; a hidden row reads as missing.
    pub async fn get_by_id(
        &self,
        id: Uuid,
        read: &CircuitGroupAssignmentReadScope<'_>,
    ) -> Result<Option<CircuitGroupAssignment>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::fetch_by_id(&mut connection, id, read).await
    }

    /// The filtered candidate set of one assignment page. The caller's row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set, and the free-text search cannot match a
    /// label the caller may not read.
    pub async fn list(
        &self,
        params: CircuitGroupAssignmentListParams<'_>,
    ) -> Result<(Vec<CircuitGroupAssignment>, i64), AppError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        let mut count = QueryBuilder::new("SELECT COUNT(*) FROM (");
        Self::push_candidates(&mut count, &params.filter, &params.read)?;
        count.push(") q");
        Self::push_search(&mut count, params.filter.search.as_deref());
        let total = count
            .build_query_scalar::<i64>()
            .fetch_one(&mut *tx)
            .await?;
        let mut query = QueryBuilder::new("SELECT q.* FROM (");
        Self::push_candidates(&mut query, &params.filter, &params.read)?;
        query.push(") q");
        Self::push_search(&mut query, params.filter.search.as_deref());
        push_order_by(
            &mut query,
            CIRCUIT_GROUP_ASSIGNMENT_COLUMNS,
            params.filter.sort.as_ref(),
            "q.group_name,q.member_type,q.member_id",
        );
        query
            .push(",q.id LIMIT ")
            .push_bind(i64::from(clamp_limit(params.limit)))
            .push(" OFFSET ")
            .push_bind(i64::from(clamp_offset(params.offset)));
        let rows = query.build().fetch_all(&mut *tx).await?;
        let items = rows.iter().map(parse_row).collect::<Result<Vec<_>, _>>()?;
        tx.commit().await?;
        Ok((items, total))
    }
    /// Insert one assignment, decided by the canonical authorizer on the
    /// candidate row and on both required references inside the write
    /// transaction, and apply the validated secret intents in that same
    /// transaction. Echo labels use current Read decisions on that connection.
    pub async fn create(
        &self,
        id: Uuid,
        changes: &CircuitGroupAssignmentChanges,
        custom_fields: Option<Value>,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<CircuitGroupAssignment, AppError> {
        let group = changes
            .group_id
            .ok_or_else(|| AppError::Validation("group_id is required".into()))?;
        let member = changes
            .member
            .as_ref()
            .ok_or_else(|| AppError::Validation("member is required".into()))?;
        validate_member_type(&member.object_type)?;
        let priority = normalize_priority(changes.priority.clone().flatten())?;
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        // The object decision precedes every reference and data-dependent guard,
        // so an unauthorized caller cannot probe a referenced row or a conflict.
        authorize
            .authorize(transaction.as_mut(), Action::Create, id, Self::projection())
            .await?;
        // A create has no preimage: both required references are newly attached.
        Self::authorize_new_references(&mut transaction, authorize, group, member).await?;
        let member_type = member_type_id(&mut transaction, member).await?;

        sqlx::query(
            "INSERT INTO circuits_circuitgroupassignment \
             (id,group_id,member_type_id,member_id,priority,tags,custom_field_data,created,last_updated) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,NOW(),NOW())",
        )
        .bind(id)
        .bind(group)
        .bind(member_type)
        .bind(member.object_id)
        .bind(priority)
        .bind(changes.tags.clone().unwrap_or_default())
        .bind(custom_fields.unwrap_or_else(|| serde_json::json!({})))
        .execute(&mut *transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        // The insert, its intent waits and its trigger locks can outlive the first
        // decisions; replay the stored identity and both attached references
        // before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Create, id, Self::projection())
            .await?;
        Self::authorize_new_references(&mut transaction, authorize, group, member).await?;
        let stored = Self::stored_row(&mut transaction, id, authorize).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    /// Apply the payload's own columns to the locked row. The references are
    /// decided only when the payload actually changes them, and the custom-field
    /// payload is merged against the locked stored document after the `Update`
    /// decision; an absent payload keeps the stored column untouched.
    pub async fn update(
        &self,
        id: Uuid,
        changes: &CircuitGroupAssignmentChanges,
        custom_fields: Option<Value>,
        merge: &dyn CircuitGroupAssignmentCustomFieldMerge,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<CircuitGroupAssignment>, AppError> {
        if let Some(member) = &changes.member {
            validate_member_type(&member.object_type)?;
        }
        let priority = changes
            .priority
            .clone()
            .map(normalize_priority)
            .transpose()?;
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
        // stored-state-dependent guard: the custom-field merge below depends on
        // the stored document, so an unauthorized caller must never reach its
        // validation.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        let effective_group_id = changes.group_id.unwrap_or(original.group_id);
        let (effective_member_type, effective_member_id) = match &changes.member {
            Some(member) => (member.object_type.clone(), member.object_id),
            None => (original.member_type.clone(), original.member_id),
        };
        Self::authorize_changed_references(
            &mut transaction,
            authorize,
            &original,
            effective_group_id,
            &effective_member_type,
            effective_member_id,
        )
        .await?;

        let mut inputs = Vec::new();
        let custom_fields = if let Some(incoming) = custom_fields {
            // The merge of the payload into the locked document, with required
            // completeness, defaults, explicit clears, unknown-key refusal and
            // secret routing, is the custom-field owner's. The row lock and the
            // field-catalog share lock are already held, so no stale-base
            // re-check is needed.
            let merged = merge
                .merge(id, &original.custom_field_data, incoming)
                .await?;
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
        let member_type = match &changes.member {
            Some(member) => Some(member_type_id(&mut transaction, member).await?),
            None => None,
        };
        let priority_set = priority.is_some();

        // The payload edits only the columns it owns. `external_id`,
        // `piping_synced_at`, `created` and every other owner's column are never
        // reset here.
        let result = sqlx::query(
            "UPDATE circuits_circuitgroupassignment SET \
             group_id = COALESCE($2, group_id), \
             member_type_id = COALESCE($3, member_type_id), \
             member_id = COALESCE($4, member_id), \
             priority = CASE WHEN $5 THEN $6::varchar ELSE priority END, \
             tags = COALESCE($7, tags), \
             custom_field_data = COALESCE($8, custom_field_data), \
             last_updated = NOW() \
             WHERE id = $1",
        )
        .bind(id)
        .bind(changes.group_id)
        .bind(member_type)
        .bind(changes.member.as_ref().map(|member| member.object_id))
        .bind(priority_set)
        .bind(priority.flatten())
        .bind(changes.tags.clone())
        .bind(custom_fields)
        .execute(&mut *transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound(
                "Circuit group assignment not found".into(),
            ));
        }
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;

        // Replay immediately before commit; the write may have waited on a row
        // lock, a trigger or the uniqueness index.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        Self::authorize_changed_references(
            &mut transaction,
            authorize,
            &original,
            effective_group_id,
            &effective_member_type,
            effective_member_id,
        )
        .await?;
        let stored = Self::stored_row(&mut transaction, id, authorize).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    /// Delete the requested identity after the `Delete` decision, through the
    /// shared guard that retires the row's secret consumers. The decision is
    /// taken before the missing-row lookup, so an unauthorized caller gets the
    /// same refusal whether the row exists or not, while an authorized request
    /// keeps this endpoint's existing 404 for a missing row.
    pub async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        if super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "circuits_circuitgroupassignment",
            id,
        )
        .await?
            == 0
        {
            return Err(AppError::NotFound(
                "Circuit group assignment not found".into(),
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
