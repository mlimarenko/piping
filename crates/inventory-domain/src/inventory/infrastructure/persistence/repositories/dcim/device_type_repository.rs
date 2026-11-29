use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Transaction};
use std::sync::Arc;
use uuid::Uuid;

use super::super::super::list_query::{ListColumn, push_uuid_in};
use super::super::repository::{DeviceTypeChanges, DeviceTypeReadScope, DeviceTypeRepository};
use super::manufacturer_repository::{MANUFACTURER_CONTENT_TYPE, manufacturer_policy_projection};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::custom_fields::application::custom_field_value_service::stored_custom_fields_match_base;
use crate::custom_fields::domain::ApplicabilitySqlSubject;
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::inventory::domain::{DeviceType, DeviceTypeListView};
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::shared::list_query::WhereState;
use crate::shared::list_query::{ListOrdering, push_list_ordering};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

/// Canonical content-type token of a device type row.
pub const DEVICE_TYPE_CONTENT_TYPE: &str = "dcim.devicetype";

/// Canonical content-type token of an attached cooling intake template — the
/// child class its own `Read` scope is compiled for.
pub const COOLING_INTAKE_TEMPLATE_CONTENT_TYPE: &str = "dcim.coolingintaketemplate";

/// Canonical content-type token of an attached cooling outflow template.
pub const COOLING_OUTFLOW_TEMPLATE_CONTENT_TYPE: &str = "dcim.coolingoutflowtemplate";

pub const DEVICE_TYPE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("model", "dt.model", "name"),
    // The sort key is the rendered label, not the joined column: a manufacturer
    // the caller may not read contributes `NULL`, so ordering never compares a
    // name the caller cannot see.
    ListColumn::fk_filter(
        "manufacturer",
        "manufacturer_name",
        "manufacturer_id",
        "dt.manufacturer_id",
        "Manufacturers",
        "inventory.resources.fields.manufacturer",
    ),
];

#[derive(Clone)]
pub struct SqlxDeviceTypeRepository {
    pool: PgPool,
}

/// The one projection `parse_device_type_row` understands; the float8 casts are
/// load-bearing (NUMERIC does not decode into f64).
///
/// Both derived counts are correlated subqueries under their child class's own
/// predicate: an absent child read scope counts every attached template (the
/// internal metadata contract), `Never` counts none and a partial predicate
/// counts the visible subset. The child alias is `t`, the one alias the
/// canonical visibility renderer emits columns for.
const ROW_COLUMNS: &str = "dt.id, dt.external_id, dt.manufacturer_id, dt.model, dt.slug, \
     dt.default_platform_id, dt.part_number, dt.u_height::float8 AS u_height, dt.is_full_depth, \
     dt.subdevice_role, dt.airflow, dt.weight::float8 AS weight, dt.weight_unit, dt.front_image, \
     dt.rear_image, dt.description, dt.comments, dt.tags, dt.custom_field_data, \
     dt.piping_synced_at, dt.cooling_method, dt.end_of_life";

impl SqlxDeviceTypeRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Push the two derived counts of one device-type row.
    fn push_row_projection(
        builder: &mut QueryBuilder<Postgres>,
        scope: &DeviceTypeReadScope,
    ) -> Result<(), AppError> {
        builder.push("SELECT ").push(ROW_COLUMNS).push(", ");
        Self::push_template_count(
            builder,
            "dcim_coolingintaketemplate",
            COOLING_INTAKE_TEMPLATE_CONTENT_TYPE,
            scope.intake_templates.as_ref(),
        )?;
        builder.push(" AS cooling_intake_template_count, ");
        Self::push_template_count(
            builder,
            "dcim_coolingoutflowtemplate",
            COOLING_OUTFLOW_TEMPLATE_CONTENT_TYPE,
            scope.outflow_templates.as_ref(),
        )?;
        builder.push(" AS cooling_outflow_template_count");
        Ok(())
    }

    /// Render one canonical row predicate through the shared owner while the
    /// outer query keeps its own alias: the renderer emits columns under `t`, so
    /// the scoped row is a correlated `EXISTS` over `t` instead of a second
    /// column map. Never widening and never a refused parent read.
    fn push_scoped_row(
        builder: &mut QueryBuilder<Postgres>,
        table: &'static str,
        token: &'static str,
        outer_id: &'static str,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        let definition = content_type::by_token(token)
            .ok_or_else(|| AppError::Internal(format!("{token} content type is not registered")))?;
        builder
            .push("EXISTS (SELECT 1 FROM ")
            .push(table)
            .push(" t WHERE t.id = ")
            .push(outer_id)
            .push(" AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(")");
        Ok(())
    }

    /// Append one child count. The table and token are compile-time literals of
    /// this repository; only the predicate is caller-derived and it is rendered
    /// by the shared canonical visibility owner.
    fn push_template_count(
        builder: &mut QueryBuilder<Postgres>,
        table: &'static str,
        token: &'static str,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        builder
            .push("(SELECT COUNT(*) FROM ")
            .push(table)
            .push(" c WHERE c.device_type_id = dt.id");
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_scoped_row(builder, table, token, "c.id", predicate)?;
        }
        builder.push(")");
        Ok(())
    }

    /// Push the hydrated manufacturer label. A manufacturer the caller may not
    /// read contributes no label while its structural `manufacturer_id` and the
    /// device-type row stay visible; the rendered column is also the sort key.
    fn push_manufacturer_label(
        builder: &mut QueryBuilder<Postgres>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let Some(predicate) = visibility else {
            builder.push("m.name AS manufacturer_name");
            return Ok(());
        };
        builder.push("CASE WHEN ");
        Self::push_scoped_row(
            builder,
            "dcim_manufacturer",
            MANUFACTURER_CONTENT_TYPE,
            "dt.manufacturer_id",
            predicate,
        )?;
        builder.push(" THEN m.name ELSE NULL END AS manufacturer_name");
        Ok(())
    }

    /// The filtered candidate set shared by the page and its total. The row
    /// scope and every query filter participate, so a page, its total and an
    /// empty page all describe the same visible set.
    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        search: Option<&str>,
        manufacturer_id: &[Uuid],
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let mut where_state = WhereState::new();
        if let Some(search_term) = search {
            where_state.and(builder);
            builder.push("dt.model ILIKE ");
            builder.push_bind(search_term.to_owned());
        }
        push_uuid_in(
            builder,
            &mut where_state,
            "dt.manufacturer_id",
            manufacturer_id,
        );
        if let Some(predicate) = visibility {
            where_state.and(builder);
            Self::push_scoped_row(
                builder,
                "dcim_devicetype",
                DEVICE_TYPE_CONTENT_TYPE,
                "dt.id",
                predicate,
            )?;
        }
        Ok(())
    }

    /// Parse one device-type row. Every SELECT feeding this parser carries the
    /// same column set with `u_height`/`weight` cast to float8 — NUMERIC does
    /// not decode into f64, and under the old `.ok()` reads that meant every
    /// device type answered u_height 1.0 and weight None regardless of the
    /// stored values. Typed reads make that class of drift loud instead.
    fn parse_device_type_row(row: &PgRow) -> Result<DeviceType, AppError> {
        Ok(DeviceType {
            id: col(row, "id")?,
            external_id: col(row, "external_id")?,
            manufacturer_id: col(row, "manufacturer_id")?,
            model: col(row, "model")?,
            slug: col(row, "slug")?,
            default_platform_id: col(row, "default_platform_id")?,
            part_number: col(row, "part_number")?,
            u_height: col(row, "u_height")?,
            is_full_depth: col(row, "is_full_depth")?,
            subdevice_role: col(row, "subdevice_role")?,
            airflow: col(row, "airflow")?,
            cooling_method: col(row, "cooling_method")?,
            end_of_life: col(row, "end_of_life")?,
            cooling_intake_template_count: col(row, "cooling_intake_template_count")?,
            cooling_outflow_template_count: col(row, "cooling_outflow_template_count")?,
            weight: col(row, "weight")?,
            weight_unit: col(row, "weight_unit")?,
            front_image: col(row, "front_image")?,
            rear_image: col(row, "rear_image")?,
            description: col(row, "description")?,
            comments: col(row, "comments")?,
            tags: col(row, "tags")?,
            custom_fields: col(row, "custom_field_data")?,
            piping_synced_at: col(row, "piping_synced_at")?,
        })
    }
}

impl DeviceTypeRepository for SqlxDeviceTypeRepository {
    async fn get_by_id(
        &self,
        device_type_id: Uuid,
        scope: &DeviceTypeReadScope,
    ) -> Result<Option<DeviceType>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_row_projection(&mut builder, scope)?;
        builder.push(" FROM dcim_devicetype dt WHERE dt.id = ");
        builder.push_bind(device_type_id);
        if let Some(predicate) = scope.rows.as_ref() {
            builder.push(" AND ");
            Self::push_scoped_row(
                &mut builder,
                "dcim_devicetype",
                DEVICE_TYPE_CONTENT_TYPE,
                "dt.id",
                predicate,
            )?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load device type: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_device_type_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
        manufacturer_id: &[Uuid],
        scope: &DeviceTypeReadScope,
    ) -> Result<(Vec<DeviceType>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_row_projection(&mut builder, scope)?;
        builder.push(" FROM dcim_devicetype dt");
        Self::push_list_filters(&mut builder, search, manufacturer_id, scope.rows.as_ref())?;
        builder.push(" ORDER BY dt.model COLLATE public.natural_sort ASC NULLS LAST, dt.id ASC");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list device types: {}", e)))?;
        let items = rows
            .iter()
            .map(Self::parse_device_type_row)
            .collect::<Result<Vec<DeviceType>, AppError>>()?;

        // The total always counts the same filtered set as the page, never the
        // unfiltered table.
        let mut count = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_devicetype dt");
        Self::push_list_filters(&mut count, search, manufacturer_id, scope.rows.as_ref())?;
        let total = count
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await?;
        Ok((items, total))
    }

    async fn list_hydrated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
        manufacturer_id: &[Uuid],
        ordering: Option<ListOrdering>,
        scope: &DeviceTypeReadScope,
    ) -> Result<(Vec<DeviceTypeListView>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_row_projection(&mut builder, scope)?;
        builder.push(", ");
        Self::push_manufacturer_label(&mut builder, scope.manufacturer_label.as_ref())?;
        builder.push(
            ", COUNT(*) OVER() AS total_count \
             FROM dcim_devicetype dt \
             LEFT JOIN dcim_manufacturer m ON m.id = dt.manufacturer_id ",
        );

        Self::push_list_filters(&mut builder, search, manufacturer_id, scope.rows.as_ref())?;

        if let Some(ordering) = &ordering {
            push_list_ordering(
                &mut builder,
                ordering,
                "dt.custom_field_data",
                ApplicabilitySqlSubject::Other,
                "dt.id",
                &[],
                |builder| {
                    builder.push("TRUE");
                    Ok(())
                },
            )?;
        } else {
            builder
                .push(" ORDER BY dt.model COLLATE public.natural_sort ASC NULLS LAST, dt.id ASC");
        }
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!("Failed to list device types hydrated: {}", e))
        })?;

        let total: i64 = match rows.first() {
            Some(row) => col(row, "total_count")?,
            None => {
                // The empty page must report the same filtered total, never the
                // unfiltered row count.
                let mut count =
                    QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_devicetype dt");
                Self::push_list_filters(&mut count, search, manufacturer_id, scope.rows.as_ref())?;
                count
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await?
            }
        };

        let items = rows
            .iter()
            .map(|row| {
                Ok(DeviceTypeListView {
                    record: Self::parse_device_type_row(row)?,
                    manufacturer_name: col(row, "manufacturer_name")?,
                })
            })
            .collect::<Result<Vec<DeviceTypeListView>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        device_type: &DeviceType,
        inputs: Vec<ApplySecretFieldIntentInput>,
        scope: &DeviceTypeReadScope,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<DeviceType, AppError> {
        self.create_with_secret_intents(device_type, inputs, scope, authorize)
            .await
    }

    async fn update(
        &self,
        device_type_id: Uuid,
        changes: &DeviceTypeChanges,
        inputs: Vec<ApplySecretFieldIntentInput>,
        scope: &DeviceTypeReadScope,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<DeviceType, AppError> {
        self.update_with_secret_intents(device_type_id, changes, inputs, scope, authorize)
            .await
    }

    async fn delete(
        &self,
        device_type_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        self.delete_with_authority(device_type_id, authorize).await
    }
}

impl SqlxDeviceTypeRepository {
    /// The one canonical device-type write transaction. Isolation and the shared
    /// membership/graph/field-catalog locks match every other native Inventory
    /// writer, so the request decides against authority that is current when its
    /// row and intent locks are granted.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    async fn locked_original(
        transaction: &mut Transaction<'_, Postgres>,
        device_type_id: Uuid,
        scope: &DeviceTypeReadScope,
    ) -> Result<DeviceType, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("");
        Self::push_row_projection(&mut query, scope)?;
        query.push(" FROM dcim_devicetype dt WHERE dt.id = ");
        query.push_bind(device_type_id);
        query.push(" FOR UPDATE");
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock device type: {}", e)))?
            .ok_or_else(|| AppError::NotFound("Device type not found".to_string()))?;
        Self::parse_device_type_row(&row)
    }

    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        device_type_id: Uuid,
        scope: &DeviceTypeReadScope,
    ) -> Result<DeviceType, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("");
        Self::push_row_projection(&mut query, scope)?;
        query.push(" FROM dcim_devicetype dt WHERE dt.id = ");
        query.push_bind(device_type_id);
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to reload device type: {}", e)))?
            .ok_or_else(|| AppError::NotFound("Device type not found".to_string()))?;
        Self::parse_device_type_row(&row)
    }

    /// The exact policy projection: `dcim.devicetype` is a registered coarse
    /// public type, so its closed projection is the `object_type` discriminator
    /// and the registry declares no additional attribute keys. Both the locked
    /// original and the effective row project identically.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": DEVICE_TYPE_CONTENT_TYPE })
    }

    /// Lock and existence-check one actual manufacturer reference, then decide
    /// `Read` on its canonical persisted projection. The lock keeps the target
    /// row alive until commit.
    async fn authorize_manufacturer_reference(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        manufacturer_id: Uuid,
    ) -> Result<(), AppError> {
        let exists: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM dcim_manufacturer WHERE id = $1 FOR SHARE")
                .bind(manufacturer_id)
                .fetch_optional(&mut **transaction)
                .await
                .map_err(crate::errors::classify_sqlx_error_owned)?;
        if exists.is_none() {
            return Err(AppError::Validation(
                "manufacturer_id reference does not exist".to_string(),
            ));
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Read,
                manufacturer_id,
                manufacturer_policy_projection(),
            )
            .await
    }

    pub async fn create_with_secret_intents(
        &self,
        device_type: &DeviceType,
        inputs: Vec<ApplySecretFieldIntentInput>,
        scope: &DeviceTypeReadScope,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<DeviceType, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        crate::inventory::domain::dcim::cooling::validate_cooling_method(
            device_type.cooling_method.as_deref(),
        )?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        // The newly attached manufacturer is an actual reference decision of
        // this candidate, so it is decided before any row exists.
        Self::authorize_manufacturer_reference(
            &mut transaction,
            authorize,
            device_type.manufacturer_id,
        )
        .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                device_type.id,
                Self::projection(),
            )
            .await?;
        sqlx::query(
            r#"
            INSERT INTO dcim_devicetype (
                id,
                custom_field_data,
                manufacturer_id,
                model,
                slug,
                part_number,
                u_height,
                is_full_depth,
                subdevice_role,
                airflow,
                weight,
                weight_unit,
                front_image,
                rear_image,
                description,
                comments,
                default_platform_id,
                console_port_template_count,
                console_server_port_template_count,
                power_port_template_count,
                power_outlet_template_count,
                interface_template_count,
                front_port_template_count,
                rear_port_template_count,
                device_bay_template_count,
                module_bay_template_count,
                inventory_item_template_count,
                exclude_from_utilization,
                device_count,
                tags,
                external_id,
                piping_synced_at, cooling_method, end_of_life
            )
            VALUES (
                $1, COALESCE($2, '{}'::jsonb), $3, $4, $5,
                $6, $7, $8, $9, $10,
                $11, $12, $13, $14, $15,
                $16, $17, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, false, 0,
                $18, $19, $20, $21, $22
            )
            "#,
        )
        .bind(device_type.id)
        .bind(device_type.custom_fields.clone())
        .bind(device_type.manufacturer_id)
        .bind(&device_type.model)
        .bind(&device_type.slug)
        .bind(device_type.part_number.as_deref().unwrap_or(""))
        .bind(device_type.u_height)
        .bind(device_type.is_full_depth)
        .bind(device_type.subdevice_role.as_deref())
        .bind(device_type.airflow.as_deref())
        .bind(device_type.weight)
        .bind(device_type.weight_unit.as_deref())
        .bind(device_type.front_image.as_deref().unwrap_or(""))
        .bind(device_type.rear_image.as_deref().unwrap_or(""))
        .bind(device_type.description.as_deref().unwrap_or(""))
        .bind(device_type.comments.as_deref().unwrap_or(""))
        .bind(device_type.default_platform_id)
        .bind(&device_type.tags)
        .bind(device_type.external_id)
        .bind(device_type.piping_synced_at)
        .bind(&device_type.cooling_method)
        .bind(device_type.end_of_life)
        .execute(&mut *transaction)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        // Replay after the SQL and before the commit: authority committed while
        // this request waited must be observed, and a refusal rolls the row back.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                device_type.id,
                Self::projection(),
            )
            .await?;
        Self::authorize_manufacturer_reference(
            &mut transaction,
            authorize,
            device_type.manufacturer_id,
        )
        .await?;
        let stored = Self::stored_row(&mut transaction, device_type.id, scope).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    pub async fn update_with_secret_intents(
        &self,
        device_type_id: Uuid,
        changes: &DeviceTypeChanges,
        inputs: Vec<ApplySecretFieldIntentInput>,
        scope: &DeviceTypeReadScope,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<DeviceType, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        let original = Self::locked_original(&mut transaction, device_type_id, scope).await?;
        let candidate = changes.apply_to(&original);
        crate::inventory::domain::dcim::cooling::validate_cooling_method(
            candidate.cooling_method.as_deref(),
        )?;
        // Only a newly attached manufacturer is an actual reference decision:
        // the stored value the payload does not change needs no new right.
        let attaches_manufacturer = candidate.manufacturer_id != original.manufacturer_id;
        if attaches_manufacturer {
            Self::authorize_manufacturer_reference(
                &mut transaction,
                authorize,
                candidate.manufacturer_id,
            )
            .await?;
        }
        // The locked original and the effective row share this closed projection,
        // so one decision on the locked row covers both before the SQL.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                device_type_id,
                Self::projection(),
            )
            .await?;
        // Authority is decided on the locked row; only then may a stale
        // custom-field merge be refused. The base and the locked map must name
        // the same stored value, otherwise a concurrent writer's value — or its
        // secret reference — would be overwritten below.
        if changes.custom_fields.is_some() {
            let base = changes.custom_fields_base.as_ref().ok_or_else(|| {
                AppError::Internal(
                    "Device type custom-field write requires the validated base".into(),
                )
            })?;
            if !stored_custom_fields_match_base(original.custom_fields.as_ref(), base) {
                return Err(AppError::Conflict(
                    "Device type custom fields changed since they were validated; retry the update"
                        .to_string(),
                ));
            }
        }
        // The payload edits only its own columns. Tags, the default platform, the
        // physical metadata and the import watermark belong to other owners and
        // are never reset here.
        let result = sqlx::query(
            r#"
            UPDATE dcim_devicetype
            SET manufacturer_id = $2,
                model = $3,
                slug = $4,
                description = $5,
                comments = $6,
                cooling_method = $7,
                end_of_life = $8,
                custom_field_data = COALESCE($9, custom_field_data)
            WHERE id = $1
            "#,
        )
        .bind(device_type_id)
        .bind(candidate.manufacturer_id)
        .bind(&candidate.model)
        .bind(&candidate.slug)
        .bind(candidate.description.as_deref().unwrap_or(""))
        .bind(candidate.comments.as_deref().unwrap_or(""))
        .bind(candidate.cooling_method.as_deref())
        .bind(candidate.end_of_life)
        .bind(candidate.custom_fields.clone())
        .execute(&mut *transaction)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Device type not found".to_string()));
        }
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                device_type_id,
                Self::projection(),
            )
            .await?;
        if attaches_manufacturer {
            Self::authorize_manufacturer_reference(
                &mut transaction,
                authorize,
                candidate.manufacturer_id,
            )
            .await?;
        }
        let stored = Self::stored_row(&mut transaction, device_type_id, scope).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn delete_with_authority(
        &self,
        device_type_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The locked preimage proves existence and owns the row lock; the delete
        // response renders no representation.
        Self::locked_original(
            &mut transaction,
            device_type_id,
            &DeviceTypeReadScope::default(),
        )
        .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                device_type_id,
                Self::projection(),
            )
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_devicetype",
            device_type_id,
        )
        .await?;
        // The guard scans and locks consumers after the first decision;
        // re-authorize the locked original immediately before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                device_type_id,
                Self::projection(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}
