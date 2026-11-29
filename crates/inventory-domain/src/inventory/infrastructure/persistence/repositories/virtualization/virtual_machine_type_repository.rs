use std::sync::Arc;

use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::VirtualMachineType;
use crate::inventory::domain::content_type;
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

pub const VIRTUAL_MACHINE_TYPE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "t.name", "inventory.resources.fields.name"),
    ListColumn::sortable("slug", "t.slug", "inventory.resources.fields.slug"),
    ListColumn::fk_filter(
        "default_platform",
        "p.name",
        "default_platform_id",
        "t.default_platform_id",
        "platforms",
        "inventory.resources.fields.defaultPlatform",
    ),
    ListColumn::sortable(
        "default_vcpus",
        "t.default_vcpus",
        "inventory.resources.fields.defaultVcpus",
    ),
    ListColumn::sortable(
        "default_memory",
        "t.default_memory",
        "inventory.resources.fields.defaultMemory",
    ),
    ListColumn::fk_filter(
        "owner",
        "o.name",
        "owner_id",
        "t.owner_id",
        "owners",
        "inventory.resources.fields.owner",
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

/// Canonical content-type token of a virtual machine type row.
pub const VM_TYPE_CONTENT_TYPE: &str = "virtualization.virtualmachinetype";

#[derive(Debug, Clone, Default)]
pub struct VirtualMachineTypeFilter {
    /// The caller's typed Inventory row predicate for the TYPE row.
    pub visibility: Option<crate::access_control::domain::VisibilityPredicate>,
    /// Scope of the ATTACHED virtual machines the derived count may see. `None`
    /// counts every attached VM; `Some(Never)` counts none.
    pub virtual_machine_visibility: Option<crate::access_control::domain::VisibilityPredicate>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    pub default_platform_id: Vec<Uuid>,
    pub owner_id: Vec<Uuid>,
}

#[derive(Debug, Clone, Default)]
pub struct VirtualMachineTypeChanges {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub default_platform_id: Option<Option<Uuid>>,
    pub default_vcpus: Option<Option<f64>>,
    pub default_memory: Option<Option<i32>>,
    pub owner_id: Option<Option<Uuid>>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub custom_fields: Option<serde_json::Value>,
}

impl VirtualMachineTypeChanges {
    /// The row this request would persist: an omitted field keeps the stored
    /// value, an explicit null clears a nullable default. This is the effective
    /// candidate the writer authorizes and the columns the `UPDATE` may touch.
    pub fn apply_to(&self, original: &VirtualMachineType) -> VirtualMachineType {
        VirtualMachineType {
            id: original.id,
            name: self.name.clone().unwrap_or_else(|| original.name.clone()),
            slug: self.slug.clone().unwrap_or_else(|| original.slug.clone()),
            default_platform_id: self
                .default_platform_id
                .unwrap_or(original.default_platform_id),
            default_vcpus: self.default_vcpus.unwrap_or(original.default_vcpus),
            default_memory: self.default_memory.unwrap_or(original.default_memory),
            owner_id: self.owner_id.unwrap_or(original.owner_id),
            virtual_machine_count: original.virtual_machine_count,
            description: self
                .description
                .clone()
                .unwrap_or_else(|| original.description.clone()),
            comments: self
                .comments
                .clone()
                .unwrap_or_else(|| original.comments.clone()),
            custom_fields: self
                .custom_fields
                .clone()
                .or_else(|| original.custom_fields.clone()),
        }
    }
}

pub trait VirtualMachineTypeRepository: Send + Sync {
    /// The one type read. `visibility` is the caller's typed Inventory row
    /// predicate; an internal metadata caller passes `None` deliberately.
    fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<crate::access_control::domain::VisibilityPredicate>,
        virtual_machine_visibility: Option<crate::access_control::domain::VisibilityPredicate>,
    ) -> impl Future<Output = Result<Option<VirtualMachineType>, AppError>> + Send;
    fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: VirtualMachineTypeFilter,
    ) -> impl Future<Output = Result<(Vec<VirtualMachineType>, i64), AppError>> + Send;
    /// The canonical create. `virtual_machine_visibility` scopes only the derived
    /// child count of the returned stored row; the request's authorizer decides
    /// the candidate on the write transaction. The stored row is returned so the
    /// response is what was persisted.
    fn create(
        &self,
        item: &VirtualMachineType,
        inputs: Vec<ApplySecretFieldIntentInput>,
        virtual_machine_visibility: Option<VisibilityPredicate>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> impl Future<Output = Result<VirtualMachineType, AppError>> + Send;
    /// The canonical partial update: the writer locks the stored row, applies
    /// these changes to it and authorizes the stored original and the effective
    /// row before the SQL.
    fn update(
        &self,
        id: Uuid,
        changes: &VirtualMachineTypeChanges,
        inputs: Vec<ApplySecretFieldIntentInput>,
        virtual_machine_visibility: Option<VisibilityPredicate>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> impl Future<Output = Result<VirtualMachineType, AppError>> + Send;
    fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> impl Future<Output = Result<(), AppError>> + Send;
}

#[derive(Clone)]
pub struct SqlxVirtualMachineTypeRepository {
    pool: PgPool,
    secret_intents: Arc<SecretFieldIntentService<SqlxSecretRepository>>,
}

impl SqlxVirtualMachineTypeRepository {
    pub fn new(pool: PgPool) -> Self {
        let secret_intents = Arc::new(SecretFieldIntentService::new(Arc::new(
            SqlxSecretRepository::new(pool.clone()),
        )));
        Self {
            pool,
            secret_intents,
        }
    }

    fn parse_row(row: &PgRow) -> Result<VirtualMachineType, AppError> {
        Ok(VirtualMachineType {
            id: col(row, "id")?,
            name: col(row, "name")?,
            slug: col(row, "slug")?,
            default_platform_id: col(row, "default_platform_id")?,
            // NUMERIC must be cast to float8 in the projection; sqlx cannot
            // decode NUMERIC into f64.
            default_vcpus: col(row, "default_vcpus")?,
            default_memory: col(row, "default_memory")?,
            owner_id: col(row, "owner_id")?,
            virtual_machine_count: col(row, "virtual_machine_count")?,
            description: col(row, "description")?,
            comments: col(row, "comments")?,
            custom_fields: col(row, "custom_field_data")?,
        })
    }
}

impl VirtualMachineTypeRepository for SqlxVirtualMachineTypeRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<crate::access_control::domain::VisibilityPredicate>,
        virtual_machine_visibility: Option<crate::access_control::domain::VisibilityPredicate>,
    ) -> Result<Option<VirtualMachineType>, AppError> {
        let definition = crate::inventory::domain::content_type::by_token(VM_TYPE_CONTENT_TYPE)
            .ok_or_else(|| {
                AppError::Internal("Virtual machine type content type is not registered".into())
            })?;
        let mut builder = QueryBuilder::<sqlx::Postgres>::new(
            r#"
            SELECT t.id, t.name, t.slug, t.default_platform_id,
                   t.default_vcpus::float8 AS default_vcpus, t.default_memory, t.owner_id,
                   t.description, t.comments, t.custom_field_data,
                   (SELECT COUNT(*) FROM virtualization_virtualmachine vm WHERE vm.virtual_machine_type_id = t.id"#,
        );
        push_virtual_machine_count_scope(&mut builder, virtual_machine_visibility.as_ref());
        builder.push(
            ") AS virtual_machine_count
            FROM virtualization_virtualmachinetype t
            WHERE t.id = ",
        );
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr(
                &mut builder,
                &predicate,
                &crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns(definition),
            );
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| {
                AppError::Database(format!(
                    "Failed to load virtualization_virtualmachinetype: {}",
                    e
                ))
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
        filter: VirtualMachineTypeFilter,
    ) -> Result<(Vec<VirtualMachineType>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::new(
            r#"
            SELECT t.id, t.name, t.slug, t.default_platform_id,
                   t.default_vcpus::float8 AS default_vcpus, t.default_memory, t.owner_id,
                   t.description, t.comments, t.custom_field_data,
                   (SELECT COUNT(*) FROM virtualization_virtualmachine vm WHERE vm.virtual_machine_type_id = t.id"#,
        );
        push_virtual_machine_count_scope(&mut builder, filter.virtual_machine_visibility.as_ref());
        builder.push(
            ") AS virtual_machine_count,
                   COUNT(*) OVER() AS total_count
            FROM virtualization_virtualmachinetype t
            LEFT JOIN dcim_platform p ON p.id = t.default_platform_id
            LEFT JOIN users_owner o ON o.id = t.owner_id
            ",
        );
        push_virtual_machine_type_filters(&mut builder, &filter);
        push_order_by(
            &mut builder,
            VIRTUAL_MACHINE_TYPE_COLUMNS,
            filter.sort.as_ref(),
            "t.name ASC, t.id",
        );
        if filter.sort.is_some() {
            builder.push(", t.id");
        }
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!(
                "Failed to list virtualization_virtualmachinetypes: {}",
                e
            ))
        })?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read virtualization_virtualmachinetype total_count: {}",
                    e
                ))
            })?,
            None => count_virtual_machine_types(&self.pool, &filter).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<VirtualMachineType>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        item: &VirtualMachineType,
        inputs: Vec<ApplySecretFieldIntentInput>,
        virtual_machine_visibility: Option<VisibilityPredicate>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualMachineType, AppError> {
        self.create_with_secret_intents(item, inputs, virtual_machine_visibility, authorize)
            .await
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &VirtualMachineTypeChanges,
        inputs: Vec<ApplySecretFieldIntentInput>,
        virtual_machine_visibility: Option<VisibilityPredicate>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualMachineType, AppError> {
        self.update_with_secret_intents(id, changes, inputs, virtual_machine_visibility, authorize)
            .await
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The delete response carries no representation, so the derived child
        // count is not projected: the locked preimage only proves existence and
        // owns the row lock, while the decision uses the closed projection.
        Self::locked_original(&mut transaction, id, None).await?;
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "virtualization_virtualmachinetype",
            id,
        )
        .await?;
        // The guard scans and locks consumers after the first decision;
        // re-authorize the locked original immediately before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

impl SqlxVirtualMachineTypeRepository {
    /// The one canonical VM-type write transaction. Isolation and the shared
    /// membership/graph/field-catalog locks match every other native Inventory
    /// writer, so a request authorizes against the authority that is current
    /// when its row locks are granted.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// The type row plus its derived, child-scoped `virtual_machine_count`.
    const ROW_PROJECTION: &'static str = "SELECT t.id, t.name, t.slug, t.default_platform_id, \
         t.default_vcpus::float8 AS default_vcpus, t.default_memory, t.owner_id, \
         t.description, t.comments, t.custom_field_data";

    fn row_query(
        id: Uuid,
        virtual_machine_visibility: Option<&VisibilityPredicate>,
        lock: bool,
    ) -> QueryBuilder<Postgres> {
        let mut builder = QueryBuilder::<Postgres>::new(Self::ROW_PROJECTION);
        builder.push(
            ", (SELECT COUNT(*) FROM virtualization_virtualmachine vm \
             WHERE vm.virtual_machine_type_id = t.id",
        );
        push_virtual_machine_count_scope(&mut builder, virtual_machine_visibility);
        builder.push(
            ") AS virtual_machine_count FROM virtualization_virtualmachinetype t WHERE t.id = ",
        );
        builder.push_bind(id);
        if lock {
            builder.push(" FOR UPDATE");
        }
        builder
    }

    async fn locked_original(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
        virtual_machine_visibility: Option<&VisibilityPredicate>,
    ) -> Result<VirtualMachineType, AppError> {
        let row = Self::row_query(id, virtual_machine_visibility, true)
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| {
                AppError::Database(format!(
                    "Failed to lock virtualization_virtualmachinetype: {e}"
                ))
            })?
            .ok_or_else(|| AppError::NotFound("Virtual machine type not found".to_string()))?;
        Self::parse_row(&row)
    }

    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
        virtual_machine_visibility: Option<&VisibilityPredicate>,
    ) -> Result<VirtualMachineType, AppError> {
        let row = Self::row_query(id, virtual_machine_visibility, false)
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| {
                AppError::Database(format!(
                    "Failed to reload virtualization_virtualmachinetype: {e}"
                ))
            })?
            .ok_or_else(|| AppError::NotFound("Virtual machine type not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// The exact policy projection. `virtualization.virtualmachinetype` resolves
    /// as a coarse registered public type, so its closed projection is the
    /// `object_type` discriminator and the registry declares no extra keys.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": VM_TYPE_CONTENT_TYPE })
    }

    /// Authorize one newly attached reference row for Read on its own persisted
    /// identity, locked `FOR SHARE` first and projected through the canonical
    /// content-type registry with every declared attribute key.
    async fn authorize_reference(
        transaction: &mut Transaction<'_, Postgres>,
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
        attributes.insert("object_type".to_string(), serde_json::json!(token));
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

    /// `owner_id` is a `users_owner` reference, not an Inventory class: it has no
    /// content-type policy and no typed projection. The writer therefore keeps
    /// the existing reference contract — the owner must exist — and locks the
    /// row on the write connection so a concurrent delete cannot slip between
    /// the check and the insert.
    async fn lock_owner_reference(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<(), AppError> {
        let exists: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM users_owner WHERE id = $1 FOR SHARE")
                .bind(id)
                .fetch_optional(&mut **transaction)
                .await?;
        if exists.is_none() {
            return Err(AppError::Validation("owner_id does not exist".into()));
        }
        Ok(())
    }

    async fn authorize_changed_references(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        previous: Option<&VirtualMachineType>,
        candidate: &VirtualMachineType,
    ) -> Result<(), AppError> {
        if let Some(id) = candidate.default_platform_id
            && (previous.is_none() || previous.and_then(|row| row.default_platform_id) != Some(id))
        {
            Self::authorize_reference(
                transaction,
                authorize,
                "dcim.platform",
                id,
                "default_platform_id",
            )
            .await?;
        }
        if let Some(id) = candidate.owner_id
            && (previous.is_none() || previous.and_then(|row| row.owner_id) != Some(id))
        {
            Self::lock_owner_reference(transaction, id).await?;
        }
        Ok(())
    }

    pub async fn create_with_secret_intents(
        &self,
        item: &VirtualMachineType,
        inputs: Vec<ApplySecretFieldIntentInput>,
        virtual_machine_visibility: Option<VisibilityPredicate>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualMachineType, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                Self::projection(),
            )
            .await?;
        Self::authorize_changed_references(&mut transaction, authorize, None, item).await?;
        sqlx::query(
            r#"
            INSERT INTO virtualization_virtualmachinetype (
                id, custom_field_data, name, slug, default_platform_id,
                default_vcpus, default_memory, description, comments, owner_id
            )
            VALUES ($1, COALESCE($2, '{}'::jsonb), $3, $4, $5, $6, $7, $8, $9, $10)
            "#,
        )
        .bind(item.id)
        .bind(item.custom_fields.clone())
        .bind(&item.name)
        .bind(&item.slug)
        .bind(item.default_platform_id)
        .bind(item.default_vcpus)
        .bind(item.default_memory)
        .bind(&item.description)
        .bind(&item.comments)
        .bind(item.owner_id)
        .execute(&mut *transaction)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
        self.secret_intents
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        // Replay every decision after the SQL and before the commit: a policy,
        // token or reference change committed while this request waited must be
        // observed, and a refused replay rolls the INSERT back.
        Self::authorize_changed_references(&mut transaction, authorize, None, item).await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                Self::projection(),
            )
            .await?;
        let stored = Self::stored_row(
            &mut transaction,
            item.id,
            virtual_machine_visibility.as_ref(),
        )
        .await?;
        transaction.commit().await?;
        Ok(stored)
    }

    pub async fn update_with_secret_intents(
        &self,
        id: Uuid,
        changes: &VirtualMachineTypeChanges,
        inputs: Vec<ApplySecretFieldIntentInput>,
        virtual_machine_visibility: Option<VisibilityPredicate>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualMachineType, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut transaction = self.begin_mutation().await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        let original =
            Self::locked_original(&mut transaction, id, virtual_machine_visibility.as_ref())
                .await?;
        let candidate = changes.apply_to(&original);
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        Self::authorize_changed_references(
            &mut transaction,
            authorize,
            Some(&original),
            &candidate,
        )
        .await?;
        let mut query = QueryBuilder::new("UPDATE virtualization_virtualmachinetype SET id = id");
        macro_rules! assignment {
            ($field:ident) => {
                if let Some(value) = &changes.$field {
                    query
                        .push(concat!(", ", stringify!($field), " = "))
                        .push_bind(value);
                }
            };
        }
        assignment!(name);
        assignment!(slug);
        assignment!(default_platform_id);
        assignment!(default_vcpus);
        assignment!(default_memory);
        assignment!(owner_id);
        assignment!(description);
        assignment!(comments);
        if let Some(value) = &changes.custom_fields {
            query.push(", custom_field_data = ").push_bind(value);
        }
        query.push(" WHERE id = ").push_bind(id);
        let result = query
            .build()
            .execute(&mut *transaction)
            .await
            .map_err(crate::errors::classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound(
                "Virtual machine type not found".to_string(),
            ));
        }
        self.secret_intents
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        Self::authorize_changed_references(
            &mut transaction,
            authorize,
            Some(&original),
            &candidate,
        )
        .await?;
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        let stored =
            Self::stored_row(&mut transaction, id, virtual_machine_visibility.as_ref()).await?;
        transaction.commit().await?;
        Ok(stored)
    }
}

/// The child-VM scope of the derived `virtual_machine_count`: only attached VMs
/// the caller may read are counted, so a hidden child never leaks through the
/// type's count. The canonical column projection is applied to the VM row.
fn push_virtual_machine_count_scope(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    visibility: Option<&crate::access_control::domain::VisibilityPredicate>,
) {
    let Some(predicate) = visibility else { return };
    let definition = crate::inventory::domain::content_type::by_token(VM_CONTENT_TYPE)
        .expect("virtual machine content type is registered");
    builder
        .push(" AND EXISTS (SELECT 1 FROM virtualization_virtualmachine t WHERE t.id = vm.id AND ");
    crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr(
        builder,
        predicate,
        &crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns(definition),
    );
    builder.push(")");
}

/// Canonical content-type token of a virtual machine row.
pub const VM_CONTENT_TYPE: &str = "virtualization.virtualmachine";

fn push_virtual_machine_type_filters(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    filter: &VirtualMachineTypeFilter,
) {
    let mut where_state = WhereState::new();
    push_search_ilike(
        builder,
        &mut where_state,
        &["t.name", "t.slug", "t.description", "t.comments"],
        filter.search.as_deref(),
    );
    push_uuid_in(
        builder,
        &mut where_state,
        "t.default_platform_id",
        &filter.default_platform_id,
    );
    push_uuid_in(builder, &mut where_state, "t.owner_id", &filter.owner_id);
    if let Some(predicate) = filter.visibility.as_ref() {
        let definition = crate::inventory::domain::content_type::by_token(VM_TYPE_CONTENT_TYPE)
            .expect("virtual machine type content type is registered");
        where_state.and(builder);
        crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr(
            builder,
            predicate,
            &crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns(definition),
        );
    }
}

async fn count_virtual_machine_types(
    pool: &PgPool,
    filter: &VirtualMachineTypeFilter,
) -> Result<i64, AppError> {
    let mut builder = QueryBuilder::new("SELECT COUNT(*) FROM virtualization_virtualmachinetype t");
    push_virtual_machine_type_filters(&mut builder, filter);
    builder
        .build_query_scalar::<i64>()
        .fetch_one(pool)
        .await
        .map_err(|e| {
            AppError::Database(format!(
                "Failed to count virtualization_virtualmachinetypes: {}",
                e
            ))
        })
}
