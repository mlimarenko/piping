use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{Acquire, PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use std::collections::BTreeSet;
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::closed_reference_projection;
use crate::inventory::domain::ModuleType;
use crate::inventory::domain::content_type;
use crate::inventory::domain::dcim::module_type::UpdateModuleType;
use crate::secrets::application::ApplySecretFieldIntentInput;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a module type row.
pub const MODULE_TYPE_CONTENT_TYPE: &str = "dcim.moduletype";

/// The Manufacturer every module type is attributed to: a coarse public
/// Inventory class.
const MODULE_TYPE_MANUFACTURER_CONTENT_TYPE: &str = "dcim.manufacturer";

/// The optional attribute profile: a coarse public Inventory class.
const MODULE_TYPE_PROFILE_CONTENT_TYPE: &str = "dcim.moduletypeprofile";

/// The compatibility categories a module type attaches: a coarse public
/// Inventory class.
const MODULE_TYPE_BAY_TYPE_CONTENT_TYPE: &str = "dcim.modulebaytype";

/// The row predicate of `dcim.moduletype`. The class is a registered coarse
/// public type with empty declared keys, so a stored constraint naming another
/// facet is unrepresentable here and compiles to "no row", never to an invented
/// column.
const MODULE_TYPE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'dcim.moduletype'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn module_type_policy_attributes() -> Value {
    json!({ "object_type": MODULE_TYPE_CONTENT_TYPE })
}

pub const MODULE_TYPE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("model", "model", "inventory.resources.fields.model"),
    ListColumn::fk_filter(
        "manufacturer",
        "manufacturer_id",
        "manufacturer_id",
        "manufacturer_id",
        "Manufacturers",
        "inventory.resources.fields.manufacturer",
    ),
    ListColumn::sortable(
        "part_number",
        "part_number",
        "inventory.resources.fields.partNumber",
    ),
    ListColumn::sortable("weight", "weight", "inventory.resources.fields.weight"),
    ListColumn::sortable(
        "weight_unit",
        "weight_unit",
        "inventory.resources.fields.weightUnit",
    ),
    ListColumn::sortable("airflow", "airflow", "inventory.resources.fields.airflow"),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.resources.fields.description",
    ),
    ListColumn::sortable(
        "comments",
        "comments",
        "inventory.resources.fields.comments",
    ),
];

/// The one row projection shared by the list candidate set, the detail read and
/// the writer's stored echo. The derived template counts are child-scoped and
/// the compatibility categories are read from the edge table inside the same
/// statement, so the echo and the detail agree.
const MODULE_TYPE_SELECT_HEAD: &str = r#"
            SELECT t.id, t.profile_id, t.attribute_data, t.manufacturer_id, t.model,
                   t.part_number, t.weight::float8 AS weight, t.weight_unit,
                   t.airflow, t.cooling_method, t.end_of_life,
                   (SELECT COUNT(*) FROM dcim_coolingintaketemplate WHERE module_type_id=t.id) AS cooling_intake_template_count,
                   (SELECT COUNT(*) FROM dcim_coolingoutflowtemplate WHERE module_type_id=t.id) AS cooling_outflow_template_count,
                   t.description, t.comments, t.custom_field_data,
                   ARRAY(SELECT modulebaytype_id FROM dcim_moduletype_module_bay_types WHERE moduletype_id=t.id ORDER BY modulebaytype_id) AS module_bay_types
            "#;

const MODULE_TYPE_SELECT_FROM: &str = r#"
            FROM dcim_moduletype t
            "#;

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ModuleTypeRepository: Send + Sync {
    /// The one module-type detail read: the caller's typed Inventory row predicate
    /// decides the row.
    async fn get_visible_by_id(
        &self,
        module_type_id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ModuleType>, AppError>;
    async fn list_paginated(
        &self,
        manufacturer_ids: &[Uuid],
        search: Option<String>,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
        visibility: &VisibilityPredicate,
    ) -> Result<(Vec<ModuleType>, i64), AppError>;
    /// Insert one module type, decided by the canonical authorizer on the
    /// candidate row and on the Manufacturer, profile and categories it attaches.
    async fn create(
        &self,
        module_type: &ModuleType,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ModuleType, AppError>;
    async fn delete(
        &self,
        module_type_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxModuleTypeRepository {
    pool: PgPool,
}

impl SqlxModuleTypeRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn custom_field_snapshot(
        &self,
        id: Uuid,
    ) -> Result<Option<(serde_json::Value, serde_json::Value)>, AppError> {
        sqlx::query_as("SELECT custom_field_data,jsonb_build_object('owner_id',owner_id,'manufacturer_id',manufacturer_id,'profile_id',profile_id) FROM dcim_moduletype WHERE id=$1")
            .bind(id).fetch_optional(&self.pool).await.map_err(crate::errors::classify_sqlx_error_owned)
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, the hardware graph and the custom-field catalog. A module
    /// type writes `custom_field_data` and its secret intents, so it takes the
    /// field-catalog lock.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// One row under the caller's typed Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ModuleType>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE t.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &MODULE_TYPE_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load module type: {}", e)))?;
        row.map(|row| Self::parse_module_type_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored values an omission keeps.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ModuleType>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder
            .push(" WHERE t.id = ")
            .push_bind(id)
            .push(" FOR UPDATE OF t");
        let row = builder
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock module type: {}", e)))?;
        row.map(|row| Self::parse_module_type_row(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction. No preflight
    /// scope is restated and no row predicate is claimed — the mutation decision
    /// is the writer's authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ModuleType>, AppError> {
        Self::load(transaction.as_mut(), id, None).await
    }

    fn push_projection(builder: &mut QueryBuilder<Postgres>, with_total: bool) {
        builder.push(MODULE_TYPE_SELECT_HEAD);
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count\n            ");
        }
        builder.push(MODULE_TYPE_SELECT_FROM);
    }

    /// Read-authorize one supplied reference row on its own persisted identity,
    /// locked `FOR SHARE` first so authority is decided on the row that will
    /// actually be referenced. Only the registry's closed projection reaches the
    /// evaluator.
    async fn authorize_reference(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &'static str,
        field: &str,
        id: Uuid,
    ) -> Result<(), AppError> {
        let definition = content_type::by_token(token).ok_or_else(|| {
            AppError::Internal(format!("unregistered module type reference {token}"))
        })?;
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
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Read,
                id,
                closed_reference_projection(token, &row)?,
            )
            .await
    }

    /// The candidate decision of one create: the object identity and every newly
    /// attached reference. The single writer and each bulk savepoint call it
    /// before the insert, and the bulk batch replays it for every inserted
    /// candidate immediately before the owning commit.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        module_type: &ModuleType,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the references, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                module_type.id,
                module_type_policy_attributes(),
            )
            .await?;
        // A create has no preimage: every supplied reference is newly attached.
        Self::authorize_reference(
            transaction,
            authorize,
            MODULE_TYPE_MANUFACTURER_CONTENT_TYPE,
            "manufacturer_id",
            module_type.manufacturer_id,
        )
        .await?;
        if let Some(profile_id) = module_type.profile_id {
            Self::authorize_reference(
                transaction,
                authorize,
                MODULE_TYPE_PROFILE_CONTENT_TYPE,
                "profile_id",
                profile_id,
            )
            .await?;
        }
        for bay_type_id in &module_type.module_bay_types {
            Self::authorize_reference(
                transaction,
                authorize,
                MODULE_TYPE_BAY_TYPE_CONTENT_TYPE,
                "module_bay_types",
                *bay_type_id,
            )
            .await?;
        }
        Ok(())
    }

    /// Authorize only the references the payload actually changes, compared with
    /// the locked preimage. An unchanged reference is never re-read; the changed
    /// compatibility categories are decided by
    /// [`super::module_bay_membership::replace`].
    async fn authorize_changed_references(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        previous: &ModuleType,
        changes: &UpdateModuleType,
    ) -> Result<(), AppError> {
        if let Some(manufacturer_id) = changes.manufacturer_id
            && previous.manufacturer_id != manufacturer_id
        {
            Self::authorize_reference(
                transaction,
                authorize,
                MODULE_TYPE_MANUFACTURER_CONTENT_TYPE,
                "manufacturer_id",
                manufacturer_id,
            )
            .await?;
        }
        if let Some(Some(profile_id)) = changes.profile_id
            && previous.profile_id != Some(profile_id)
        {
            Self::authorize_reference(
                transaction,
                authorize,
                MODULE_TYPE_PROFILE_CONTENT_TYPE,
                "profile_id",
                profile_id,
            )
            .await?;
        }
        Ok(())
    }

    /// The compatibility-category patch of one update, or `None` when the payload
    /// omits it or supplies exactly the locked preimage, so an unchanged relation
    /// is not re-read.
    fn module_bay_type_patch(
        previous: &ModuleType,
        changes: &UpdateModuleType,
    ) -> Option<Option<Vec<Uuid>>> {
        let supplied = changes.module_bay_types.as_ref()?;
        let Some(ids) = supplied.as_ref() else {
            // A null patch is invalid; the membership owner reports the
            // established validation message.
            return Some(None);
        };
        let candidate: BTreeSet<Uuid> = ids.iter().copied().collect();
        let stored: BTreeSet<Uuid> = previous.module_bay_types.iter().copied().collect();
        // A duplicate list is passed through so the membership owner reports it.
        (candidate.len() != ids.len() || candidate != stored).then(|| Some(ids.clone()))
    }

    /// One create unit: candidate decision, the insert, the replay and the stored
    /// echo. The single writer wraps it in its own transaction; the bulk writer
    /// wraps each item in a savepoint of the batch transaction.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        module_type: &ModuleType,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ModuleType, AppError> {
        Self::authorize_create_candidate(transaction, module_type, authorize).await?;
        let attributes = resolve_profile_attributes(
            transaction,
            module_type.profile_id,
            module_type.attribute_data.clone(),
        )
        .await?;
        sqlx::query(
            r#"
            INSERT INTO dcim_moduletype (
                id,
                custom_field_data,
                manufacturer_id,
                model,
                part_number,
                weight,
                weight_unit,
                airflow,
                description,
                comments,
                module_count
            )
            VALUES (
                $1, COALESCE($2, '{}'::jsonb), $3, $4, $5,
                $6, $7, $8, $9, $10,
                0
            )
            "#,
        )
        .bind(module_type.id)
        .bind(module_type.custom_fields.clone())
        .bind(module_type.manufacturer_id)
        .bind(&module_type.model)
        .bind(module_type.part_number.as_deref().unwrap_or(""))
        .bind(module_type.weight)
        .bind(module_type.weight_unit.as_deref())
        .bind(module_type.airflow.as_deref())
        .bind(module_type.description.as_deref().unwrap_or(""))
        .bind(module_type.comments.as_deref().unwrap_or(""))
        .execute(&mut **transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        sqlx::query("UPDATE dcim_moduletype SET cooling_method=$2,end_of_life=$3,profile_id=$4,attribute_data=$5 WHERE id=$1")
            .bind(module_type.id)
            .bind(&module_type.cooling_method)
            .bind(module_type.end_of_life)
            .bind(module_type.profile_id)
            .bind(attributes)
            .execute(&mut **transaction)
            .await
            .map_err(classify_sqlx_error_owned)?;
        let bay_types = Some(module_type.module_bay_types.clone());
        let new_bay_types = super::module_bay_membership::replace(
            transaction,
            super::module_bay_membership::ModuleBayCategoryOwner::ModuleType,
            module_type.id,
            &[],
            Some(&bay_types),
            authorize,
        )
        .await?;
        // The insert and its FK waits can outlive the first decisions; replay the
        // stored identity and the attached references before the savepoint is
        // released. The exact added set is the payload's set for a create.
        if let Some(new_bay_types) = &new_bay_types {
            new_bay_types.replay(transaction, authorize).await?;
        }
        Self::authorize_create_candidate(transaction, module_type, authorize).await?;
        Self::stored_row(transaction, module_type.id)
            .await?
            .ok_or_else(|| AppError::Database("Created module type disappeared".to_string()))
    }

    pub async fn bulk_create(
        &self,
        items: &[ModuleType],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Vec<Result<ModuleType, AppError>>, AppError> {
        let mut results = Vec::with_capacity(items.len());
        let mut persisted: Vec<ModuleType> = Vec::new();

        // One batch transaction and one graph lock, with one savepoint per item: a
        // refused or failed item rolls back alone while the others still commit.
        let mut transaction = self.begin_mutation().await?;
        super::super::bulk_insert::prepare(&mut transaction).await?;

        for item in items {
            // A payload-only refusal stays per-item and never opens a savepoint.
            if let Err(error) = crate::inventory::domain::dcim::cooling::validate_cooling_method(
                item.cooling_method.as_deref(),
            ) {
                results.push(Err(error));
                continue;
            }
            let mut savepoint = transaction.begin().await.map_err(|error| {
                AppError::Database(format!("Failed to open savepoint: {error}"))
            })?;
            match Self::create_in_transaction(&mut savepoint, item, authorize).await {
                Ok(record) => {
                    savepoint.commit().await.map_err(|error| {
                        AppError::Database(format!("Failed to release savepoint: {error}"))
                    })?;
                    // The echo is rebuilt after the final replay below, so no value
                    // rendered before a later wait is returned as current.
                    results.push(Ok(record));
                    persisted.push(item.clone());
                }
                Err(error) => {
                    savepoint.rollback().await.map_err(|rollback_error| {
                        AppError::Database(format!(
                            "Failed to roll back savepoint: {rollback_error}"
                        ))
                    })?;
                    results.push(Err(error));
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's reference lock, so the current authority of the
        // whole batch must be re-decided after that wait. A failure here rolls back
        // the owning transaction instead of persisting a stale decision.
        for item in &persisted {
            Self::authorize_create_candidate(&mut transaction, item, authorize).await?;
        }
        for result in &mut results {
            if let Ok(record) = result {
                *record = Self::stored_row(&mut transaction, record.id)
                    .await?
                    .ok_or_else(|| {
                        AppError::Database("Bulk-created module type disappeared".to_string())
                    })?;
            }
        }

        transaction.commit().await?;
        Ok(results)
    }

    pub async fn update(
        &self,
        id: Uuid,
        changes: &UpdateModuleType,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ModuleType>, AppError> {
        crate::inventory::domain::dcim::cooling::validate_cooling_method(
            changes.cooling_method.as_ref().and_then(|v| v.as_deref()),
        )?;
        if changes
            .model
            .as_ref()
            .is_some_and(|v| v.trim().is_empty() || v.chars().count() > 100)
        {
            return Err(AppError::Validation(
                "model must contain 1 to 100 characters".into(),
            ));
        }
        if changes
            .description
            .as_ref()
            .is_some_and(|v| v.chars().count() > 200)
        {
            return Err(AppError::Validation(
                "description must be at most 200 characters".into(),
            ));
        }
        if changes
            .custom_fields
            .as_ref()
            .is_some_and(|v| !v.is_object())
        {
            return Err(AppError::Validation(
                "custom_fields must be an object".into(),
            ));
        }
        if changes
            .weight
            .flatten()
            .is_some_and(|v| !v.is_finite() || v < 0.0)
        {
            return Err(AppError::Validation(
                "weight must be a finite nonnegative number".into(),
            ));
        }
        for (field, value) in [
            ("part_number", changes.part_number.as_deref()),
            (
                "weight_unit",
                changes.weight_unit.as_ref().and_then(|v| v.as_deref()),
            ),
            (
                "airflow",
                changes.airflow.as_ref().and_then(|v| v.as_deref()),
            ),
        ] {
            if value.is_some_and(|v| v.chars().count() > 50) {
                return Err(AppError::Validation(format!(
                    "{field} must be at most 50 characters"
                )));
            }
        }
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        let Some(previous) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked preimage. Update needs its
        // own action only; the changed references are decided separately below.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                module_type_policy_attributes(),
            )
            .await?;
        Self::authorize_changed_references(&mut transaction, authorize, &previous, changes).await?;
        if changes.profile_id.is_some() || changes.attribute_data.is_some() {
            // Resolve omitted profile/attributes from the locked stored row,
            // never from an earlier route snapshot. Graph ownership excludes
            // profile DELETE before either this type or its profile is locked.
            let profile_id = changes.profile_id.unwrap_or(previous.profile_id);
            let attributes = changes
                .attribute_data
                .clone()
                .unwrap_or_else(|| previous.attribute_data.clone());
            let attributes =
                resolve_profile_attributes(&mut transaction, profile_id, attributes).await?;
            sqlx::query("UPDATE dcim_moduletype SET profile_id=$2,attribute_data=$3 WHERE id=$1")
                .bind(id)
                .bind(profile_id)
                .bind(attributes)
                .execute(&mut *transaction)
                .await
                .map_err(classify_sqlx_error_owned)?;
        }
        sqlx::query("UPDATE dcim_moduletype SET manufacturer_id=COALESCE($2,manufacturer_id),model=COALESCE($3,model),part_number=COALESCE($4,part_number),weight=CASE WHEN $5 THEN $6 ELSE weight END,weight_unit=CASE WHEN $7 THEN $8 ELSE weight_unit END,airflow=CASE WHEN $9 THEN $10 ELSE airflow END,description=COALESCE($11,description),comments=COALESCE($12,comments),custom_field_data=custom_field_data || COALESCE($13,'{}'::jsonb) WHERE id=$1")
            .bind(id).bind(changes.manufacturer_id).bind(&changes.model).bind(&changes.part_number)
            .bind(changes.weight.is_some()).bind(changes.weight.flatten())
            .bind(changes.weight_unit.is_some()).bind(changes.weight_unit.as_ref().and_then(|v|v.as_deref()))
            .bind(changes.airflow.is_some()).bind(changes.airflow.as_ref().and_then(|v|v.as_deref()))
            .bind(&changes.description).bind(&changes.comments).bind(&changes.custom_fields)
            .execute(&mut *transaction).await.map_err(classify_sqlx_error_owned)?;
        let bay_type_patch = Self::module_bay_type_patch(&previous, changes);
        let new_bay_types = super::module_bay_membership::replace(
            &mut transaction,
            super::module_bay_membership::ModuleBayCategoryOwner::ModuleType,
            id,
            &previous.module_bay_types,
            bay_type_patch.as_ref(),
            authorize,
        )
        .await?;
        sqlx::query("UPDATE dcim_moduletype SET cooling_method=CASE WHEN $2 THEN $3 ELSE cooling_method END,end_of_life=CASE WHEN $4 THEN $5 ELSE end_of_life END WHERE id=$1")
            .bind(id).bind(changes.cooling_method.is_some()).bind(changes.cooling_method.as_ref().and_then(|v|v.as_deref()))
            .bind(changes.end_of_life.is_some()).bind(changes.end_of_life.flatten()).execute(&mut *transaction).await.map_err(classify_sqlx_error_owned)?;
        crate::secrets::application::SecretFieldIntentService::new(std::sync::Arc::new(
            crate::secrets::infrastructure::SqlxSecretRepository::new(self.pool.clone()),
        ))
        .apply_intents_in_transaction(&mut transaction, inputs)
        .await?;
        // Replay the exact newly attached categories, then the object decision,
        // immediately before commit; the write may have waited on a row lock.
        if let Some(new_bay_types) = &new_bay_types {
            new_bay_types.replay(&mut transaction, authorize).await?;
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                module_type_policy_attributes(),
            )
            .await?;
        let stored = Self::stored_row(&mut transaction, id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    fn parse_module_type_row(row: &PgRow) -> Result<ModuleType, AppError> {
        Ok(ModuleType {
            profile_id: row.try_get("profile_id")?,
            attribute_data: row.try_get("attribute_data")?,
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read module type id: {}", e)))?,
            manufacturer_id: row.try_get("manufacturer_id").map_err(|e| {
                AppError::Database(format!("Failed to read module type manufacturer_id: {}", e))
            })?,
            model: row.try_get("model").map_err(|e| {
                AppError::Database(format!("Failed to read module type model: {}", e))
            })?,
            part_number: row
                .try_get::<Option<String>, _>("part_number")
                .map_err(crate::errors::classify_sqlx_error_owned)?
                .filter(|s| !s.is_empty()),
            // NUMERIC in the schema, f64 here: without the projection cast this
            // read always failed and `.ok()` hid it as an absent weight.
            weight: row.try_get::<Option<f64>, _>("weight").map_err(|e| {
                AppError::Database(format!("Failed to read module type weight: {e}"))
            })?,
            weight_unit: row
                .try_get::<Option<String>, _>("weight_unit")
                .map_err(crate::errors::classify_sqlx_error_owned)?,
            airflow: row.try_get::<Option<String>, _>("airflow")?,
            cooling_method: row.try_get("cooling_method")?,
            end_of_life: row.try_get("end_of_life")?,
            cooling_intake_template_count: row.try_get("cooling_intake_template_count")?,
            cooling_outflow_template_count: row.try_get("cooling_outflow_template_count")?,
            description: row
                .try_get::<Option<String>, _>("description")
                .map_err(crate::errors::classify_sqlx_error_owned)?
                .filter(|s| !s.is_empty()),
            comments: row
                .try_get::<Option<String>, _>("comments")
                .map_err(crate::errors::classify_sqlx_error_owned)?
                .filter(|s| !s.is_empty()),
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .map_err(crate::errors::classify_sqlx_error_owned)?,
            module_bay_types: row.try_get("module_bay_types")?,
        })
    }
}

impl ModuleTypeRepository for SqlxModuleTypeRepository {
    async fn get_visible_by_id(
        &self,
        module_type_id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ModuleType>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(
            &mut connection,
            module_type_id,
            (!visibility.is_always()).then_some(visibility),
        )
        .await
    }

    async fn list_paginated(
        &self,
        manufacturer_ids: &[Uuid],
        search: Option<String>,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
        visibility: &VisibilityPredicate,
    ) -> Result<(Vec<ModuleType>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;
        let visibility = (!visibility.is_always()).then_some(visibility);

        let mut builder = QueryBuilder::new("");
        Self::push_projection(&mut builder, true);
        push_module_type_filters(
            &mut builder,
            manufacturer_ids,
            search.as_deref(),
            visibility,
        );
        push_order_by(&mut builder, MODULE_TYPE_COLUMNS, sort.as_ref(), "model");
        builder.push(", t.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list module types: {}", e)))?;

        let total = match rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| {
                AppError::Database(format!("Failed to read module type total_count: {}", e))
            })? {
            Some(total) => total,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count = QueryBuilder::new("SELECT COUNT(*) FROM dcim_moduletype t");
                push_module_type_filters(
                    &mut count,
                    manufacturer_ids,
                    search.as_deref(),
                    visibility,
                );
                count
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|e| {
                        AppError::Database(format!("Failed to count module types: {}", e))
                    })?
            }
        };

        let items = rows
            .iter()
            .map(Self::parse_module_type_row)
            .collect::<Result<Vec<ModuleType>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        module_type: &ModuleType,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ModuleType, AppError> {
        crate::inventory::domain::dcim::cooling::validate_cooling_method(
            module_type.cooling_method.as_deref(),
        )?;
        let mut transaction = self.begin_mutation().await?;
        let stored = Self::create_in_transaction(&mut transaction, module_type, authorize).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn delete(
        &self,
        module_type_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        // Delete authority is decided on the requested identity inside the write
        // transaction, before the shared guard scans the graph.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                module_type_id,
                module_type_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove; a missing row keeps
        // the established 404 contract.
        if Self::lock_preimage(&mut transaction, module_type_id)
            .await?
            .is_none()
        {
            return Err(AppError::NotFound("Module type not found".to_string()));
        }
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_moduletype",
            module_type_id,
        )
        .await?;
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                module_type_id,
                module_type_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

async fn resolve_profile_attributes(
    tx: &mut Transaction<'_, Postgres>,
    profile_id: Option<Uuid>,
    attributes: Option<serde_json::Value>,
) -> Result<Option<serde_json::Value>, AppError> {
    let Some(id) = profile_id else {
        return Ok(None);
    };
    // Share-lock the profile until the entity commit so a concurrent schema
    // change or deletion cannot race this validation.
    let (schema,): (Option<serde_json::Value>,) =
        sqlx::query_as("SELECT schema FROM dcim_moduletypeprofile WHERE id=$1 FOR SHARE")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or_else(|| AppError::Validation("profile_id does not exist".into()))?;
    let schema = schema.filter(|value| value.as_object().is_none_or(|object| !object.is_empty()));
    if schema.is_none() {
        return Ok(None);
    }
    crate::inventory::domain::dcim::module_type_profile::validate_profile_attributes(
        schema.as_ref(),
        attributes.as_ref(),
    )?;
    Ok(attributes)
}

fn push_module_type_filters(
    builder: &mut QueryBuilder<Postgres>,
    manufacturer_ids: &[Uuid],
    search: Option<&str>,
    visibility: Option<&VisibilityPredicate>,
) {
    let mut where_state = WhereState::new();
    if let Some(predicate) = visibility {
        where_state.and(builder);
        push_visibility_expr(builder, predicate, &MODULE_TYPE_VISIBILITY_COLUMNS);
    }
    push_search_ilike(
        builder,
        &mut where_state,
        &[
            "t.model",
            "t.part_number",
            "t.weight",
            "t.weight_unit",
            "t.airflow",
            "t.description",
            "t.comments",
        ],
        search,
    );
    push_uuid_in(
        builder,
        &mut where_state,
        "t.manufacturer_id",
        manufacturer_ids,
    );
}
