use std::sync::Arc;

use serde_json::json;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;

use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use crate::errors::AppError;
use crate::inventory::domain::VirtualDeviceContext;
use crate::shared::list_query::{
    FilterKind, ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_string_in,
    push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

pub const VIRTUAL_DEVICE_CONTEXT_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "name",
        "name",
        "inventory.virtualDeviceContexts.columns.name",
    ),
    ListColumn::enum_filter(
        "status",
        "status",
        "status",
        "inventory.virtualDeviceContexts.columns.status",
    ),
    ListColumn::sortable(
        "identifier",
        "identifier",
        "inventory.virtualDeviceContexts.columns.identifier",
    ),
    ListColumn::fk_filter(
        "device_id",
        "device_id",
        "device_id",
        "device_id",
        "devices",
        "inventory.virtualDeviceContexts.columns.device",
    ),
    ListColumn::fk_filter(
        "primary_ip4_id",
        "primary_ip4_id",
        "primary_ip4_id",
        "primary_ip4_id",
        "ipAddresses",
        "inventory.virtualDeviceContexts.columns.primaryIp4",
    ),
    ListColumn::fk_filter(
        "primary_ip6_id",
        "primary_ip6_id",
        "primary_ip6_id",
        "primary_ip6_id",
        "ipAddresses",
        "inventory.virtualDeviceContexts.columns.primaryIp6",
    ),
    ListColumn::fk_filter(
        "tenant_id",
        "tenant_id",
        "tenant_id",
        "tenant_id",
        "tenants",
        "inventory.virtualDeviceContexts.columns.tenant",
    ),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.virtualDeviceContexts.columns.description",
    ),
    ListColumn::sortable(
        "comments",
        "comments",
        "inventory.virtualDeviceContexts.columns.comments",
    ),
];

/// Canonical content-type token of a virtual device context row.
pub const VDC_CONTENT_TYPE: &str = "dcim.virtualdevicecontext";

#[derive(Debug, Clone, Default)]
pub struct VirtualDeviceContextFilter {
    /// The caller's typed Inventory row predicate. `None` means the request is
    /// unrestricted; `Some(Never)` hides every row.
    pub visibility: Option<VisibilityPredicate>,
    /// Label scope of the primary-IP projections. A hidden IP row withholds the
    /// label only; the stored pointer ids stay structural.
    pub ip_address_visibility: Option<VisibilityPredicate>,
    pub search: Option<String>,
    pub status: Vec<String>,
    pub device_id: Vec<Uuid>,
    pub primary_ip4_id: Vec<Uuid>,
    pub primary_ip6_id: Vec<Uuid>,
    pub tenant_id: Vec<Uuid>,
    pub sort: Option<SortSpec>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait VirtualDeviceContextRepository: Send + Sync {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<VirtualDeviceContext>, AppError>;
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: VirtualDeviceContextFilter,
    ) -> Result<(Vec<VirtualDeviceContext>, i64), AppError>;
    /// Canonical VDC writers: the request's authorizer decides the candidate
    /// (create/update) or the stored row (delete); the stored row is returned so
    /// the response is what was persisted.
    async fn create(
        &self,
        item: &VirtualDeviceContext,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualDeviceContext, AppError>;
    async fn update(
        &self,
        item: &VirtualDeviceContext,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualDeviceContext, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxVirtualDeviceContextRepository {
    pool: PgPool,
}

impl SqlxVirtualDeviceContextRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<VirtualDeviceContext, AppError> {
        Ok(VirtualDeviceContext {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_virtualdevicecontext id: {}",
                    e
                ))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_virtualdevicecontext name: {}",
                    e
                ))
            })?,
            status: row.try_get("status").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_virtualdevicecontext status: {}",
                    e
                ))
            })?,
            identifier: row.try_get("identifier").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_virtualdevicecontext identifier: {}",
                    e
                ))
            })?,
            device_id: row.try_get("device_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_virtualdevicecontext device_id: {}",
                    e
                ))
            })?,
            primary_ip4_id: row.try_get("primary_ip4_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_virtualdevicecontext primary_ip4_id: {}",
                    e
                ))
            })?,
            primary_ip4: row
                .try_get::<Option<String>, _>("primary_ip4")
                .ok()
                .flatten(),
            primary_ip6_id: row.try_get("primary_ip6_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_virtualdevicecontext primary_ip6_id: {}",
                    e
                ))
            })?,
            primary_ip6: row
                .try_get::<Option<String>, _>("primary_ip6")
                .ok()
                .flatten(),
            tenant_id: row.try_get("tenant_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_virtualdevicecontext tenant_id: {}",
                    e
                ))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_virtualdevicecontext description: {}",
                    e
                ))
            })?,
            comments: row.try_get("comments").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_virtualdevicecontext comments: {}",
                    e
                ))
            })?,
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
        })
    }

    fn filter_values<'a>(
        filter: &'a VirtualDeviceContextFilter,
        param: &str,
    ) -> VirtualDeviceContextFilterValues<'a> {
        match param {
            "status" => VirtualDeviceContextFilterValues::Strings(&filter.status),
            "device_id" => VirtualDeviceContextFilterValues::Uuids(&filter.device_id),
            "primary_ip4_id" => VirtualDeviceContextFilterValues::Uuids(&filter.primary_ip4_id),
            "primary_ip6_id" => VirtualDeviceContextFilterValues::Uuids(&filter.primary_ip6_id),
            "tenant_id" => VirtualDeviceContextFilterValues::Uuids(&filter.tenant_id),
            _ => VirtualDeviceContextFilterValues::None,
        }
    }

    fn push_visibility(
        builder: &mut QueryBuilder<Postgres>,
        where_state: &mut WhereState,
        predicate: &VisibilityPredicate,
        outer_id: &str,
    ) -> Result<(), AppError> {
        let definition = content_type::by_token(VDC_CONTENT_TYPE).ok_or_else(|| {
            AppError::Internal("Virtual device context content type is not registered".into())
        })?;
        // `where_state` decides whether the clause needs a leading separator,
        // so a visibility-only request cannot emit `WHERE AND ...`.
        where_state.and(builder);
        builder.push("EXISTS (SELECT 1 FROM dcim_virtualdevicecontext t WHERE t.id = ");
        builder.push(outer_id);
        builder.push(" AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(")");
        Ok(())
    }

    /// One primary-IP label join, scoped by the caller's typed `Read` predicate
    /// for `ipam.ipaddress` through the canonical column projection.
    fn push_label_join(
        builder: &mut QueryBuilder<Postgres>,
        alias: &'static str,
        column: &'static str,
        predicate: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        builder
            .push(" LEFT JOIN ipam_ipaddress ")
            .push(alias)
            .push(" ON ")
            .push(alias)
            .push(".id = vdc.")
            .push(column);
        let Some(predicate) = predicate.filter(|predicate| !predicate.is_always()) else {
            return Ok(());
        };
        let definition = content_type::by_token("ipam.ipaddress").ok_or_else(|| {
            AppError::Internal("IP address content type is not registered".into())
        })?;
        builder
            .push(" AND EXISTS (SELECT 1 FROM ipam_ipaddress t WHERE t.id = ")
            .push(alias)
            .push(".id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(")");
        Ok(())
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        filter: &VirtualDeviceContextFilter,
        outer_id: &str,
    ) -> Result<(), AppError> {
        let has_filter = filter.search.is_some()
            || !filter.status.is_empty()
            || !filter.device_id.is_empty()
            || !filter.primary_ip4_id.is_empty()
            || !filter.primary_ip6_id.is_empty()
            || !filter.tenant_id.is_empty()
            // The typed row scope is a filter of its own: without it an
            // unfiltered GET would return denied rows with an unfiltered total.
            || filter.visibility.is_some();
        if !has_filter {
            return Ok(());
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();
        push_search_ilike(
            builder,
            &mut where_state,
            &["name", "status", "identifier", "description", "comments"],
            filter.search.as_deref(),
        );

        for column in VIRTUAL_DEVICE_CONTEXT_COLUMNS {
            let Some(column_filter) = column.filter else {
                continue;
            };
            match (
                column_filter.kind,
                Self::filter_values(filter, column_filter.param),
            ) {
                (FilterKind::String, VirtualDeviceContextFilterValues::Strings(values)) => {
                    push_string_in(builder, &mut where_state, column_filter.sql, values);
                }
                (FilterKind::Uuid, VirtualDeviceContextFilterValues::Uuids(values)) => {
                    push_uuid_in(builder, &mut where_state, column_filter.sql, values);
                }
                _ => {}
            }
        }
        if let Some(predicate) = filter.visibility.as_ref() {
            Self::push_visibility(builder, &mut where_state, predicate, outer_id)?;
        }
        Ok(())
    }

    async fn count_filtered(&self, filter: &VirtualDeviceContextFilter) -> Result<i64, AppError> {
        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_virtualdevicecontext");
        Self::push_list_filters(&mut builder, filter, "dcim_virtualdevicecontext.id")?;
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to count dcim_virtualdevicecontexts: {}", e))
            })
    }
}

enum VirtualDeviceContextFilterValues<'a> {
    Strings(&'a [String]),
    Uuids(&'a [Uuid]),
    None,
}

impl VirtualDeviceContextRepository for SqlxVirtualDeviceContextRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<VirtualDeviceContext>, AppError> {
        let definition = content_type::by_token(VDC_CONTENT_TYPE).ok_or_else(|| {
            AppError::Internal("Virtual device context content type is not registered".into())
        })?;
        let mut builder = QueryBuilder::<Postgres>::new(
            "SELECT t.id, t.name, t.status, t.identifier, t.device_id, t.primary_ip4_id, \
             NULL::text AS primary_ip4, t.primary_ip6_id, NULL::text AS primary_ip6, \
             t.tenant_id, t.description, t.comments, t.custom_field_data \
             FROM dcim_virtualdevicecontext t WHERE t.id = ",
        );
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(
                &mut builder,
                predicate,
                &object_ref_visibility_columns(definition),
            );
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to load dcim_virtualdevicecontext: {}", e))
            })?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: VirtualDeviceContextFilter,
    ) -> Result<(Vec<VirtualDeviceContext>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new(
            r#"
            SELECT id, name, status, identifier, device_id, primary_ip4_id, primary_ip4,
                   primary_ip6_id, primary_ip6, tenant_id, description, comments,
                   custom_field_data,
                   COUNT(*) OVER() AS total_count
            FROM (
                SELECT vdc.id, vdc.name, vdc.status, vdc.identifier, vdc.device_id,
                       vdc.primary_ip4_id, host(ip4.address) AS primary_ip4,
                       vdc.primary_ip6_id, host(ip6.address) AS primary_ip6,
                       vdc.tenant_id, vdc.description, vdc.comments, vdc.custom_field_data
                FROM dcim_virtualdevicecontext vdc
            "#,
        );
        // The primary-IP labels are projected only while the caller may read the
        // referenced IP row; the stored pointer ids stay structural.
        Self::push_label_join(
            &mut builder,
            "ip4",
            "primary_ip4_id",
            filter.ip_address_visibility.as_ref(),
        )?;
        Self::push_label_join(
            &mut builder,
            "ip6",
            "primary_ip6_id",
            filter.ip_address_visibility.as_ref(),
        )?;
        builder.push(") virtual_device_context_rows");
        Self::push_list_filters(&mut builder, &filter, "virtual_device_context_rows.id")?;
        push_order_by(
            &mut builder,
            VIRTUAL_DEVICE_CONTEXT_COLUMNS,
            filter.sort.as_ref(),
            "name",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!("Failed to list dcim_virtualdevicecontexts: {}", e))
        })?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_virtualdevicecontext total_count: {}",
                    e
                ))
            })?,
            None => self.count_filtered(&filter).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<VirtualDeviceContext>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        item: &VirtualDeviceContext,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualDeviceContext, AppError> {
        self.create_with_secret_intents(item, inputs, authorize)
            .await
    }

    async fn update(
        &self,
        item: &VirtualDeviceContext,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualDeviceContext, AppError> {
        self.update_with_secret_intents(item, inputs, authorize)
            .await
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        let original = Self::locked_original(&mut transaction, id).await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                Self::projection(&original),
            )
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_virtualdevicecontext",
            id,
        )
        .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                Self::projection(&original),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

impl SqlxVirtualDeviceContextRepository {
    /// The one canonical VDC write transaction.
    async fn begin_mutation(&self) -> Result<sqlx::Transaction<'static, Postgres>, AppError> {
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

    const ROW_SELECT: &'static str = "SELECT t.id, t.name, t.status, t.identifier, t.device_id, \
         t.primary_ip4_id, NULL::text AS primary_ip4, t.primary_ip6_id, \
         NULL::text AS primary_ip6, t.tenant_id, t.description, t.comments, \
         t.custom_field_data FROM dcim_virtualdevicecontext t WHERE t.id = ";

    async fn locked_original(
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<VirtualDeviceContext, AppError> {
        let mut query = QueryBuilder::<Postgres>::new(Self::ROW_SELECT);
        query.push_bind(id).push(" FOR UPDATE");
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to lock dcim_virtualdevicecontext: {e}"))
            })?
            .ok_or_else(|| AppError::NotFound("Virtual device context not found".to_string()))?;
        Self::parse_row(&row)
    }

    async fn stored_row(
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<VirtualDeviceContext, AppError> {
        let mut query = QueryBuilder::<Postgres>::new(Self::ROW_SELECT);
        query.push_bind(id);
        let row = query
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| {
                AppError::Database(format!("Failed to reload dcim_virtualdevicecontext: {e}"))
            })?
            .ok_or_else(|| AppError::NotFound("Virtual device context not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// The exact policy projection: the closed content type only. This type
    /// declares no extra attribute keys.
    fn projection(item: &VirtualDeviceContext) -> serde_json::Value {
        json!({"object_type": VDC_CONTENT_TYPE})
    }

    /// Authorize one newly attached reference row for Read on its own persisted
    /// identity, locked `FOR SHARE` first and projected through the canonical
    /// column owner with every declared attribute key.
    async fn authorize_reference(
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &'static str,
        id: Uuid,
        label: &'static str,
    ) -> Result<(), AppError> {
        let definition = content_type::by_token(token).ok_or_else(|| {
            AppError::Internal(format!("Reference type {token} is not registered"))
        })?;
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
        let row = row.ok_or_else(|| AppError::Validation(format!("{label} does not exist")))?;
        let declared = content_type::inventory_type_attribute_keys(token).ok_or_else(|| {
            AppError::Internal(format!("Reference type {token} has no inventory policy"))
        })?;
        let mut attributes = serde_json::Map::new();
        attributes.insert("object_type".to_string(), json!(token));
        for key in declared {
            let value = row.get(*key).ok_or_else(|| {
                AppError::Internal(format!(
                    "Reference projection of {token} omits declared key {key}"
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

    async fn authorize_changed_references(
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        previous: Option<&VirtualDeviceContext>,
        candidate: &VirtualDeviceContext,
    ) -> Result<(), AppError> {
        let changed = |previous_value: Option<Uuid>, value: Option<Uuid>| {
            previous.is_none() || previous_value != value
        };
        for (token, label, value, previous_value) in [
            (
                "dcim.device",
                "Device",
                candidate.device_id,
                previous.and_then(|row| row.device_id),
            ),
            (
                "tenancy.tenant",
                "Tenant",
                candidate.tenant_id,
                previous.and_then(|row| row.tenant_id),
            ),
            (
                "ipam.ipaddress",
                "Primary IPv4 address",
                candidate.primary_ip4_id,
                previous.and_then(|row| row.primary_ip4_id),
            ),
            (
                "ipam.ipaddress",
                "Primary IPv6 address",
                candidate.primary_ip6_id,
                previous.and_then(|row| row.primary_ip6_id),
            ),
        ] {
            let Some(id) = value else { continue };
            if changed(previous_value, Some(id)) {
                Self::authorize_reference(transaction, authorize, token, id, label).await?;
            }
        }
        Ok(())
    }

    pub async fn create_with_secret_intents(
        &self,
        item: &VirtualDeviceContext,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualDeviceContext, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        let projection = Self::projection(item);
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                projection.clone(),
            )
            .await?;
        Self::authorize_changed_references(&mut transaction, authorize, None, item).await?;
        sqlx::query(
            r#"
            INSERT INTO dcim_virtualdevicecontext (
                id, custom_field_data, name, status, identifier, device_id, primary_ip4_id,
                primary_ip6_id, tenant_id, description, comments
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, $8, $9, $10)
            "#,
        )
        .bind(item.id)
        .bind(&item.name)
        .bind(&item.status)
        .bind(item.identifier)
        .bind(item.device_id)
        .bind(item.primary_ip4_id)
        .bind(item.primary_ip6_id)
        .bind(item.tenant_id)
        .bind(&item.description)
        .bind(&item.comments)
        .execute(&mut *transaction)
        .await
        .map_err(|e| {
            AppError::Database(format!("Failed to create dcim_virtualdevicecontext: {e}"))
        })?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        Self::authorize_changed_references(&mut transaction, authorize, None, item).await?;
        authorize
            .authorize(transaction.as_mut(), Action::Create, item.id, projection)
            .await?;
        let stored = Self::stored_row(&mut transaction, item.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    pub async fn update_with_secret_intents(
        &self,
        item: &VirtualDeviceContext,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualDeviceContext, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        let original = Self::locked_original(&mut transaction, item.id).await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                item.id,
                Self::projection(&original),
            )
            .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                item.id,
                Self::projection(item),
            )
            .await?;
        Self::authorize_changed_references(&mut transaction, authorize, Some(&original), item)
            .await?;
        sqlx::query(
            r#"
            UPDATE dcim_virtualdevicecontext
            SET name = $2, status = $3, identifier = $4, device_id = $5, primary_ip4_id = $6,
                primary_ip6_id = $7, tenant_id = $8, description = $9, comments = $10
            WHERE id = $1
            "#,
        )
        .bind(item.id)
        .bind(&item.name)
        .bind(&item.status)
        .bind(item.identifier)
        .bind(item.device_id)
        .bind(item.primary_ip4_id)
        .bind(item.primary_ip6_id)
        .bind(item.tenant_id)
        .bind(&item.description)
        .bind(&item.comments)
        .execute(&mut *transaction)
        .await
        .map_err(|e| {
            AppError::Database(format!("Failed to update dcim_virtualdevicecontext: {e}"))
        })?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        Self::authorize_changed_references(&mut transaction, authorize, Some(&original), item)
            .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                item.id,
                Self::projection(item),
            )
            .await?;
        let stored = Self::stored_row(&mut transaction, item.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }
}
