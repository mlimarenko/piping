//! VLAN translation policy/rule repositories — typed read scope, canonical
//! owners and transaction-bound writers.
//!
//! `ipam.vlantranslationpolicy` and `ipam.vlantranslationrule` are registered
//! coarse public types: their closed projections are the `object_type`
//! discriminator alone, so no typed facet is invented here. The policy's
//! `owner_id` is the admin-owned `users.owner` label model, so `owner_name`
//! follows the readable row (the accepted L2VPN and VirtualDisk decision) and is
//! null only when the owner row is absent. The rule's `policy_id` is a real
//! parent reference: the label is gated by the policy class's own typed read
//! while the structural id always survives.
//!
//! Every mutation is decided by the canonical
//! [`InventoryMutationAuthorizer`] inside the write transaction, against the
//! candidate row of a create and the locked stored row of an update or delete,
//! and replayed immediately before commit. A create or an update that attaches
//! or changes the parent policy or the policy owner locks the referenced row
//! `FOR SHARE` and needs its own `Read`; an unchanged reference needs no new read
//! right.

use std::sync::Arc;

use serde_json::Value;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Transaction};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::{
    closed_reference_projection, current_reference_read,
};
use crate::inventory::domain::content_type;
use crate::inventory::domain::ipam::vlan_translation_policy::{
    CONTENT_TYPE as POLICY_CONTENT_TYPE, VlanTranslationPolicy,
};
use crate::inventory::domain::ipam::vlan_translation_rule::{
    CONTENT_TYPE as RULE_CONTENT_TYPE, VlanTranslationRule,
};
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_string_in,
    push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

macro_rules! policy_select { () => { "SELECT p.id,p.name,p.description,p.comments,p.owner_id,o.name AS owner_name,p.tags,p.custom_field_data AS custom_fields,p.created,p.last_updated FROM ipam_vlantranslationpolicy p LEFT JOIN users_owner o ON o.id=p.owner_id" }; }

/// The rule row's own scalar columns. The label is appended separately so the
/// writers can read the stored row without claiming a policy read.
const RULE_SCALAR_COLUMNS: &str = "r.id,r.policy_id,r.local_vid,r.remote_vid,r.description,r.tags,r.custom_field_data AS custom_fields,r.created,r.last_updated";

/// The rule row and the parent policy the label is read from.
const RULE_READ_SOURCE: &str =
    " FROM ipam_vlantranslationrule r LEFT JOIN ipam_vlantranslationpolicy p ON p.id=r.policy_id";

/// The rule row alone, for the locked preimage and the stored row of a writer.
const RULE_ROW_SOURCE: &str = " FROM ipam_vlantranslationrule r";

/// Exact supported policy sort keys; no provider timestamps or synthetic aliases.
pub const VLAN_TRANSLATION_POLICY_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "p.name", "inventory.resources.fields.name"),
    ListColumn::sortable(
        "description",
        "p.description",
        "inventory.resources.fields.description",
    ),
    ListColumn::sortable("created", "p.created", "inventory.resources.fields.created"),
    ListColumn::sortable(
        "last_updated",
        "p.last_updated",
        "inventory.resources.fields.last_updated",
    ),
];

/// Exact supported rule sort keys. Ordering names the candidate projection
/// aliases of the `q` subquery, so a sort key can only read a value the row
/// projection already decided — never the parent name of a policy the caller may
/// not read.
pub const VLAN_TRANSLATION_RULE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "policy_id",
        "q.policy_id",
        "inventory.resources.fields.policy",
    ),
    ListColumn::sortable(
        "local_vid",
        "q.local_vid",
        "inventory.resources.fields.local_vid",
    ),
    ListColumn::sortable(
        "remote_vid",
        "q.remote_vid",
        "inventory.resources.fields.remote_vid",
    ),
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

/// The row predicate of a policy under the `p` alias. The class declares no
/// attribute keys, so only the row id and the `object_type` discriminator can
/// reach SQL.
const POLICY_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "p.id",
    object_type: "'ipam.vlantranslationpolicy'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

/// The row predicate of a rule under the `r` alias.
const RULE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "r.id",
    object_type: "'ipam.vlantranslationrule'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

#[derive(Debug, Default)]
pub struct VlanTranslationPolicyFilter {
    pub search: Option<String>,
    pub name: Vec<String>,
    pub sort: Option<SortSpec>,
}

#[derive(Debug, Default)]
pub struct VlanTranslationRuleFilter {
    pub search: Option<String>,
    pub policy_id: Vec<Uuid>,
    pub local_vid: Option<i16>,
    pub remote_vid: Option<i16>,
    pub sort: Option<SortSpec>,
}

/// The read scope of one rule request: the rule's own typed `Read` row predicate
/// and the parent policy class's predicate that decides the `policy_name` label.
/// `None` means "no row filter" — every row, or every label, passes.
pub struct VlanTranslationRuleReadScope<'a> {
    pub row: Option<&'a VisibilityPredicate>,
    pub policy_label: Option<&'a VisibilityPredicate>,
}

#[derive(Debug, Default)]
pub struct VlanTranslationPolicyChanges {
    pub name: Option<String>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub owner_id: Option<Option<Uuid>>,
    pub tags: Option<Vec<String>>,
    pub custom_fields: Option<serde_json::Value>,
}

impl VlanTranslationPolicyChanges {
    pub fn validate(&self) -> Result<(), AppError> {
        VlanTranslationPolicy {
            name: self.name.clone().unwrap_or_else(|| "unchanged".into()),
            description: self.description.clone().unwrap_or_default(),
            custom_fields: self
                .custom_fields
                .clone()
                .unwrap_or_else(|| serde_json::json!({})),
            ..Default::default()
        }
        .validate()
    }
}

#[derive(Debug, Default)]
pub struct VlanTranslationRuleChanges {
    pub policy_id: Option<Uuid>,
    pub local_vid: Option<i16>,
    pub remote_vid: Option<i16>,
    pub description: Option<String>,
    pub tags: Option<Vec<String>>,
    pub custom_fields: Option<serde_json::Value>,
}

impl VlanTranslationRuleChanges {
    pub fn validate(&self) -> Result<(), AppError> {
        VlanTranslationRule {
            local_vid: self.local_vid.unwrap_or(1),
            remote_vid: self.remote_vid.unwrap_or(1),
            description: self.description.clone().unwrap_or_default(),
            custom_fields: self
                .custom_fields
                .clone()
                .unwrap_or_else(|| serde_json::json!({})),
            ..Default::default()
        }
        .validate()
    }
}

#[derive(Clone)]
pub struct SqlxVlanTranslationPolicyRepository {
    pool: PgPool,
}

#[derive(Clone)]
pub struct SqlxVlanTranslationRuleRepository {
    pool: PgPool,
}

/// The one canonical VLAN-translation write transaction: READ COMMITTED and the
/// shared membership → hardware-graph → field-catalog lock order every native
/// Inventory writer takes, before the row and its intent locks.
async fn begin_vlan_translation_mutation(
    pool: &PgPool,
) -> Result<Transaction<'static, Postgres>, AppError> {
    let mut transaction = super::super::write_transaction::begin(pool).await?;
    super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
    crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
    Ok(transaction)
}

fn policy_filters(
    query: &mut QueryBuilder<Postgres>,
    filter: &VlanTranslationPolicyFilter,
    visibility: Option<&VisibilityPredicate>,
) {
    let mut state = WhereState::new();
    push_search_ilike(
        query,
        &mut state,
        &["p.name", "p.description", "p.comments"],
        filter.search.as_deref(),
    );
    push_string_in(query, &mut state, "p.name", &filter.name);
    if let Some(predicate) = visibility {
        state.and(query);
        push_visibility_expr(query, predicate, &POLICY_VISIBILITY_COLUMNS);
    }
}

/// The rule read projection: the scalar columns and the parent label under the
/// policy class's own read. `None` means every policy row is readable.
fn push_rule_read_columns(
    builder: &mut QueryBuilder<Postgres>,
    policy_label: Option<&VisibilityPredicate>,
) {
    builder.push("SELECT ");
    builder.push(RULE_SCALAR_COLUMNS);
    builder.push(",");
    match policy_label {
        Some(predicate) => {
            builder.push("CASE WHEN ");
            push_visibility_expr(builder, predicate, &POLICY_VISIBILITY_COLUMNS);
            builder.push(" THEN p.name ELSE NULL END AS policy_name");
        }
        None => {
            builder.push("p.name AS policy_name");
        }
    }
}

/// The rule candidate row: the scalar columns, the parent label under the
/// policy class's own read, and the row's own typed predicate. The page, its
/// total and an empty page are all built from this same filtered set.
fn push_rule_candidates(
    builder: &mut QueryBuilder<Postgres>,
    filter: &VlanTranslationRuleFilter,
    scope: &VlanTranslationRuleReadScope<'_>,
) {
    push_rule_read_columns(builder, scope.policy_label);
    builder.push(RULE_READ_SOURCE);

    let mut state = WhereState::new();
    push_uuid_in(builder, &mut state, "r.policy_id", &filter.policy_id);
    if let Some(vid) = filter.local_vid {
        state.and(builder);
        builder.push("r.local_vid = ").push_bind(vid);
    }
    if let Some(vid) = filter.remote_vid {
        state.and(builder);
        builder.push("r.remote_vid = ").push_bind(vid);
    }
    if let Some(predicate) = scope.row {
        state.and(builder);
        push_visibility_expr(builder, predicate, &RULE_VISIBILITY_COLUMNS);
    }
}

/// The free-text search of a rule page runs over the projected row and label
/// aliases only, so it can neither match nor disclose a policy the caller may
/// not read. The structural `policy_id` stays filterable through `policy_id`.
fn push_rule_search(builder: &mut QueryBuilder<Postgres>, search: Option<&str>) {
    let mut state = WhereState::new();
    push_search_ilike(
        builder,
        &mut state,
        &[
            "q.description",
            "q.policy_name",
            "q.local_vid",
            "q.remote_vid",
        ],
        search,
    );
}

/// Lock one referenced parent policy `FOR SHARE` and authorize `Read` on its
/// persisted identity with the registry's closed projection. A supplied id with
/// no row is a refused request, not a silent NULL.
async fn authorize_rule_policy_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    policy_id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token(POLICY_CONTENT_TYPE).ok_or_else(|| {
        AppError::Internal("VLAN translation policy content type is not registered".into())
    })?;
    let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(definition.table)
        .push(" t WHERE t.id = ")
        .push_bind(policy_id)
        .push(" FOR SHARE");
    let row: Option<Value> = query
        .build_query_scalar()
        .fetch_optional(&mut **transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let row = row.ok_or_else(|| AppError::Validation("policy_id does not exist".into()))?;
    authorize
        .authorize(
            transaction.as_mut(),
            Action::Read,
            policy_id,
            closed_reference_projection(POLICY_CONTENT_TYPE, &row)?,
        )
        .await
}

/// Lock one referenced admin-owned owner row `FOR SHARE` and authorize `Read` on
/// its persisted identity with the registry's closed projection. The owner is an
/// admin-owned label model: this decision covers attaching the reference, while
/// `owner_name` itself always follows the readable policy row.
async fn authorize_owner_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    owner_id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token("users.owner")
        .ok_or_else(|| AppError::Internal("owner content type is not registered".into()))?;
    let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(definition.table)
        .push(" t WHERE t.id = ")
        .push_bind(owner_id)
        .push(" FOR SHARE");
    let row: Option<Value> = query
        .build_query_scalar()
        .fetch_optional(&mut **transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let row = row.ok_or_else(|| AppError::Validation("owner_id does not exist".into()))?;
    authorize
        .authorize(
            transaction.as_mut(),
            Action::Read,
            owner_id,
            closed_reference_projection("users.owner", &row)?,
        )
        .await
}

/// The CURRENT policy label of one stored rule on the writer's own connection,
/// after the final replay. Only a refusal or an absent row withholds the label;
/// every other failure propagates. The structural `policy_id` and an otherwise
/// allowed mutation survive.
async fn stored_rule_policy_label(
    connection: &mut PgConnection,
    authorize: &mut dyn InventoryMutationAuthorizer,
    policy_id: Uuid,
) -> Result<Option<String>, AppError> {
    let Some(row) =
        current_reference_read(connection, authorize, POLICY_CONTENT_TYPE, policy_id).await?
    else {
        return Ok(None);
    };
    Ok(row.get("name").and_then(Value::as_str).map(str::to_owned))
}

impl SqlxVlanTranslationPolicyRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The exact policy projection: the class is a registered coarse public type,
    /// so the projection is the `object_type` discriminator alone.
    fn projection() -> Value {
        serde_json::json!({ "object_type": POLICY_CONTENT_TYPE })
    }

    pub async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<VlanTranslationPolicy>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new(policy_select!());
        query.push(" WHERE p.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            query.push(" AND ");
            push_visibility_expr(&mut query, predicate, &POLICY_VISIBILITY_COLUMNS);
        }
        query
            .build_query_as::<VlanTranslationPolicy>()
            .fetch_optional(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)
    }

    pub async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: VlanTranslationPolicyFilter,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<VlanTranslationPolicy>, i64), AppError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        let mut count = QueryBuilder::new("SELECT COUNT(*) FROM ipam_vlantranslationpolicy p");
        policy_filters(&mut count, &filter, visibility);
        let total = count
            .build_query_scalar::<i64>()
            .fetch_one(&mut *tx)
            .await
            .map_err(classify_sqlx_error_owned)?;
        let mut query = QueryBuilder::new(policy_select!());
        policy_filters(&mut query, &filter, visibility);
        push_order_by(
            &mut query,
            VLAN_TRANSLATION_POLICY_COLUMNS,
            filter.sort.as_ref(),
            "p.name ASC",
        );
        query.push(", p.id ASC");
        query
            .push(" LIMIT ")
            .push_bind(i64::from(clamp_limit(limit)))
            .push(" OFFSET ")
            .push_bind(i64::from(clamp_offset(offset)));
        let items = query
            .build_query_as::<VlanTranslationPolicy>()
            .fetch_all(&mut *tx)
            .await
            .map_err(classify_sqlx_error_owned)?;
        tx.commit().await?;
        Ok((items, total))
    }

    /// Lock the persisted policy the payload replaces. The locked preimage is the
    /// only authority for which values the request actually changes.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<VlanTranslationPolicy>, AppError> {
        sqlx::query_as(concat!(policy_select!(), " WHERE p.id=$1 FOR UPDATE OF p"))
            .bind(id)
            .fetch_optional(&mut *connection)
            .await
            .map_err(classify_sqlx_error_owned)
    }

    pub async fn create_with_secret_intents(
        &self,
        item: &VlanTranslationPolicy,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VlanTranslationPolicy, AppError> {
        item.validate()?;
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = begin_vlan_translation_mutation(&self.pool).await?;
        // The candidate identity is the object this request creates. The
        // decision precedes every data-dependent guard and is replayed after the
        // insert, whose triggers can wait.
        authorize
            .authorize(tx.as_mut(), Action::Create, item.id, Self::projection())
            .await?;
        if let Some(owner_id) = item.owner_id {
            authorize_owner_reference(&mut tx, authorize, owner_id).await?;
        }
        lock_field_intent_batch(&mut tx, &inputs).await?;
        sqlx::query("INSERT INTO ipam_vlantranslationpolicy (id,name,description,comments,owner_id,tags,custom_field_data,created,last_updated) VALUES ($1,$2,$3,$4,$5,$6,$7,NOW(),NOW())")
            .bind(item.id).bind(&item.name).bind(&item.description).bind(&item.comments).bind(item.owner_id).bind(&item.tags).bind(&item.custom_fields)
            .execute(&mut *tx).await.map_err(classify_sqlx_error_owned)?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut tx, inputs)
            .await?;
        authorize
            .authorize(tx.as_mut(), Action::Create, item.id, Self::projection())
            .await?;
        if let Some(owner_id) = item.owner_id {
            authorize_owner_reference(&mut tx, authorize, owner_id).await?;
        }
        let result = sqlx::query_as(concat!(policy_select!(), " WHERE p.id=$1"))
            .bind(item.id)
            .fetch_one(&mut *tx)
            .await
            .map_err(classify_sqlx_error_owned)?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn update_with_secret_intents(
        &self,
        id: Uuid,
        changes: &VlanTranslationPolicyChanges,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VlanTranslationPolicy>, AppError> {
        changes.validate()?;
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = begin_vlan_translation_mutation(&self.pool).await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *tx, id).await? else {
            return Ok(None);
        };
        authorize
            .authorize(tx.as_mut(), Action::Update, id, Self::projection())
            .await?;
        // Only a newly attached owner is a reference decision: an unchanged or
        // cleared owner needs no new read right.
        let changed_owner = match changes.owner_id {
            Some(Some(owner_id)) if Some(owner_id) != original.owner_id => Some(owner_id),
            _ => None,
        };
        if let Some(owner_id) = changed_owner {
            authorize_owner_reference(&mut tx, authorize, owner_id).await?;
        }
        lock_field_intent_batch(&mut tx, &inputs).await?;
        let changed = sqlx::query("UPDATE ipam_vlantranslationpolicy SET name=COALESCE($2,name), description=COALESCE($3,description), comments=COALESCE($4,comments), owner_id=CASE WHEN $5 THEN $6 ELSE owner_id END, tags=COALESCE($7,tags), custom_field_data=custom_field_data || COALESCE($8,'{}'::jsonb), last_updated=NOW() WHERE id=$1")
            .bind(id).bind(&changes.name).bind(&changes.description).bind(&changes.comments)
            .bind(changes.owner_id.is_some()).bind(changes.owner_id.flatten()).bind(&changes.tags).bind(&changes.custom_fields)
            .execute(&mut *tx).await.map_err(classify_sqlx_error_owned)?;
        if changed.rows_affected() == 0 {
            return Ok(None);
        }
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut tx, inputs)
            .await?;
        // Replay immediately before commit; the write may have waited on a row
        // lock, a trigger or the unique index.
        authorize
            .authorize(tx.as_mut(), Action::Update, id, Self::projection())
            .await?;
        if let Some(owner_id) = changed_owner {
            authorize_owner_reference(&mut tx, authorize, owner_id).await?;
        }
        let result = sqlx::query_as(concat!(policy_select!(), " WHERE p.id=$1"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(classify_sqlx_error_owned)?;
        tx.commit().await?;
        Ok(Some(result))
    }

    pub async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut tx = begin_vlan_translation_mutation(&self.pool).await?;
        // Delete authority is decided on the requested identity inside the write
        // transaction, before the shared guard scans the graph.
        authorize
            .authorize(tx.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        // The canonical guard owns rule cascade secret cleanup and blockers in
        // this same transaction, before the FK's ON DELETE CASCADE executes.
        if super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut tx,
            "ipam_vlantranslationpolicy",
            id,
        )
        .await?
            == 0
        {
            return Err(AppError::NotFound(
                "VLAN translation policy not found".into(),
            ));
        }
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(tx.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

impl SqlxVlanTranslationRuleRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The exact rule projection: the class is a registered coarse public type,
    /// so the projection is the `object_type` discriminator alone.
    fn projection() -> Value {
        serde_json::json!({ "object_type": RULE_CONTENT_TYPE })
    }

    pub async fn get_by_id(
        &self,
        id: Uuid,
        scope: VlanTranslationRuleReadScope<'_>,
    ) -> Result<Option<VlanTranslationRule>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("");
        push_rule_read_columns(&mut query, scope.policy_label);
        query.push(RULE_READ_SOURCE);
        query.push(" WHERE r.id = ").push_bind(id);
        if let Some(predicate) = scope.row {
            query.push(" AND ");
            push_visibility_expr(&mut query, predicate, &RULE_VISIBILITY_COLUMNS);
        }
        query
            .build_query_as::<VlanTranslationRule>()
            .fetch_optional(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)
    }

    pub async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: VlanTranslationRuleFilter,
        scope: VlanTranslationRuleReadScope<'_>,
    ) -> Result<(Vec<VlanTranslationRule>, i64), AppError> {
        for vid in [filter.local_vid, filter.remote_vid].into_iter().flatten() {
            if !(1..=4094).contains(&vid) {
                return Err(AppError::Validation(
                    "VID filters must be between 1 and 4094".into(),
                ));
            }
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        // The filtered total comes from the same candidate set the page reads, so
        // a hidden policy name or rule row can neither appear nor be counted.
        let mut count = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM (");
        push_rule_candidates(&mut count, &filter, &scope);
        count.push(") q");
        push_rule_search(&mut count, filter.search.as_deref());
        let total = count
            .build_query_scalar::<i64>()
            .fetch_one(&mut *tx)
            .await
            .map_err(classify_sqlx_error_owned)?;

        let mut query = QueryBuilder::<Postgres>::new("SELECT q.* FROM (");
        push_rule_candidates(&mut query, &filter, &scope);
        query.push(") q");
        push_rule_search(&mut query, filter.search.as_deref());
        push_order_by(
            &mut query,
            VLAN_TRANSLATION_RULE_COLUMNS,
            filter.sort.as_ref(),
            "q.policy_id ASC, q.local_vid ASC",
        );
        query.push(", q.id ASC");
        query
            .push(" LIMIT ")
            .push_bind(i64::from(clamp_limit(limit)))
            .push(" OFFSET ")
            .push_bind(i64::from(clamp_offset(offset)));
        let items = query
            .build_query_as::<VlanTranslationRule>()
            .fetch_all(&mut *tx)
            .await
            .map_err(classify_sqlx_error_owned)?;
        tx.commit().await?;
        Ok((items, total))
    }

    /// Lock the persisted rule the payload replaces. The locked preimage is the
    /// only authority for which values and references the request changes; its
    /// label is not part of the decision.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<VlanTranslationRule>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(RULE_SCALAR_COLUMNS)
            .push(", NULL::text AS policy_name")
            .push(RULE_ROW_SOURCE)
            .push(" WHERE r.id = ")
            .push_bind(id)
            .push(" FOR UPDATE OF r");
        query
            .build_query_as::<VlanTranslationRule>()
            .fetch_optional(&mut *connection)
            .await
            .map_err(classify_sqlx_error_owned)
    }

    /// The stored rule read back inside the write transaction, together with the
    /// policy label decided by the `Read` authority current at commit. The
    /// structural `policy_id` is always rendered.
    async fn stored_row(
        connection: &mut PgConnection,
        authorize: &mut dyn InventoryMutationAuthorizer,
        id: Uuid,
    ) -> Result<VlanTranslationRule, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(RULE_SCALAR_COLUMNS)
            .push(", NULL::text AS policy_name")
            .push(RULE_ROW_SOURCE)
            .push(" WHERE r.id = ")
            .push_bind(id);
        let mut row = query
            .build_query_as::<VlanTranslationRule>()
            .fetch_optional(&mut *connection)
            .await
            .map_err(classify_sqlx_error_owned)?
            .ok_or_else(|| AppError::NotFound("VLAN translation rule not found".into()))?;
        row.policy_name = stored_rule_policy_label(connection, authorize, row.policy_id).await?;
        Ok(row)
    }

    pub async fn create_with_secret_intents(
        &self,
        item: &VlanTranslationRule,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VlanTranslationRule, AppError> {
        item.validate()?;
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = begin_vlan_translation_mutation(&self.pool).await?;
        // The object decision precedes the new reference, so an unauthorized
        // caller cannot probe policy existence.
        authorize
            .authorize(tx.as_mut(), Action::Create, item.id, Self::projection())
            .await?;
        authorize_rule_policy_reference(&mut tx, authorize, item.policy_id).await?;
        lock_field_intent_batch(&mut tx, &inputs).await?;
        sqlx::query("INSERT INTO ipam_vlantranslationrule (id,policy_id,local_vid,remote_vid,description,tags,custom_field_data,created,last_updated) VALUES ($1,$2,$3,$4,$5,$6,$7,NOW(),NOW())")
            .bind(item.id).bind(item.policy_id).bind(item.local_vid).bind(item.remote_vid).bind(&item.description).bind(&item.tags).bind(&item.custom_fields)
            .execute(&mut *tx).await.map_err(classify_sqlx_error_owned)?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut tx, inputs)
            .await?;
        // The insert and its FK/trigger waits can outlive the first decisions;
        // replay the stored identity and the attached policy before commit.
        authorize
            .authorize(tx.as_mut(), Action::Create, item.id, Self::projection())
            .await?;
        authorize_rule_policy_reference(&mut tx, authorize, item.policy_id).await?;
        let result = Self::stored_row(&mut *tx, authorize, item.id).await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn update_with_secret_intents(
        &self,
        id: Uuid,
        changes: &VlanTranslationRuleChanges,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VlanTranslationRule>, AppError> {
        changes.validate()?;
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = begin_vlan_translation_mutation(&self.pool).await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *tx, id).await? else {
            return Ok(None);
        };
        authorize
            .authorize(tx.as_mut(), Action::Update, id, Self::projection())
            .await?;
        let effective_policy = changes.policy_id.unwrap_or(original.policy_id);
        let reference_changed = effective_policy != original.policy_id;
        // Only a reference the payload actually changes is newly attached; an
        // unchanged policy keeps its row and needs no new read right.
        if reference_changed {
            authorize_rule_policy_reference(&mut tx, authorize, effective_policy).await?;
        }
        lock_field_intent_batch(&mut tx, &inputs).await?;
        let changed = sqlx::query("UPDATE ipam_vlantranslationrule SET policy_id=COALESCE($2,policy_id), local_vid=COALESCE($3,local_vid), remote_vid=COALESCE($4,remote_vid), description=COALESCE($5,description), tags=COALESCE($6,tags), custom_field_data=custom_field_data || COALESCE($7,'{}'::jsonb), last_updated=NOW() WHERE id=$1")
            .bind(id).bind(changes.policy_id).bind(changes.local_vid).bind(changes.remote_vid).bind(&changes.description).bind(&changes.tags).bind(&changes.custom_fields)
            .execute(&mut *tx).await.map_err(classify_sqlx_error_owned)?;
        if changed.rows_affected() == 0 {
            return Ok(None);
        }
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut tx, inputs)
            .await?;
        // Replay immediately before commit; the write may have waited on a row
        // lock, a trigger or the unique index.
        authorize
            .authorize(tx.as_mut(), Action::Update, id, Self::projection())
            .await?;
        if reference_changed {
            authorize_rule_policy_reference(&mut tx, authorize, effective_policy).await?;
        }
        let result = Self::stored_row(&mut *tx, authorize, id).await?;
        tx.commit().await?;
        Ok(Some(result))
    }

    pub async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut tx = begin_vlan_translation_mutation(&self.pool).await?;
        authorize
            .authorize(tx.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        if super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut tx,
            "ipam_vlantranslationrule",
            id,
        )
        .await?
            == 0
        {
            return Err(AppError::NotFound("VLAN translation rule not found".into()));
        }
        // The guard scans its own blockers after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(tx.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
