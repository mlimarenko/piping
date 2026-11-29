//! FHRP group (`ipam.fhrpgroup`) persistence.
//!
//! Reads carry the caller's typed Inventory row predicate, so the page, its
//! total, an empty page and the detail all describe one visible set. The class
//! is a registered typed public type that declares `protocol` as its only
//! attribute key; `Facet::from_attribute_key("protocol")` is `None`, so the row
//! projection is the literal `object_type` plus the stored row as JSON
//! attributes (`to_jsonb(t)`). A protocol-keyed constraint therefore filters
//! stored rows instead of widening them.
//!
//! Writers take the canonical transaction-bound [`InventoryMutationAuthorizer`]:
//! a create decides the candidate row, an update/delete decides the locked
//! stored preimage with that row's stored protocol, and every decision is
//! replayed immediately before commit so authority committed while the writer
//! waited is observed. The response is read back from the writer's own
//! connection, never through the pool.

use std::sync::Arc;

use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::FhrpGroup;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::{
    VisibilityColumns, push_visibility_expr,
};
use crate::secrets::application::consumer_type::{
    FHRP_AUTH_KEY_FIELD, INVENTORY_FHRP_GROUP_CONSUMER_TYPE,
};
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, filter_column, push_order_by, push_search_ilike,
    push_string_in, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of an FHRP group row.
pub const FHRP_GROUP_CONTENT_TYPE: &str = "ipam.fhrpgroup";

pub const FHRP_GROUP_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "auth_type",
        "auth_type",
        "inventory.resources.fields.auth_type",
    ),
    ListColumn::fk_filter(
        "owner_id",
        "owner_id",
        "owner_id",
        "owner_id",
        "owners",
        "inventory.resources.fields.owner_id",
    ),
    ListColumn::sortable("name", "name", "inventory.resources.fields.name"),
    ListColumn::sortable(
        "group_id",
        "group_id",
        "inventory.resources.fields.group_id",
    ),
    ListColumn::enum_filter(
        "protocol",
        "protocol",
        "protocol",
        "inventory.resources.fields.protocol",
    ),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.resources.fields.description",
    ),
];

macro_rules! fhrp_select { () => { "SELECT id, group_id, name, protocol, auth_type, description, comments, owner_id, tags, custom_field_data, created, last_updated, external_id, piping_synced_at" }; }

#[derive(Debug, Clone, Default)]
pub struct FhrpGroupFilter {
    pub owner_id: Vec<Uuid>,
    pub protocol: Vec<String>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
}

/// The row predicate of `ipam.fhrpgroup` under the canonical `t` alias.
///
/// The registry declares `protocol`; it has no facet column, so the stored row
/// reaches the predicate compiler as `to_jsonb(t)` and a `protocol` constraint
/// filters rows instead of being lost. No facet is invented.
fn fhrp_group_visibility_columns() -> VisibilityColumns {
    VisibilityColumns {
        id: "t.id",
        object_type: "'ipam.fhrpgroup'",
        role_id: "NULL::text",
        site_id: "NULL::text",
        region_id: "NULL::text",
        tenant_id: "NULL::text",
        platform_id: "NULL::text",
        cluster_id: "NULL::text",
        status: "NULL::text",
        inventory_attributes: Some("to_jsonb(t)"),
    }
}

#[expect(
    async_fn_in_trait,
    reason = "Matches the inventory repository ports; consumers use the concrete SQLx repository"
)]
pub trait FhrpGroupRepository: Send + Sync {
    /// The raw identity read used by association labels, secret-field gates and
    /// the in-file schema test; it carries no policy predicate.
    async fn get_by_id(&self, id: Uuid) -> Result<Option<FhrpGroup>, AppError>;
    /// The scoped detail read: a hidden row reads as missing.
    async fn get_scoped(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<FhrpGroup>, AppError>;
    /// The filtered page, its total and an empty page all carry the same row
    /// predicate.
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: &FhrpGroupFilter,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<FhrpGroup>, i64), AppError>;
    async fn create_with_secret_intents(
        &self,
        item: &FhrpGroup,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<FhrpGroup, AppError>;
    async fn update_with_secret_intents(
        &self,
        item: &FhrpGroup,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<FhrpGroup>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxFhrpGroupRepository {
    pool: PgPool,
    secret_intents: Arc<SecretFieldIntentService<SqlxSecretRepository>>,
}

fn parse_row(row: &PgRow) -> Result<FhrpGroup, sqlx::Error> {
    Ok(FhrpGroup {
        id: row.try_get("id")?,
        group_id: row.try_get("group_id")?,
        name: row.try_get("name")?,
        protocol: row.try_get("protocol")?,
        auth_type: row.try_get("auth_type")?,
        auth_key: None,
        description: row.try_get("description")?,
        comments: row.try_get("comments")?,
        owner_id: row.try_get("owner_id")?,
        tags: row.try_get("tags")?,
        custom_fields: Some(row.try_get("custom_field_data")?),
        created: row.try_get("created")?,
        last_updated: row.try_get("last_updated")?,
        external_id: row.try_get("external_id")?,
        piping_synced_at: row.try_get("piping_synced_at")?,
    })
}

fn push_filters(
    builder: &mut QueryBuilder<Postgres>,
    filter: &FhrpGroupFilter,
    visibility: Option<&VisibilityPredicate>,
) -> Result<(), AppError> {
    let mut state = WhereState::new();
    push_uuid_in(
        builder,
        &mut state,
        filter_column(FHRP_GROUP_COLUMNS, "FHRP group", "owner_id")?.sql,
        &filter.owner_id,
    );
    push_string_in(
        builder,
        &mut state,
        filter_column(FHRP_GROUP_COLUMNS, "FHRP group", "protocol")?.sql,
        &filter.protocol,
    );
    push_search_ilike(
        builder,
        &mut state,
        &["name", "protocol", "group_id", "description", "comments"],
        filter.search.as_deref(),
    );
    if let Some(predicate) = visibility {
        state.and(builder);
        push_visibility_expr(builder, predicate, &fhrp_group_visibility_columns());
    }
    Ok(())
}

impl SqlxFhrpGroupRepository {
    pub fn new(pool: PgPool) -> Self {
        let secret_intents = Arc::new(SecretFieldIntentService::new(Arc::new(
            SqlxSecretRepository::new(pool.clone()),
        )));
        Self {
            pool,
            secret_intents,
        }
    }

    fn prepare_intents(
        item: &FhrpGroup,
        inputs: Vec<ApplySecretFieldIntentInput>,
    ) -> Result<Vec<ApplySecretFieldIntentInput>, AppError> {
        item.validate()?;
        let native = item
            .auth_key
            .as_ref()
            .map(|key| ApplySecretFieldIntentInput {
                consumer_type: INVENTORY_FHRP_GROUP_CONSUMER_TYPE.into(),
                consumer_id: item.id,
                owner_scope_type: INVENTORY_FHRP_GROUP_CONSUMER_TYPE.into(),
                owner_scope_id: item.id,
                field_key: FHRP_AUTH_KEY_FIELD.into(),
                intent: key.intent,
                value: key.value.clone(),
                secret_id: None,
            });
        native
            .into_iter()
            .chain(inputs)
            .map(SecretFieldIntentService::<SqlxSecretRepository>::validate_input)
            .collect()
    }

    /// The exact policy projection: `ipam.fhrpgroup` declares `protocol` as its
    /// only attribute key, so every decision carries the `object_type`
    /// discriminator plus that stored (or candidate) protocol.
    fn projection(item: &FhrpGroup) -> serde_json::Value {
        serde_json::json!({
            "object_type": FHRP_GROUP_CONTENT_TYPE,
            "protocol": item.protocol,
        })
    }

    /// The one canonical FHRP write transaction: READ COMMITTED and the shared
    /// membership → hardware-graph → field-catalog lock order every native
    /// Inventory writer takes, so a request decides against authority that is
    /// current when its row lock is granted.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored protocol an update/delete decides.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<FhrpGroup>, AppError> {
        sqlx::query(concat!(
            fhrp_select!(),
            " FROM ipam_fhrpgroup t WHERE t.id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(classify_sqlx_error_owned)?
        .as_ref()
        .map(parse_row)
        .transpose()
        .map_err(classify_sqlx_error_owned)
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds rather than what the payload asked for.
    async fn stored_row(connection: &mut PgConnection, id: Uuid) -> Result<FhrpGroup, AppError> {
        sqlx::query(concat!(
            fhrp_select!(),
            " FROM ipam_fhrpgroup t WHERE t.id = $1"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(classify_sqlx_error_owned)?
        .as_ref()
        .map(parse_row)
        .transpose()
        .map_err(classify_sqlx_error_owned)?
        .ok_or_else(|| AppError::NotFound("FHRP group not found".into()))
    }

    async fn count_filtered(
        &self,
        filter: &FhrpGroupFilter,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::new("SELECT COUNT(*) FROM ipam_fhrpgroup t");
        push_filters(&mut builder, filter, visibility)?;
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)
    }
}

impl FhrpGroupRepository for SqlxFhrpGroupRepository {
    async fn get_by_id(&self, id: Uuid) -> Result<Option<FhrpGroup>, AppError> {
        sqlx::query(concat!(
            fhrp_select!(),
            " FROM ipam_fhrpgroup t WHERE t.id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(classify_sqlx_error_owned)?
        .as_ref()
        .map(parse_row)
        .transpose()
        .map_err(classify_sqlx_error_owned)
    }

    async fn get_scoped(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<FhrpGroup>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new(fhrp_select!());
        query
            .push(" FROM ipam_fhrpgroup t WHERE t.id = ")
            .push_bind(id);
        if let Some(predicate) = visibility {
            query.push(" AND ");
            push_visibility_expr(&mut query, predicate, &fhrp_group_visibility_columns());
        }
        query
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)?
            .as_ref()
            .map(parse_row)
            .transpose()
            .map_err(classify_sqlx_error_owned)
    }

    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: &FhrpGroupFilter,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(Vec<FhrpGroup>, i64), AppError> {
        let mut query = QueryBuilder::<Postgres>::new(fhrp_select!());
        query.push(", COUNT(*) OVER() AS total_count FROM ipam_fhrpgroup t");
        push_filters(&mut query, filter, visibility)?;
        push_order_by(
            &mut query,
            FHRP_GROUP_COLUMNS,
            filter.sort.as_ref(),
            "group_id",
        );
        query
            .push(", t.id LIMIT ")
            .push_bind(i64::from(clamp_limit(limit)))
            .push(" OFFSET ")
            .push_bind(i64::from(clamp_offset(offset)));
        let rows = query
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(classify_sqlx_error_owned)?;
        let total = match rows.first() {
            Some(row) => row
                .try_get("total_count")
                .map_err(classify_sqlx_error_owned)?,
            // The empty page must report the same filtered total, never the
            // unfiltered row count.
            None => self.count_filtered(filter, visibility).await?,
        };
        let items = rows
            .iter()
            .map(parse_row)
            .collect::<Result<Vec<_>, _>>()
            .map_err(classify_sqlx_error_owned)?;
        Ok((items, total))
    }

    async fn create_with_secret_intents(
        &self,
        item: &FhrpGroup,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<FhrpGroup, AppError> {
        let inputs = Self::prepare_intents(item, inputs)?;
        let mut transaction = self.begin_mutation().await?;
        // The candidate identity is the object the request creates; the create
        // decision never depends on stored state.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                Self::projection(item),
            )
            .await?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        sqlx::query("INSERT INTO ipam_fhrpgroup (id, group_id, name, protocol, auth_type, description, comments, owner_id, tags, custom_field_data, external_id, piping_synced_at, created, last_updated) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,NOW(),NOW())")
            .bind(item.id).bind(item.group_id).bind(&item.name).bind(&item.protocol)
            .bind(&item.auth_type).bind(&item.description).bind(&item.comments)
            .bind(item.owner_id).bind(&item.tags).bind(item.custom_fields.clone().unwrap_or_else(|| serde_json::json!({})))
            .bind(item.external_id).bind(item.piping_synced_at)
            .execute(&mut *transaction).await.map_err(classify_sqlx_error_owned)?;
        self.secret_intents
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        // The insert and its intent waits can outlive the first decision; replay
        // the candidate identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                Self::projection(item),
            )
            .await?;
        let stored = Self::stored_row(&mut *transaction, item.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update_with_secret_intents(
        &self,
        item: &FhrpGroup,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<FhrpGroup>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *transaction, item.id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked stored row and its stored
        // protocol, never on the payload's protocol.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                item.id,
                Self::projection(&original),
            )
            .await?;
        let inputs = Self::prepare_intents(item, inputs)?;
        lock_field_intent_batch(&mut transaction, &inputs).await?;
        let result = sqlx::query("UPDATE ipam_fhrpgroup SET group_id=$2, name=$3, protocol=$4, auth_type=$5, description=$6, comments=$7, owner_id=$8, tags=$9, custom_field_data=custom_field_data || $10::jsonb, external_id=$11, piping_synced_at=$12, last_updated=NOW() WHERE id=$1")
            .bind(item.id).bind(item.group_id).bind(&item.name).bind(&item.protocol)
            .bind(&item.auth_type).bind(&item.description).bind(&item.comments)
            .bind(item.owner_id).bind(&item.tags).bind(item.custom_fields.clone().unwrap_or_else(|| serde_json::json!({})))
            .bind(item.external_id).bind(item.piping_synced_at)
            .execute(&mut *transaction).await.map_err(classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("FHRP group not found".into()));
        }
        self.secret_intents
            .apply_intents_in_transaction(&mut transaction, inputs)
            .await?;
        // Replay immediately before commit; the write may have waited on a row
        // lock, an intent lock or a trigger.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                item.id,
                Self::projection(&original),
            )
            .await?;
        let stored = Self::stored_row(&mut *transaction, item.id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(original) = Self::locked_original(&mut *transaction, id).await? else {
            return Err(AppError::NotFound("FHRP group not found".into()));
        };
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                Self::projection(&original),
            )
            .await?;
        let deleted = super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "ipam_fhrpgroup",
            id,
        )
        .await?;
        if deleted == 0 {
            return Err(AppError::NotFound("FHRP group not found".into()));
        }
        // The guard scans referencing rows after the first decision; re-authorize
        // the same stored identity before commit.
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

#[cfg(test)]
mod tests {
    use super::super::fhrp_group_assignment_repository::{
        FhrpGroupAssignmentFilter, FhrpGroupAssignmentRepository, SqlxFhrpGroupAssignmentRepository,
    };
    use super::*;
    use crate::access_control::domain::Action;
    use crate::inventory::application::InventoryMutationAuthorizer;
    use crate::inventory::domain::FhrpGroupAssignment;
    use futures_util::future::BoxFuture;

    /// Test-only authorization for these schema round-trips: they prove the
    /// persistence contract, not policy. Policy proof is the router-level suite.
    struct PermitAuthorizer;

    impl InventoryMutationAuthorizer for PermitAuthorizer {
        fn authorize<'a>(
            &'a mut self,
            _connection: &'a mut sqlx::PgConnection,
            _action: Action,
            _id: Uuid,
            _attributes: serde_json::Value,
        ) -> BoxFuture<'a, Result<(), AppError>> {
            Box::pin(async { Ok(()) })
        }
    }

    /// Uses the real baseline, including its UUID content-type registry and constraints.
    #[sqlx::test(migrations = "../../apps/api/migrations")]
    async fn round_trips_metadata_and_enforces_typed_assignment(pool: PgPool) {
        let groups = SqlxFhrpGroupRepository::new(pool.clone());
        let assignments = SqlxFhrpGroupAssignmentRepository::new(pool.clone());
        let mut permit = PermitAuthorizer;
        let mut group = FhrpGroup {
            id: Uuid::new_v4(),
            group_id: 42,
            name: "gateway".into(),
            protocol: "vrrp3".into(),
            auth_type: Some("md5".into()),
            auth_key: None,
            description: "edge pair".into(),
            comments: "test metadata".into(),
            tags: vec!["edge".into()],
            custom_fields: Some(serde_json::json!({"region":"west"})),
            external_id: Some(123),
            piping_synced_at: Some(chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap()),
            ..Default::default()
        };
        groups
            .create_with_secret_intents(&group, Vec::new(), &mut permit)
            .await
            .unwrap();
        let stored = groups.get_by_id(group.id).await.unwrap().unwrap();
        assert!(stored.created.is_some());
        assert_eq!(stored.created, stored.last_updated);
        group.created = stored.created;
        group.last_updated = stored.last_updated;
        assert_eq!(
            serde_json::to_value(&stored).unwrap(),
            serde_json::to_value(&group).unwrap()
        );
        assert!(matches!(
            groups
                .create_with_secret_intents(&group, Vec::new(), &mut permit)
                .await,
            Err(AppError::Conflict(_))
        ));
        group.name = "renamed".into();
        group.created = None;
        group.last_updated = None;
        let updated = groups
            .update_with_secret_intents(&group, Vec::new(), &mut permit)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.name, "renamed");
        assert_eq!(updated.created, stored.created);
        assert!(updated.last_updated >= stored.last_updated);
        let (page, total) = groups
            .list_paginated(None, None, &FhrpGroupFilter::default(), None)
            .await
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(page[0].id, group.id);

        let interface_id = Uuid::new_v4();
        sqlx::query("INSERT INTO dcim_interface (id, custom_field_data, name, label, description, mark_connected, enabled, _name, type, mgmt_only) VALUES ($1,'{}','eth0','','',false,true,'eth0','virtual',false)")
            .bind(interface_id).execute(&pool).await.unwrap();
        let mut assignment = FhrpGroupAssignment {
            id: Uuid::new_v4(),
            group_id: group.id,
            interface_type: "dcim.interface".into(),
            interface_id,
            priority: 255,
            external_id: Some(456),
            piping_synced_at: group.piping_synced_at,
            ..Default::default()
        };
        let created = assignments.create(&assignment, &mut permit).await.unwrap();
        assignment.created = created.created;
        assignment.last_updated = created.last_updated;
        assert_eq!(
            serde_json::to_value(&assignment).unwrap(),
            serde_json::to_value(&created).unwrap()
        );
        let stored_assignment = assignments.get_by_id(assignment.id).await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&assignment).unwrap(),
            serde_json::to_value(&stored_assignment).unwrap()
        );
        let mut duplicate = assignment.clone();
        duplicate.id = Uuid::new_v4();
        assert!(matches!(
            assignments.create(&duplicate, &mut permit).await,
            Err(AppError::Conflict(_))
        ));
        assignment.priority = 0;
        assignments
            .update(&assignment, &mut permit)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            assignments
                .get_by_id(assignment.id)
                .await
                .unwrap()
                .unwrap()
                .priority,
            0
        );
        assignment.interface_type = "virtualization.vminterface".into();
        assert!(matches!(
            assignments.update(&assignment, &mut permit).await,
            Err(AppError::Validation(_))
        ));
        assignment.interface_type = "dcim.interface".into();
        assignment.interface_id = Uuid::new_v4();
        assert!(matches!(
            assignments.update(&assignment, &mut permit).await,
            Err(AppError::Validation(_))
        ));
        let (page, total) = assignments
            .list_paginated(
                Some(1),
                Some(999),
                FhrpGroupAssignmentFilter::default(),
                None,
            )
            .await
            .unwrap();
        assert!(page.is_empty());
        assert_eq!(total, 1);
        assignments
            .delete(assignment.id, &mut permit)
            .await
            .unwrap();
        assert!(
            assignments
                .get_by_id(assignment.id)
                .await
                .unwrap()
                .is_none()
        );
        groups.delete(group.id, &mut permit).await.unwrap();
        assert!(groups.get_by_id(group.id).await.unwrap().is_none());
    }
}
