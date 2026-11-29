//! One transactional persistence owner for the cooling graph and its templates.
//!
//! The six cooling classes are registered coarse public types: their closed
//! policy projection is the row identity plus the `object_type` discriminator,
//! so no typed facet column is invented here. Reads take the caller's compiled
//! row predicate into the page, the total and the detail lookup; writes take the
//! canonical object decision and the `Read` decision of the references they
//! actually attach on the transaction holding the graph and row locks.
//!
//! The table, the content type and the reference list of a request always come
//! from the closed [`CoolingKind`] selector, never from request input.

use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Transaction};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::closed_reference_projection;
use crate::inventory::domain::content_type;
use crate::inventory::domain::dcim::cooling::{
    CoolingKind, CoolingMeasurement, DIAMETER_UNITS, FLOW_RATE_UNITS,
};
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_string_in,
    push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

pub const COOLING_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "name", "inventory.resources.fields.name"),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.resources.fields.description",
    ),
];

/// The row predicate of `dcim.coolingsource`. The class is a registered coarse
/// public type with no declared attribute keys, so only the identity and the
/// discriminator are representable and every other facet is `NULL`.
const COOLING_SOURCE_VISIBILITY: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'dcim.coolingsource'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

/// The row predicate of `dcim.coolingfeed`.
const COOLING_FEED_VISIBILITY: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'dcim.coolingfeed'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

/// The row predicate of `dcim.coolingintake`.
const COOLING_INTAKE_VISIBILITY: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'dcim.coolingintake'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

/// The row predicate of `dcim.coolingoutflow`.
const COOLING_OUTFLOW_VISIBILITY: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'dcim.coolingoutflow'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

/// The row predicate of `dcim.coolingintaketemplate`.
const COOLING_INTAKE_TEMPLATE_VISIBILITY: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'dcim.coolingintaketemplate'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

/// The row predicate of `dcim.coolingoutflowtemplate`.
const COOLING_OUTFLOW_TEMPLATE_VISIBILITY: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'dcim.coolingoutflowtemplate'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

/// The one row predicate of a kind. Selected from the closed kind, never from
/// request input.
const fn visibility_columns(kind: CoolingKind) -> &'static VisibilityColumns {
    match kind {
        CoolingKind::Source => &COOLING_SOURCE_VISIBILITY,
        CoolingKind::Feed => &COOLING_FEED_VISIBILITY,
        CoolingKind::Intake => &COOLING_INTAKE_VISIBILITY,
        CoolingKind::Outflow => &COOLING_OUTFLOW_VISIBILITY,
        CoolingKind::IntakeTemplate => &COOLING_INTAKE_TEMPLATE_VISIBILITY,
        CoolingKind::OutflowTemplate => &COOLING_OUTFLOW_TEMPLATE_VISIBILITY,
    }
}

/// The closed registered-type projection of one cooling object. Every cooling
/// class declares no attribute keys, so the discriminator is the whole
/// projection and a policy facet that is not representable stays a stored
/// constraint the row can never satisfy.
fn policy_attributes(kind: CoolingKind) -> Value {
    json!({"object_type": kind.content_type()})
}

/// The references one kind attaches, as `(field, referenced content type)`.
///
/// A create reads every attached reference; an update reads only the ones the
/// payload actually changed. The owner attachment is a registered admin-owned
/// label model with no per-type Inventory policy row, so it is not an
/// authorable reference here.
const fn reference_fields(kind: CoolingKind) -> &'static [(&'static str, &'static str)] {
    match kind {
        CoolingKind::Source => &[("site_id", "dcim.site"), ("location_id", "dcim.location")],
        CoolingKind::Feed => &[
            ("cooling_source_id", "dcim.coolingsource"),
            ("rack_id", "dcim.rack"),
            ("tenant_id", "tenancy.tenant"),
        ],
        CoolingKind::Intake => &[
            ("device_id", "dcim.device"),
            ("module_id", "dcim.module"),
            ("cooling_outflow_id", "dcim.coolingoutflow"),
        ],
        CoolingKind::Outflow => &[
            ("device_id", "dcim.device"),
            ("module_id", "dcim.module"),
            ("cooling_intake_id", "dcim.coolingintake"),
        ],
        CoolingKind::IntakeTemplate => &[
            ("device_type_id", "dcim.devicetype"),
            ("module_type_id", "dcim.moduletype"),
        ],
        CoolingKind::OutflowTemplate => &[
            ("device_type_id", "dcim.devicetype"),
            ("module_type_id", "dcim.moduletype"),
            ("cooling_intake_id", "dcim.coolingintake"),
        ],
    }
}

#[derive(Default)]
pub struct CoolingFilter {
    pub references: Vec<(&'static str, Vec<Uuid>)>,
    pub status: Vec<String>,
    pub types: Vec<String>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    /// The caller's typed Inventory row predicate. The page query and the total
    /// apply it in the same `WHERE`, so a total never counts a hidden row.
    pub visibility: Option<VisibilityPredicate>,
}

#[derive(Clone)]
pub struct SqlxCoolingRepository {
    pool: PgPool,
    secret_intents: Arc<SecretFieldIntentService<SqlxSecretRepository>>,
}

impl SqlxCoolingRepository {
    pub async fn feed_count(&self, source: Uuid) -> Result<i64, AppError> {
        sqlx::query_scalar("SELECT COUNT(*) FROM dcim_coolingfeed WHERE cooling_source_id=$1")
            .bind(source)
            .fetch_one(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)
    }
    pub fn new(pool: PgPool) -> Self {
        Self {
            secret_intents: Arc::new(SecretFieldIntentService::new(Arc::new(
                SqlxSecretRepository::new(pool.clone()),
            ))),
            pool,
        }
    }

    /// The canonical cooling write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. Only the kinds that store tags and
    /// custom-field values take the field- and tag-catalog locks.
    async fn begin_mutation(
        &self,
        kind: CoolingKind,
    ) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        if kind.has_custom_fields() {
            crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
            super::super::extras::tag_repository::lock_tag_catalog_for_usage(&mut transaction)
                .await?;
        }
        Ok(transaction)
    }

    /// One row under the caller's row scope. `visibility` is the typed Inventory
    /// predicate of a read; the writer's stored echo passes `None` because the
    /// mutation decision is its authority.
    async fn load(
        connection: &mut PgConnection,
        kind: CoolingKind,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<Value>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
        query
            .push(kind.table())
            .push(" t WHERE t.id=")
            .push_bind(id);
        if let Some(predicate) = visibility {
            query.push(" AND ");
            push_visibility_expr(&mut query, predicate, visibility_columns(kind));
        }
        query
            .build_query_scalar()
            .fetch_optional(&mut *connection)
            .await
            .map_err(classify_sqlx_error_owned)
    }

    pub async fn get(
        &self,
        kind: CoolingKind,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<Value>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(
            &mut connection,
            kind,
            id,
            (!visibility.is_always()).then_some(visibility),
        )
        .await
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored values an omission keeps.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        kind: CoolingKind,
        id: Uuid,
    ) -> Result<Option<Value>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
        query
            .push(kind.table())
            .push(" t WHERE t.id=")
            .push_bind(id)
            .push(" FOR UPDATE");
        query
            .build_query_scalar()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(classify_sqlx_error_owned)
    }

    /// The post-mutation read-back on the writer's own transaction. No preflight
    /// scope is restated and no row predicate is claimed.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        kind: CoolingKind,
        id: Uuid,
    ) -> Result<Option<Value>, AppError> {
        Self::load(transaction.as_mut(), kind, id, None).await
    }

    /// Authorize `Read` of one persisted reference on its own identity, locked
    /// `FOR SHARE` first so authority is decided on the row that will actually be
    /// referenced. Only the registry's closed projection reaches the evaluator; a
    /// missing row keeps the established foreign-key validation message.
    async fn authorize_reference(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &'static str,
        field: &str,
        id: Uuid,
    ) -> Result<(), AppError> {
        let definition = content_type::by_token(token)
            .ok_or_else(|| AppError::Internal(format!("unregistered cooling reference {token}")))?;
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
        let row = row.ok_or_else(|| {
            AppError::Validation(format!(
                "{field}: referenced resource does not exist or cannot be used here"
            ))
        })?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Read,
                id,
                closed_reference_projection(token, &row)?,
            )
            .await
    }

    /// Read-authorize the references this request attaches. With a preimage only
    /// the changed fields are decided; an unchanged parent is never re-read.
    async fn authorize_references(
        transaction: &mut Transaction<'_, Postgres>,
        kind: CoolingKind,
        record: &Value,
        preimage: Option<&Value>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        for (field, token) in reference_fields(kind) {
            let value = &record[*field];
            if value.is_null() {
                continue;
            }
            let id = value
                .as_str()
                .and_then(|raw| Uuid::parse_str(raw).ok())
                .ok_or_else(|| AppError::Validation(format!("Invalid {field}")))?;
            if preimage.is_some_and(|previous| {
                previous[*field]
                    .as_str()
                    .and_then(|raw| Uuid::parse_str(raw).ok())
                    == Some(id)
            }) {
                continue;
            }
            Self::authorize_reference(transaction, authorize, token, field, id).await?;
        }
        Ok(())
    }

    /// The candidate decision of one create: the object identity and every
    /// attached reference.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        kind: CoolingKind,
        id: Uuid,
        record: &Value,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                id,
                policy_attributes(kind),
            )
            .await?;
        Self::authorize_references(transaction, kind, record, None, authorize).await
    }

    fn push_filters(query: &mut QueryBuilder<Postgres>, kind: CoolingKind, filter: &CoolingFilter) {
        let mut state = WhereState::new();
        if let Some(visibility) = &filter.visibility {
            state.and(query);
            push_visibility_expr(query, visibility, visibility_columns(kind));
        }
        for (column, ids) in &filter.references {
            push_uuid_in(query, &mut state, column, ids);
        }
        push_string_in(query, &mut state, "status", &filter.status);
        push_string_in(query, &mut state, "type", &filter.types);
        push_search_ilike(
            query,
            &mut state,
            &["name", "description"],
            filter.search.as_deref(),
        );
    }

    async fn count_filtered(
        &self,
        kind: CoolingKind,
        filter: &CoolingFilter,
    ) -> Result<i64, AppError> {
        let mut count = QueryBuilder::new(format!("SELECT COUNT(*) FROM {} t", kind.table()));
        Self::push_filters(&mut count, kind, filter);
        count
            .build_query_scalar()
            .fetch_one(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)
    }

    pub async fn list(
        &self,
        kind: CoolingKind,
        filter: CoolingFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<Value>, i64), AppError> {
        for (column, _) in &filter.references {
            if *column != "id" && !kind.fields().contains(column) {
                return Err(AppError::Validation(format!(
                    "{column} is not a filter for this cooling model"
                )));
            }
        }
        if !filter.status.is_empty() && !kind.fields().contains(&"status") {
            return Err(AppError::Validation(
                "status is not a filter for this cooling model".into(),
            ));
        }
        if !filter.types.is_empty() && !kind.fields().contains(&"type") {
            return Err(AppError::Validation(
                "type is not a filter for this cooling model".into(),
            ));
        }
        let total = self.count_filtered(kind, &filter).await?;
        let mut query = QueryBuilder::new(format!("SELECT to_jsonb(t) FROM {} t", kind.table()));
        Self::push_filters(&mut query, kind, &filter);
        push_order_by(&mut query, COOLING_COLUMNS, filter.sort.as_ref(), "name");
        query
            .push(" LIMIT ")
            .push_bind(i64::from(clamp_limit(limit)))
            .push(" OFFSET ")
            .push_bind(i64::from(clamp_offset(offset)));
        let items = query
            .build_query_scalar()
            .fetch_all(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok((items, total))
    }

    /// Merge a presence-preserving patch while holding the row lock. Metadata
    /// and secret bindings either both commit or both roll back.
    ///
    /// The object decision is taken on the candidate (create) or the locked
    /// preimage (update) on the connection that owns the row and reference locks,
    /// and replayed immediately before commit after any lock wait.
    pub async fn save(
        &self,
        kind: CoolingKind,
        id: Uuid,
        mut changes: Value,
        create: bool,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<Value>, AppError> {
        let object = changes
            .as_object_mut()
            .ok_or_else(|| AppError::Validation("cooling payload must be an object".into()))?;
        if object
            .keys()
            .any(|key| !kind.fields().contains(&key.as_str()))
        {
            return Err(AppError::Validation("unknown cooling field".into()));
        }
        let mut transaction = self.begin_mutation(kind).await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        let preimage = if create {
            None
        } else {
            match Self::lock_preimage(&mut transaction, kind, id).await? {
                Some(record) => Some(record),
                None => return Ok(None),
            }
        };
        // An unauthorized caller cannot probe a reference or a conflict.
        if create {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    id,
                    policy_attributes(kind),
                )
                .await?;
        } else {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Update,
                    id,
                    policy_attributes(kind),
                )
                .await?;
        }
        let mut record = preimage.clone().unwrap_or_else(|| defaults(kind));
        if create {
            // Optional create fields use the model defaults, whereas an explicit
            // null in a patch remains a null and is validated below.
            for field in [
                "status",
                "label",
                "description",
                "comments",
                "tags",
                "custom_field_data",
            ] {
                if object.get(field).is_some_and(Value::is_null) {
                    object.remove(field);
                }
            }
        } else if matches!(kind, CoolingKind::Intake | CoolingKind::Outflow)
            && object
                .get("device_id")
                .is_some_and(|value| value != &record["device_id"])
        {
            return Err(AppError::Validation(
                "Cooling components cannot be moved to another device".into(),
            ));
        }
        let current = record
            .as_object_mut()
            .ok_or_else(|| AppError::Internal("Invalid cooling record".into()))?;
        for (key, value) in object.iter() {
            if key == "custom_field_data" {
                let fields = value.as_object().ok_or_else(|| {
                    AppError::Validation("custom_fields must be an object".into())
                })?;
                let stored = current
                    .entry(key.clone())
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .ok_or_else(|| AppError::Internal("Invalid stored custom fields".into()))?;
                stored.extend(fields.clone());
            } else {
                current.insert(key.clone(), value.clone());
            }
        }
        current.insert("id".into(), json!(id));
        validate(kind, &mut record)?;
        Self::authorize_references(
            &mut transaction,
            kind,
            &record,
            preimage.as_ref(),
            authorize,
        )
        .await?;
        let table = kind.table();
        // Identifiers come exclusively from CoolingKind. All values, including
        // the composite record, remain bound parameters.
        let fields = kind.fields().join(",");
        let mut query = QueryBuilder::<Postgres>::new("");
        if create {
            query
                .push("INSERT INTO ")
                .push(table)
                .push(" (id,")
                .push(&fields)
                .push(",created,last_updated) SELECT r.id,")
                .push(&fields)
                .push(",NOW(),NOW() FROM jsonb_populate_record(NULL::")
                .push(table)
                .push(",")
                .push_bind(&record)
                .push(") r");
        } else {
            let values = kind
                .fields()
                .iter()
                .map(|field| format!("r.{field}"))
                .collect::<Vec<_>>()
                .join(",");
            query
                .push("UPDATE ")
                .push(table)
                .push(" t SET (")
                .push(&fields)
                .push(",last_updated)=(SELECT ")
                .push(values)
                .push(",NOW() FROM jsonb_populate_record(NULL::")
                .push(table)
                .push(",")
                .push_bind(&record)
                .push(") r) WHERE t.id=")
                .push_bind(id);
        }
        query
            .build()
            .execute(&mut *transaction)
            .await
            .map_err(classify_sqlx_error_owned)?;
        self.secret_intents
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        if create {
            // The insert and its reference waits can outlive the first
            // decisions; replay the whole candidate before commit.
            Self::authorize_create_candidate(&mut transaction, kind, id, &record, authorize)
                .await?;
        } else {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Update,
                    id,
                    policy_attributes(kind),
                )
                .await?;
        }
        let echo = Self::stored_row(&mut transaction, kind, id)
            .await?
            .ok_or_else(|| AppError::Database("Stored cooling record disappeared".into()))?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(Some(echo))
    }

    pub async fn delete(
        &self,
        kind: CoolingKind,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation(kind).await?;
        // Delete authority is decided on the requested identity inside the write
        // transaction, before the shared guard scans the graph.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                policy_attributes(kind),
            )
            .await?;
        if Self::lock_preimage(&mut transaction, kind, id)
            .await?
            .is_none()
        {
            return Err(AppError::NotFound("Cooling record not found".into()));
        }
        let count = super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            kind.table(),
            id,
        )
        .await?;
        if count == 0 {
            return Err(AppError::NotFound("Cooling record not found".into()));
        }
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                policy_attributes(kind),
            )
            .await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(())
    }
}

fn defaults(kind: CoolingKind) -> Value {
    let mut value = json!({});
    for field in kind.fields() {
        value[*field] = Value::Null;
    }
    for field in ["name", "label", "description", "comments"] {
        if kind.fields().contains(&field) {
            value[field] = json!("");
        }
    }
    if kind.fields().contains(&"status") {
        value["status"] = json!("active");
    }
    if kind.has_custom_fields() {
        value["tags"] = json!([]);
        value["custom_field_data"] = json!({});
    }
    value
}

fn choice(value: &Value, field: &str, choices: &[&str], required: bool) -> Result<(), AppError> {
    if value[field].is_null() && !required {
        return Ok(());
    }
    if !value[field].as_str().is_some_and(|v| choices.contains(&v)) {
        return Err(AppError::Validation(format!("Invalid {field}")));
    }
    Ok(())
}

pub fn validate(kind: CoolingKind, record: &mut Value) -> Result<(), AppError> {
    let name_limit = if matches!(kind, CoolingKind::Source | CoolingKind::Feed) {
        100
    } else {
        64
    };
    for (field, limit, required) in [
        ("name", name_limit, true),
        ("label", 64, false),
        ("description", 200, false),
    ] {
        if !kind.fields().contains(&field) {
            continue;
        }
        let valid = record[field]
            .as_str()
            .is_some_and(|s| s.chars().count() <= limit && (!required || !s.trim().is_empty()));
        if !valid {
            return Err(AppError::Validation(format!(
                "Invalid {field}: maximum {limit} characters"
            )));
        }
    }
    if kind.has_custom_fields()
        && (!record["tags"]
            .as_array()
            .is_some_and(|tags| tags.iter().all(Value::is_string))
            || !record["custom_field_data"].is_object())
    {
        return Err(AppError::Validation(
            "tags must be strings and custom_fields must be an object".into(),
        ));
    }
    if kind.fields().contains(&"comments") && !record["comments"].is_string() {
        return Err(AppError::Validation("comments must be a string".into()));
    }
    for field in kind.fields().iter().filter(|field| field.ends_with("_id")) {
        let required = matches!(*field, "site_id" | "cooling_source_id" | "device_id");
        if record[*field].is_null() && !required {
            continue;
        }
        if !record[*field]
            .as_str()
            .is_some_and(|s| Uuid::parse_str(s).is_ok())
        {
            return Err(AppError::Validation(format!("Invalid {field}")));
        }
    }
    if kind.fields().contains(&"status") {
        choice(
            record,
            "status",
            &["offline", "active", "planned", "failed"],
            true,
        )?;
    }
    if kind == CoolingKind::Source {
        choice(
            record,
            "type",
            &["chiller", "cooling-tower", "dry-cooler", "crac", "crah"],
            true,
        )?;
        choice(
            record,
            "fluid_type",
            &["water", "water-glycol", "dielectric", "refrigerant"],
            false,
        )?;
    } else if kind.fields().contains(&"type") {
        choice(
            record,
            "type",
            &["uqd", "uqdb", "qdc", "camlock", "npt", "bsp", "proprietary"],
            false,
        )?;
    }
    for (field, measurement) in [
        ("cooling_capacity", CoolingMeasurement::Capacity),
        ("diameter", CoolingMeasurement::Diameter),
        ("max_flow", CoolingMeasurement::MaxFlow),
    ] {
        if let Some(value) = record.get(field).filter(|v| !v.is_null()) {
            let number = value
                .as_number()
                .ok_or_else(|| AppError::Validation(format!("{field} must be numeric")))?;
            // Normalize only after checking the original lexeme. Valid padding
            // and exponents must not overflow PostgreSQL's JSON numeric parser.
            record[field] = json!(measurement.validate(number)?);
        }
    }
    for (field, unit, choices) in [
        ("diameter", "diameter_unit", DIAMETER_UNITS),
        ("max_flow", "max_flow_unit", FLOW_RATE_UNITS),
    ] {
        if !kind.fields().contains(&field) {
            continue;
        }
        choice(record, unit, choices, false)?;
        if record[field].is_null() != record[unit].is_null() {
            return Err(AppError::Validation(format!(
                "{field} and {unit} must be supplied or cleared together"
            )));
        }
    }
    if matches!(
        kind,
        CoolingKind::IntakeTemplate | CoolingKind::OutflowTemplate
    ) && record["device_type_id"].is_null() == record["module_type_id"].is_null()
    {
        return Err(AppError::Validation(
            "Exactly one of device_type_id or module_type_id is required".into(),
        ));
    }
    Ok(())
}
