//! Module bay template repository — typed read scope and transaction-bound
//! writers over `dcim_modulebaytemplate`.
//!
//! `dcim.modulebaytemplate` is a registered coarse public type: its closed
//! projection is the row identity plus the `object_type` discriminator, so no
//! typed facet is invented here. The payload exposes structural ids only (the
//! hardware template parent and the compatibility categories), so no referenced
//! label projection is added.

use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::closed_reference_projection;
use crate::inventory::domain::content_type;
use crate::inventory::domain::dcim::module_bay_template::{
    ModuleBayTemplate, ModuleBayTemplateChanges,
};
use crate::shared::list_query::{WhereState, push_search_ilike, push_uuid_in};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a module bay template row.
pub const MODULE_BAY_TEMPLATE_CONTENT_TYPE: &str = "dcim.modulebaytemplate";

/// The device type a template belongs to.
const MODULE_BAY_TEMPLATE_DEVICE_TYPE_CONTENT_TYPE: &str = "dcim.devicetype";

/// The module type a template belongs to.
const MODULE_BAY_TEMPLATE_MODULE_TYPE_CONTENT_TYPE: &str = "dcim.moduletype";

/// The compatibility categories a template attaches.
const MODULE_BAY_TEMPLATE_BAY_TYPE_CONTENT_TYPE: &str = "dcim.modulebaytype";

/// The row predicate of `dcim.modulebaytemplate`. The class is a registered
/// coarse public type with empty declared keys, so a stored constraint naming
/// another facet is unrepresentable here and compiles to "no row".
const MODULE_BAY_TEMPLATE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'dcim.modulebaytemplate'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn module_bay_template_policy_attributes() -> Value {
    json!({"object_type": MODULE_BAY_TEMPLATE_CONTENT_TYPE})
}

macro_rules! module_bay_template_projection { () => { "t.*,ARRAY(SELECT modulebaytype_id FROM dcim_modulebaytemplate_module_bay_types WHERE modulebaytemplate_id=t.id ORDER BY modulebaytype_id) AS module_bay_types" }; }

/// Authorize one persisted reference row for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator.
async fn authorize_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &'static str,
    field: &str,
    id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token(token).ok_or_else(|| {
        AppError::Internal(format!(
            "unregistered module bay template reference {token}"
        ))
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

/// A supplied `module_bay_types` set replaces the owner's edges; an array equal
/// to the locked preimage is not a change and must not re-read its members.
fn module_bay_types_patch(
    patch: &Option<Option<Vec<Uuid>>>,
    preimage: &[Uuid],
) -> Option<Option<Vec<Uuid>>> {
    match patch {
        Some(Some(ids)) => {
            let mut sorted = ids.clone();
            sorted.sort_unstable();
            if sorted == preimage {
                None
            } else {
                patch.clone()
            }
        }
        other => other.clone(),
    }
}

#[derive(Clone)]
pub struct SqlxModuleBayTemplateRepository {
    pool: PgPool,
}

impl SqlxModuleBayTemplateRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. A template stores no tags and no
    /// custom fields, so it takes no field-catalog lock.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    fn parse(row: &PgRow) -> Result<ModuleBayTemplate, AppError> {
        Ok(ModuleBayTemplate {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            label: row.try_get("label")?,
            position: row.try_get("position")?,
            enabled: row.try_get("enabled")?,
            description: row.try_get("description")?,
            device_type_id: row.try_get("device_type_id")?,
            module_type_id: row.try_get("module_type_id")?,
            module_bay_types: row.try_get("module_bay_types")?,
        })
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ModuleBayTemplate>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(concat!(
            "SELECT ",
            module_bay_template_projection!(),
            " FROM dcim_modulebaytemplate t"
        ));
        builder.push(" WHERE t.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(
                &mut builder,
                predicate,
                &MODULE_BAY_TEMPLATE_VISIBILITY_COLUMNS,
            );
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(classify_sqlx_error_owned)?;
        row.as_ref().map(Self::parse).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored values an omission keeps, for the parent a
    /// change is compared against, and for the categories a supplied array is
    /// compared with.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ModuleBayTemplate>, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            module_bay_template_projection!(),
            " FROM dcim_modulebaytemplate t WHERE t.id=$1 FOR UPDATE OF t"
        ))
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        row.as_ref().map(Self::parse).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction. No preflight
    /// scope is restated and no row predicate is claimed — the mutation decision
    /// is the writer's authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ModuleBayTemplate>, AppError> {
        Self::load(transaction.as_mut(), id, None).await
    }

    /// The candidate decision of one create: the object identity, the one
    /// hardware template parent and every compatibility category it gains. The
    /// writer calls it before the insert and replays it after the insert waits.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        item: &ModuleBayTemplate,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the references, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                module_bay_template_policy_attributes(),
            )
            .await?;
        if let Some(device_type_id) = item.device_type_id {
            authorize_reference(
                transaction,
                authorize,
                MODULE_BAY_TEMPLATE_DEVICE_TYPE_CONTENT_TYPE,
                "device_type_id",
                device_type_id,
            )
            .await?;
        }
        if let Some(module_type_id) = item.module_type_id {
            authorize_reference(
                transaction,
                authorize,
                MODULE_BAY_TEMPLATE_MODULE_TYPE_CONTENT_TYPE,
                "module_type_id",
                module_type_id,
            )
            .await?;
        }
        let unique: std::collections::BTreeSet<Uuid> =
            item.module_bay_types.iter().copied().collect();
        for bay_type_id in unique {
            authorize_reference(
                transaction,
                authorize,
                MODULE_BAY_TEMPLATE_BAY_TYPE_CONTENT_TYPE,
                "module_bay_types",
                bay_type_id,
            )
            .await?;
        }
        Ok(())
    }

    pub async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ModuleBayTemplate>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(
            &mut connection,
            id,
            (!visibility.is_always()).then_some(visibility),
        )
        .await
    }

    pub async fn list(
        &self,
        devices: &[Uuid],
        modules: &[Uuid],
        search: Option<String>,
        limit: Option<u32>,
        offset: Option<u32>,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<ModuleBayTemplate>, i64), AppError> {
        fn filters(
            q: &mut QueryBuilder<Postgres>,
            devices: &[Uuid],
            modules: &[Uuid],
            search: Option<&str>,
            visibility: Option<&VisibilityPredicate>,
        ) {
            let has_filter = visibility.is_some()
                || !devices.is_empty()
                || !modules.is_empty()
                || search.is_some();
            if !has_filter {
                return;
            }
            q.push(" WHERE ");
            let mut state = WhereState::after_where();
            if let Some(predicate) = visibility {
                state.and(q);
                push_visibility_expr(q, predicate, &MODULE_BAY_TEMPLATE_VISIBILITY_COLUMNS);
            }
            push_uuid_in(q, &mut state, "t.device_type_id", devices);
            push_uuid_in(q, &mut state, "t.module_type_id", modules);
            push_search_ilike(
                q,
                &mut state,
                &["t.name", "t.label", "t.description"],
                search,
            );
        }
        let mut count = QueryBuilder::new("SELECT COUNT(*) FROM dcim_modulebaytemplate t");
        filters(&mut count, devices, modules, search.as_deref(), visibility);
        let total = count
            .build_query_scalar()
            .fetch_one(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)?;
        let mut rows = QueryBuilder::new(concat!(
            "SELECT ",
            module_bay_template_projection!(),
            " FROM dcim_modulebaytemplate t"
        ));
        filters(&mut rows, devices, modules, search.as_deref(), visibility);
        rows.push(" ORDER BY t.name,t.id LIMIT ")
            .push_bind(i64::from(clamp_limit(limit)))
            .push(" OFFSET ")
            .push_bind(i64::from(clamp_offset(offset)));
        let rows = rows
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok((
            rows.iter().map(Self::parse).collect::<Result<_, _>>()?,
            total,
        ))
    }

    pub async fn save(
        &self,
        id: Uuid,
        changes: ModuleBayTemplateChanges,
        create: bool,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ModuleBayTemplate>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let preimage = if create {
            None
        } else {
            // The locked row is the only preimage this update merges onto.
            match Self::lock_preimage(&mut transaction, id).await? {
                Some(preimage) => Some(preimage),
                None => return Ok(None),
            }
        };
        if !create {
            // The object decision is taken on the locked row, never on a
            // standalone read of it.
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Update,
                    id,
                    module_bay_template_policy_attributes(),
                )
                .await?;
        }

        let mut item = preimage.clone().unwrap_or(ModuleBayTemplate {
            id,
            enabled: true,
            ..Default::default()
        });
        if let Some(value) = changes.name {
            item.name = value;
        }
        if let Some(value) = changes.label {
            item.label = value;
        }
        if let Some(value) = changes.position {
            item.position = value;
        }
        if let Some(value) = changes.description {
            item.description = value;
        }
        if let Some(value) = changes.enabled {
            item.enabled = value;
        }
        if let Some(value) = changes.device_type_id {
            item.device_type_id = value;
        }
        if let Some(value) = changes.module_type_id {
            item.module_type_id = value;
        }
        if item.device_type_id.is_none() == item.module_type_id.is_none() {
            return Err(AppError::Validation(
                "Exactly one hardware template parent is required".into(),
            ));
        }
        for (field, value, limit) in [
            ("name", item.name.as_str(), 64),
            ("label", item.label.as_str(), 64),
            ("position", item.position.as_str(), 30),
            ("description", item.description.as_str(), 200),
        ] {
            if value.chars().count() > limit || (field == "name" && value.trim().is_empty()) {
                return Err(AppError::Validation(format!(
                    "Invalid {field}: maximum {limit} characters"
                )));
            }
        }

        // The supplied set is the candidate's own categories. The membership owner
        // decides only the newly attached ids and returns them, and the replay
        // below decides that exact set again after any later wait.
        if let Some(Some(ids)) = changes.module_bay_types.as_ref() {
            let mut sorted = ids.clone();
            sorted.sort_unstable();
            item.module_bay_types = sorted;
        }

        if create {
            Self::authorize_create_candidate(&mut transaction, &item, authorize).await?;
        } else if let Some(preimage) = &preimage {
            // Only a parent the payload actually changes is a newly attached
            // reference; an unchanged parent is not re-read.
            if item.device_type_id != preimage.device_type_id {
                if let Some(device_type_id) = item.device_type_id {
                    authorize_reference(
                        &mut transaction,
                        authorize,
                        MODULE_BAY_TEMPLATE_DEVICE_TYPE_CONTENT_TYPE,
                        "device_type_id",
                        device_type_id,
                    )
                    .await?;
                }
            }
            if item.module_type_id != preimage.module_type_id {
                if let Some(module_type_id) = item.module_type_id {
                    authorize_reference(
                        &mut transaction,
                        authorize,
                        MODULE_BAY_TEMPLATE_MODULE_TYPE_CONTENT_TYPE,
                        "module_type_id",
                        module_type_id,
                    )
                    .await?;
                }
            }
        }

        let statement = if create {
            "INSERT INTO dcim_modulebaytemplate (id,name,label,position,enabled,description,device_type_id,module_type_id) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)"
        } else {
            "UPDATE dcim_modulebaytemplate SET name=$2,label=$3,position=$4,enabled=$5,description=$6,device_type_id=$7,module_type_id=$8 WHERE id=$1"
        };
        sqlx::query(statement)
            .bind(id)
            .bind(&item.name)
            .bind(&item.label)
            .bind(&item.position)
            .bind(item.enabled)
            .bind(&item.description)
            .bind(item.device_type_id)
            .bind(item.module_type_id)
            .execute(&mut *transaction)
            .await
            .map_err(classify_sqlx_error_owned)?;

        // A supplied array that differs from the locked preimage attaches new
        // categories; an unchanged relation is not re-read.
        let preimage_types = preimage
            .as_ref()
            .map(|record| record.module_bay_types.clone())
            .unwrap_or_default();
        let patch = module_bay_types_patch(&changes.module_bay_types, &preimage_types);
        let new_bay_types = super::module_bay_membership::replace(
            &mut transaction,
            super::module_bay_membership::ModuleBayCategoryOwner::Template,
            id,
            &preimage_types,
            patch.as_ref(),
            authorize,
        )
        .await?;

        // Replay the exact newly attached categories before the candidate or
        // object decision; a later reference lock may have changed authority.
        if let Some(new_bay_types) = &new_bay_types {
            new_bay_types.replay(&mut transaction, authorize).await?;
        }
        if create {
            // The insert and its reference locks can outlive the first decisions;
            // replay the candidate before the commit.
            Self::authorize_create_candidate(&mut transaction, &item, authorize).await?;
        } else {
            // Replay immediately before commit; the write may have waited on a row
            // or graph lock.
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Update,
                    id,
                    module_bay_template_policy_attributes(),
                )
                .await?;
        }

        let record = Self::stored_row(&mut transaction, id).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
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
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                module_bay_template_policy_attributes(),
            )
            .await?;
        // The template keeps its established 404 for a missing row.
        if Self::lock_preimage(&mut transaction, id).await?.is_none() {
            return Err(AppError::NotFound("Module bay template not found".into()));
        }
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_modulebaytemplate",
            id,
        )
        .await?;
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                module_bay_template_policy_attributes(),
            )
            .await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(())
    }
}
