//! Provider Network repository — CRUD over `circuits_providernetwork`.
//!
//! Runtime sqlx only (`sqlx::query` + `.bind`) so the crate type-checks and the
//! contract verifies via `cargo check` without a database.
//!
//! `circuits.providernetwork` is a registered coarse public content type: its
//! closed projection is the `object_type` discriminator, the registry declares no
//! additional attribute keys, and the row addresses itself plus its required
//! `provider` reference. Its read predicate is therefore the row id; the
//! hydrated `provider_name` label is decided separately through the referenced
//! `circuits.provider` row, so a provider the caller may not read contributes no
//! name while the structural `provider_id` and the network row stay visible.
//!
//! Every mutation is decided by the canonical [`InventoryMutationAuthorizer`]
//! inside the write transaction, and the returned record is read back from the
//! database inside that transaction, so the response is the stored row rather
//! than an echo of the payload. A mutation only ever authorizes the network
//! object itself plus the provider row a create/update newly attaches; it never
//! demands a standalone read of the network being written.
//!
//! The payload owns `name`, `provider_id`, `service_id`, `description` and
//! `comments` only. `owner_id`, `tags`, the custom-field document and the import
//! watermark (`external_id`, `piping_synced_at`) are absent by construction: the
//! statements below do not name those columns, so a stored value keeps its own
//! owner. `service_id` stays free text: it is not a relation and gains no new
//! validation here.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

/// The canonical content type of a provider-network row.
pub const PROVIDER_NETWORK_CONTENT_TYPE: &str = "circuits.providernetwork";

/// The content type of the provider row a network requires, used both for the
/// newly attached reference decision and for the hydrated `provider_name` label.
pub const PROVIDER_NETWORK_PROVIDER_CONTENT_TYPE: &str = "circuits.provider";

pub const PROVIDER_NETWORK_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "q.name", "inventory.providerNetworks.columns.name"),
    // The provider column sorts by the projected label alias, never by the
    // joined raw name: a provider the caller may not read projects `NULL` there,
    // so the ordering cannot compare a name that is not visible.
    ListColumn::fk_filter(
        "provider",
        "q.provider_name",
        "provider_id",
        "pn.provider_id",
        "providers",
        "inventory.providerNetworks.columns.provider",
    ),
    ListColumn::sortable(
        "service_id",
        "q.service_id",
        "inventory.providerNetworks.columns.serviceId",
    ),
    ListColumn::sortable(
        "description",
        "q.description",
        "inventory.providerNetworks.columns.description",
    ),
    ListColumn::sortable(
        "comments",
        "q.comments",
        "inventory.providerNetworks.columns.comments",
    ),
];

/// Representation of a `circuits_providernetwork` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct ProviderNetworkRecord {
    pub id: Uuid,
    pub provider_id: Uuid,
    pub name: String,
    pub service_id: String,
    pub description: String,
    pub comments: String,
    pub custom_fields: Option<serde_json::Value>,
}

/// Hydrated list row for `circuits_providernetwork` — includes the provider name
/// resolved for the collection list endpoint. `provider_name` is `None` when the
/// referenced provider is missing or not readable by the caller.
#[derive(Debug, Clone)]
pub struct ProviderNetworkListItem {
    pub record: ProviderNetworkRecord,
    pub provider_name: Option<String>,
}

/// Input for creating a new `circuits_providernetwork` row.
#[derive(Debug, Clone)]
pub struct NewProviderNetwork {
    pub id: Uuid,
    pub provider_id: Uuid,
    pub name: String,
    pub service_id: Option<String>,
    pub description: Option<String>,
    pub comments: Option<String>,
}

/// Fields that may be updated on an existing `circuits_providernetwork` row.
///
/// An omitted (`None`) field keeps its locked stored value, which is also how the
/// request DTO spells an explicit JSON `null` for these columns.
#[derive(Debug, Clone)]
pub struct UpdateProviderNetwork {
    pub provider_id: Option<Uuid>,
    pub name: Option<String>,
    pub service_id: Option<String>,
    pub description: Option<String>,
    pub comments: Option<String>,
}

/// Selection, paging, filtering and ordering for the provider-network
/// collection, plus the caller's typed Inventory row predicate and the separate
/// predicate of the provider label it hydrates.
pub struct ProviderNetworkListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub provider_ids: Vec<Uuid>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    /// The network row predicate; a hidden row is absent from page and total.
    pub visibility: Option<&'a VisibilityPredicate>,
    /// The provider label predicate; a hidden provider keeps `provider_id` but
    /// contributes no name.
    pub provider_visibility: Option<&'a VisibilityPredicate>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ProviderNetworkRepository: Send + Sync {
    /// The one provider-network read. `visibility` is the caller's typed
    /// Inventory row predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ProviderNetworkRecord>, AppError>;
    /// The filtered candidate set of one provider-network page. The caller's row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list_hydrated(
        &self,
        params: ProviderNetworkListParams<'_>,
    ) -> Result<(Vec<ProviderNetworkListItem>, i64), AppError>;
    /// Insert one network after the canonical `Create` decision and the `Read`
    /// decision on the provider it attaches, and return the stored read-back.
    async fn create(
        &self,
        new_provider_network: &NewProviderNetwork,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ProviderNetworkRecord, AppError>;
    /// Replace the payload's own columns on the locked row after the `Update`
    /// decision and, only for a newly attached provider, its `Read` decision.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateProviderNetwork,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ProviderNetworkRecord>, AppError>;
    /// Insert a batch on the request's own transaction: every candidate and its
    /// provider reference is decided before the first insert, an authority
    /// refusal rolls the whole batch back, and a row conflict stays a per-item
    /// error while its siblings keep their outcomes.
    async fn bulk_create(
        &self,
        items: &[NewProviderNetwork],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<ProviderNetworkRecord>, AppError>;
    /// Delete the requested identity after the `Delete` decision and the shared
    /// FK guard, and report how many rows the guard removed.
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<u64, AppError>;
}

#[derive(Clone)]
pub struct SqlxProviderNetworkRepository {
    pool: PgPool,
}

/// The row projection shared by the list page, the detail read, the locked
/// preimage and the stored result of a write.
macro_rules! provider_network_row_columns {
    () => {
        r#"
    pn.id, pn.provider_id, pn.name, pn.service_id, pn.description, pn.comments,
    pn.custom_field_data
"#
    };
}

impl SqlxProviderNetworkRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<ProviderNetworkRecord, AppError> {
        Ok(ProviderNetworkRecord {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read provider_network id: {}", e))
            })?,
            provider_id: row.try_get("provider_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read provider_network provider_id: {}",
                    e
                ))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!("Failed to read provider_network name: {}", e))
            })?,
            service_id: row.try_get("service_id").map_err(|e| {
                AppError::Database(format!("Failed to read provider_network service_id: {}", e))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read provider_network description: {}",
                    e
                ))
            })?,
            comments: row.try_get("comments").map_err(|e| {
                AppError::Database(format!("Failed to read provider_network comments: {}", e))
            })?,
            custom_fields: col(row, "custom_field_data")?,
        })
    }

    fn definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(PROVIDER_NETWORK_CONTENT_TYPE).ok_or_else(|| {
            AppError::Internal("Provider network content type is not registered".into())
        })
    }

    fn provider_definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(PROVIDER_NETWORK_PROVIDER_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("Provider content type is not registered".into()))
    }

    /// The exact policy projection: `circuits.providernetwork` is a registered
    /// coarse public type, so its closed projection is the `object_type`
    /// discriminator and the registry declares no additional attribute keys.
    /// The candidate, the locked original and the stored result project
    /// identically.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": PROVIDER_NETWORK_CONTENT_TYPE })
    }

    /// The one canonical provider-network write transaction. Isolation and the
    /// shared membership/graph/field-catalog locks match every other native
    /// Inventory writer, so the request decides against authority that is
    /// current when its row, reference and catalog locks are granted.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *transaction)
            .await?;
        crate::inventory::infrastructure::persistence::repositories::write_transaction::initialize(
            &mut transaction,
        )
        .await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// Authorize one newly attached `circuits.provider` row for `Read` on its own
    /// persisted identity, locked `FOR SHARE` first so authority is decided on
    /// the row that will actually be referenced. The canonical content-type
    /// registry names the table and the declared facet keys, so `circuits.provider`
    /// reaches the evaluator as its closed coarse projection.
    async fn authorize_provider(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        provider_id: Uuid,
    ) -> Result<(), AppError> {
        let definition = Self::provider_definition()?;
        let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
        query
            .push(definition.table)
            .push(" t WHERE t.id = ")
            .push_bind(provider_id)
            .push(" FOR SHARE");
        let row: Option<serde_json::Value> = query
            .build_query_scalar()
            .fetch_optional(&mut **transaction)
            .await?;
        let row = row.ok_or_else(|| AppError::Validation("provider_id does not exist".into()))?;
        let declared =
            content_type::inventory_type_attribute_keys(PROVIDER_NETWORK_PROVIDER_CONTENT_TYPE)
                .ok_or_else(|| {
                    AppError::Internal("Provider reference type has no inventory policy".into())
                })?;
        let mut attributes = serde_json::Map::new();
        attributes.insert(
            "object_type".to_string(),
            serde_json::json!(PROVIDER_NETWORK_PROVIDER_CONTENT_TYPE),
        );
        for key in declared {
            let value = row.get(*key).ok_or_else(|| {
                AppError::Internal(format!(
                    "Provider reference projection omits declared key {key}"
                ))
            })?;
            attributes.insert((*key).to_string(), value.clone());
        }
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Read,
                provider_id,
                serde_json::Value::Object(attributes),
            )
            .await
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for which values the request actually changes.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<ProviderNetworkRecord>, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            provider_network_row_columns!(),
            " FROM circuits_providernetwork pn WHERE pn.id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock provider_network: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds rather than what the payload asked for.
    async fn stored_row(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<ProviderNetworkRecord, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            provider_network_row_columns!(),
            " FROM circuits_providernetwork pn WHERE pn.id = $1"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to reload provider_network: {}", e)))?
        .ok_or_else(|| AppError::NotFound("Provider Network not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Insert the scalar row. Only the payload's columns and the `NOT NULL`
    /// column without a schema default (`custom_field_data`) are named: `tags`,
    /// `owner_id`, `external_id` and `piping_synced_at` keep their own owners'
    /// defaults. `service_id`, `description` and `comments` are `NOT NULL`
    /// without a schema default, so an omitted value is stored as the empty
    /// string, which is also what the stored-row response then carries.
    async fn insert_scalar(
        connection: &mut PgConnection,
        item: &NewProviderNetwork,
    ) -> Result<(), AppError> {
        let service_id = item.service_id.clone().unwrap_or_default();
        let description = item.description.clone().unwrap_or_default();
        let comments = item.comments.clone().unwrap_or_default();

        sqlx::query(
            r#"
            INSERT INTO circuits_providernetwork (
                id, custom_field_data, provider_id, name, service_id, description, comments
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6)
            "#,
        )
        .bind(item.id)
        .bind(item.provider_id)
        .bind(&item.name)
        .bind(&service_id)
        .bind(&description)
        .bind(&comments)
        .execute(connection)
        .await
        .map_err(classify_sqlx_error_owned)?;
        Ok(())
    }

    /// The caller's row predicate as a correlated `EXISTS` over the same
    /// `circuits_providernetwork` row under the canonical `t` alias, so the
    /// shared visibility columns render unchanged while the candidate query keeps
    /// its own `pn` alias.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        builder.push("EXISTS (SELECT 1 FROM circuits_providernetwork t WHERE t.id = pn.id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::definition()?),
        );
        builder.push(")");
        Ok(())
    }

    /// The hydrated provider label: the joined `p.name` only when the caller may
    /// read that exact provider row. A hidden or missing provider projects
    /// `NULL`, and this alias is the only expression search and ordering see.
    fn push_provider_label(
        builder: &mut QueryBuilder<Postgres>,
        provider_visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let Some(predicate) = provider_visibility else {
            builder.push("p.name AS provider_name");
            return Ok(());
        };
        builder.push(
            "CASE WHEN EXISTS (SELECT 1 FROM circuits_provider t WHERE t.id = pn.provider_id AND ",
        );
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::provider_definition()?),
        );
        builder.push(") THEN p.name ELSE NULL END AS provider_name");
        Ok(())
    }

    /// The one hydrated-candidate projection: row columns, the scoped provider
    /// label alias and the filter/row predicates. The page, its total and an
    /// empty page are all built from this same filtered set.
    fn push_candidates(
        builder: &mut QueryBuilder<Postgres>,
        params: &ProviderNetworkListParams<'_>,
    ) -> Result<(), AppError> {
        builder.push("SELECT ");
        builder.push(provider_network_row_columns!());
        builder.push(", ");
        Self::push_provider_label(builder, params.provider_visibility)?;
        builder.push(
            " FROM circuits_providernetwork pn \
             LEFT JOIN circuits_provider p ON p.id = pn.provider_id",
        );
        let mut where_state = WhereState::new();
        push_uuid_in(
            builder,
            &mut where_state,
            "pn.provider_id",
            &params.provider_ids,
        );
        if let Some(predicate) = params.visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    /// The free-text search runs over the projected row and label aliases only,
    /// so it can neither match nor disclose a provider the caller cannot read.
    fn push_search(builder: &mut QueryBuilder<Postgres>, search: Option<&str>) {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "q.name",
                "q.service_id",
                "q.description",
                "q.comments",
                "q.provider_name",
            ],
            search,
        );
    }

    async fn count_filtered(
        &self,
        params: &ProviderNetworkListParams<'_>,
    ) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM (");
        Self::push_candidates(&mut builder, params)?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count provider_networks: {}", e)))
    }
}

impl ProviderNetworkRepository for SqlxProviderNetworkRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ProviderNetworkRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(provider_network_row_columns!());
        builder.push(" FROM circuits_providernetwork pn WHERE pn.id = ");
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load provider_network: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_hydrated(
        &self,
        params: ProviderNetworkListParams<'_>,
    ) -> Result<(Vec<ProviderNetworkListItem>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;

        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT q.*, COUNT(*) OVER() AS total_count FROM (");
        Self::push_candidates(&mut builder, &params)?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        push_order_by(
            &mut builder,
            PROVIDER_NETWORK_COLUMNS,
            params.sort.as_ref(),
            "q.name ASC, q.id",
        );
        if params.sort.is_some() {
            builder.push(", q.id");
        }
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!("Failed to list provider_networks hydrated: {}", e))
        })?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read provider_network total_count: {}",
                    e
                ))
            })?,
            // The empty page must report the same filtered total, never the
            // unfiltered row count.
            None => self.count_filtered(&params).await?,
        };

        let items = rows
            .iter()
            .map(|row| {
                Ok(ProviderNetworkListItem {
                    record: Self::parse_row(row)?,
                    provider_name: col(row, "provider_name")?,
                })
            })
            .collect::<Result<Vec<ProviderNetworkListItem>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_provider_network: &NewProviderNetwork,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ProviderNetworkRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The object decision precedes every data-dependent guard, so an
        // unauthorized caller cannot probe the referenced provider or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_provider_network.id,
                Self::projection(),
            )
            .await?;
        // A create has no preimage, so its provider is always newly attached.
        Self::authorize_provider(
            &mut transaction,
            authorize,
            new_provider_network.provider_id,
        )
        .await?;

        Self::insert_scalar(&mut *transaction, new_provider_network).await?;
        // The insert and its FK/trigger waits can outlive the first decisions;
        // replay the stored identity and the attached provider before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_provider_network.id,
                Self::projection(),
            )
            .await?;
        Self::authorize_provider(
            &mut transaction,
            authorize,
            new_provider_network.provider_id,
        )
        .await?;
        let stored = Self::stored_row(&mut *transaction, new_provider_network.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateProviderNetwork,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ProviderNetworkRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row before the write, so an
        // unauthorized caller can never observe stored state through a conflict
        // or a data error.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;

        let provider_id = changes.provider_id.unwrap_or(original.provider_id);
        // Only a newly attached provider is an actual reference decision: the
        // stored provider the payload does not change needs no new read right.
        if provider_id != original.provider_id {
            Self::authorize_provider(&mut transaction, authorize, provider_id).await?;
        }

        let name = changes.name.clone().unwrap_or(original.name);
        let service_id = changes.service_id.clone().unwrap_or(original.service_id);
        let description = changes.description.clone().unwrap_or(original.description);
        let comments = changes.comments.clone().unwrap_or(original.comments);

        // The payload edits only its own columns. Tags, the owner, the
        // custom-field document and the import metadata belong to other owners
        // and are never reset here.
        let result = sqlx::query(
            r#"
            UPDATE circuits_providernetwork
            SET provider_id = $2, name = $3, service_id = $4, description = $5, comments = $6
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(provider_id)
        .bind(&name)
        .bind(&service_id)
        .bind(&description)
        .bind(&comments)
        .execute(&mut *transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Provider Network not found".to_string()));
        }

        // Replay immediately before commit; the update may have waited on a
        // trigger or row lock.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        if provider_id != original.provider_id {
            Self::authorize_provider(&mut transaction, authorize, provider_id).await?;
        }
        let stored = Self::stored_row(&mut *transaction, id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn bulk_create(
        &self,
        items: &[NewProviderNetwork],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<super::super::bulk_insert::BulkCreateResult<ProviderNetworkRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // A deferred constraint violation would otherwise surface at the final
        // commit and roll back valid items too, so this batch checks its
        // constraints per item, exactly like every partial-success bulk insert.
        super::super::bulk_insert::prepare(&mut transaction).await?;

        // Every candidate and its attached provider is decided before the first
        // insert. An authority refusal is a request error and the whole batch is
        // rolled back: a partially authorized batch would let an unauthorized
        // item hide behind an authorized sibling.
        for item in items {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    item.id,
                    Self::projection(),
                )
                .await?;
            Self::authorize_provider(&mut transaction, authorize, item.provider_id).await?;
        }

        let created = super::super::bulk_insert::execute_in_transaction_with_savepoint(
            &mut transaction,
            items,
            |savepoint, item| {
                Box::pin(async move {
                    if let Err(error) =
                        SqlxProviderNetworkRepository::insert_scalar(&mut **savepoint, item).await
                    {
                        return Err(format!(
                            "Failed to insert provider_network '{}': {error}",
                            item.name
                        ));
                    }
                    SqlxProviderNetworkRepository::stored_row(&mut **savepoint, item.id)
                        .await
                        .map_err(|error| {
                            format!("Failed to insert provider_network '{}': {error}", item.name)
                        })
                })
            },
        )
        .await?;

        // Only the candidates that actually persisted are replayed, on their
        // stored provider reference.
        for row in &created.created {
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Create,
                    row.id,
                    Self::projection(),
                )
                .await?;
            Self::authorize_provider(&mut transaction, authorize, row.provider_id).await?;
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!(
                "Failed to commit bulk provider_network insert: {}",
                e
            ))
        })?;
        Ok(created)
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<u64, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The existing missing-id contract is kept: Delete authority is decided
        // on the requested identity even when the row is absent, so an
        // unauthorized caller gets the same refusal either way while an
        // authorized request keeps its zero-row 204.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        // Inbound `circuits_circuittermination._provider_network_id` and
        // `circuits_virtualcircuit.provider_network_id` are real blocking foreign
        // keys. The guard reports that block instead of detaching, cascading or
        // cleaning up the referencing rows.
        let deleted = super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "circuits_providernetwork",
            id,
        )
        .await?;
        // The guard scans referencing rows after the first decision; re-authorize
        // the same identity before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        transaction.commit().await?;
        Ok(deleted)
    }
}
