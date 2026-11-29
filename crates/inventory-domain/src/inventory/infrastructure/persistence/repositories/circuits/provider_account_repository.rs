//! Provider Account repository — CRUD over `circuits_provideraccount`.
//!
//! Runtime sqlx only (`sqlx::query` + `.bind`) so the crate type-checks and the
//! contract verifies via `cargo check` without a database.
//!
//! `circuits.provideraccount` is a registered coarse public content type: its
//! closed projection is the `object_type` discriminator, the registry declares no
//! additional attribute keys, and the row addresses itself plus its required
//! `provider` reference. Its read predicate is therefore the row id; the
//! hydrated `provider_name` label is decided separately through the referenced
//! `circuits.provider` row, so a provider the caller may not read contributes no
//! name while the structural `provider_id` and the account row stay visible.
//!
//! Every mutation is decided by the canonical [`InventoryMutationAuthorizer`]
//! inside the write transaction, and the returned record is read back from the
//! database inside that transaction, so the response is the stored row rather
//! than an echo of the payload. A mutation only ever authorizes the account
//! object itself plus the provider row a create/update newly attaches; it never
//! demands a standalone read of the account being written.
//!
//! The payload owns `account`, `name`, `provider_id`, `description` and
//! `comments` only. `owner_id`, `tags`, the custom-field document and the import
//! watermark (`external_id`, `piping_synced_at`) are absent by construction: no
//! statement below names those columns, so a stored value keeps its own owner.
//! `account` stays free text: the database's own `UNIQUE (provider_id, account)`
//! and the partial `(provider_id, name)` index are the only uniqueness rules and
//! this port adds none.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::ProviderAccount;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

/// The canonical content type of a provider-account row.
pub const PROVIDER_ACCOUNT_CONTENT_TYPE: &str = "circuits.provideraccount";

/// The content type of the provider row an account requires, used both for the
/// newly attached reference decision and for the hydrated `provider_name` label.
pub const PROVIDER_ACCOUNT_PROVIDER_CONTENT_TYPE: &str = "circuits.provider";

pub const PROVIDER_ACCOUNT_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "q.name", "inventory.providerAccounts.columns.name"),
    ListColumn::sortable(
        "account",
        "q.account",
        "inventory.providerAccounts.columns.account",
    ),
    // The provider column sorts by the projected label alias, never by the
    // joined raw name: a provider the caller may not read projects `NULL` there,
    // so the ordering cannot compare a name that is not visible.
    ListColumn::fk_filter(
        "provider",
        "q.provider_name",
        "provider_id",
        "pa.provider_id",
        "providers",
        "inventory.providerAccounts.columns.provider",
    ),
    ListColumn::sortable(
        "description",
        "q.description",
        "inventory.providerAccounts.columns.description",
    ),
    ListColumn::sortable(
        "comments",
        "q.comments",
        "inventory.providerAccounts.columns.comments",
    ),
];

/// Hydrated list row for `circuits_provideraccount` — includes the provider name
/// resolved for the collection list endpoint. `provider_name` is `None` when the
/// referenced provider is missing or not readable by the caller. The collection
/// DTO carries no custom-field column, so the hydrated `record` keeps its stored
/// document for the projection owner to drop, not for this read to rewrite.
#[derive(Debug, Clone)]
pub struct ProviderAccountListItem {
    pub record: ProviderAccount,
    pub provider_name: Option<String>,
}

/// The payload-owned columns of one provider-account write.
///
/// The custom-field document, `owner_id`, `tags` and the import watermark are
/// absent by construction: they belong to other owners and no statement here
/// rewrites them. `name`, `description` and `comments` are `NOT NULL` without a
/// schema default, so the route resolves an omitted or explicit-`null` value to
/// the empty string exactly as the request DTO spells it.
#[derive(Debug, Clone)]
pub struct ProviderAccountWrite {
    pub id: Uuid,
    pub account: String,
    pub name: String,
    pub provider_id: Uuid,
    pub description: String,
    pub comments: String,
}

/// Selection, paging, filtering and ordering for the provider-account
/// collection, plus the caller's typed Inventory row predicate and the separate
/// predicate of the provider label it hydrates.
pub struct ProviderAccountListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub provider_ids: Vec<Uuid>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    /// The account row predicate; a hidden row is absent from page and total.
    pub visibility: Option<&'a VisibilityPredicate>,
    /// The provider label predicate; a hidden provider keeps `provider_id` but
    /// contributes no name.
    pub provider_visibility: Option<&'a VisibilityPredicate>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ProviderAccountRepository: Send + Sync {
    /// The one provider-account read. `visibility` is the caller's typed
    /// Inventory row predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ProviderAccount>, AppError>;
    /// The filtered candidate set of one provider-account page. The caller's row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list_hydrated(
        &self,
        params: ProviderAccountListParams<'_>,
    ) -> Result<(Vec<ProviderAccountListItem>, i64), AppError>;
    /// Insert one account after the canonical `Create` decision and the `Read`
    /// decision on the provider it attaches, and return the stored read-back.
    async fn create(
        &self,
        new_account: &ProviderAccountWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ProviderAccount, AppError>;
    /// Replace the payload's own columns on the locked row after the `Update`
    /// decision and, only for a newly attached provider, its `Read` decision.
    async fn update(
        &self,
        account: &ProviderAccountWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ProviderAccount>, AppError>;
    /// Delete the requested identity after the `Delete` decision and the shared
    /// FK guard, and report how many rows the guard removed.
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<u64, AppError>;
}

#[derive(Clone)]
pub struct SqlxProviderAccountRepository {
    pool: PgPool,
}

/// The row projection shared by the list page, the detail read, the locked
/// preimage and the stored result of a write. The stored custom-field document
/// is read so the single-object response can be masked by its canonical owner;
/// no statement in this port ever rewrites it.
macro_rules! provider_account_row_columns {
    () => {
        r#"
    pa.id, pa.account, pa.name, pa.provider_id, pa.description, pa.comments,
    pa.custom_field_data
"#
    };
}

impl SqlxProviderAccountRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<ProviderAccount, AppError> {
        Ok(ProviderAccount {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read circuits_provideraccount id: {}", e))
            })?,
            account: row.try_get("account").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_provideraccount account: {}",
                    e
                ))
            })?,
            name: row.try_get("name").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_provideraccount name: {}",
                    e
                ))
            })?,
            provider_id: row.try_get("provider_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_provideraccount provider_id: {}",
                    e
                ))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_provideraccount description: {}",
                    e
                ))
            })?,
            comments: row.try_get("comments").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_provideraccount comments: {}",
                    e
                ))
            })?,
            custom_fields: col(row, "custom_field_data")?,
        })
    }

    fn definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(PROVIDER_ACCOUNT_CONTENT_TYPE).ok_or_else(|| {
            AppError::Internal("Provider account content type is not registered".into())
        })
    }

    fn provider_definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(PROVIDER_ACCOUNT_PROVIDER_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("Provider content type is not registered".into()))
    }

    /// The exact policy projection: `circuits.provideraccount` is a registered
    /// coarse public type, so its closed projection is the `object_type`
    /// discriminator and the registry declares no additional attribute keys.
    /// The candidate, the locked original and the stored result project
    /// identically.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": PROVIDER_ACCOUNT_CONTENT_TYPE })
    }

    /// The one canonical provider-account write transaction. Isolation and the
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
            content_type::inventory_type_attribute_keys(PROVIDER_ACCOUNT_PROVIDER_CONTENT_TYPE)
                .ok_or_else(|| {
                    AppError::Internal("Provider reference type has no inventory policy".into())
                })?;
        let mut attributes = serde_json::Map::new();
        attributes.insert(
            "object_type".to_string(),
            serde_json::json!(PROVIDER_ACCOUNT_PROVIDER_CONTENT_TYPE),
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

    /// Lock the persisted row the payload replaces.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<ProviderAccount>, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            provider_account_row_columns!(),
            " FROM circuits_provideraccount pa WHERE pa.id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock provider account: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds rather than what the payload asked for.
    async fn stored_row(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<ProviderAccount, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            provider_account_row_columns!(),
            " FROM circuits_provideraccount pa WHERE pa.id = $1"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to reload provider account: {}", e)))?
        .ok_or_else(|| AppError::NotFound("Provider account not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Insert the scalar row. Only the payload's columns and the `NOT NULL`
    /// column without a schema default (`custom_field_data`) are named: `tags`,
    /// `owner_id`, `external_id` and `piping_synced_at` keep their own owners'
    /// defaults.
    async fn insert_scalar(
        connection: &mut PgConnection,
        account: &ProviderAccountWrite,
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO circuits_provideraccount (
                id, custom_field_data, account, name, provider_id, description, comments
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6)
            "#,
        )
        .bind(account.id)
        .bind(&account.account)
        .bind(&account.name)
        .bind(account.provider_id)
        .bind(&account.description)
        .bind(&account.comments)
        .execute(connection)
        .await
        .map_err(classify_sqlx_error_owned)?;
        Ok(())
    }

    /// The caller's row predicate as a correlated `EXISTS` over the same
    /// `circuits_provideraccount` row under the canonical `t` alias, so the
    /// shared visibility columns render unchanged while the candidate query keeps
    /// its own `pa` alias.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        builder.push("EXISTS (SELECT 1 FROM circuits_provideraccount t WHERE t.id = pa.id AND ");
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
            "CASE WHEN EXISTS (SELECT 1 FROM circuits_provider t WHERE t.id = pa.provider_id AND ",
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
        params: &ProviderAccountListParams<'_>,
    ) -> Result<(), AppError> {
        builder.push("SELECT ");
        builder.push(provider_account_row_columns!());
        builder.push(", ");
        Self::push_provider_label(builder, params.provider_visibility)?;
        builder.push(
            " FROM circuits_provideraccount pa \
             LEFT JOIN circuits_provider p ON p.id = pa.provider_id",
        );
        let mut where_state = WhereState::new();
        push_uuid_in(
            builder,
            &mut where_state,
            "pa.provider_id",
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
                "q.account",
                "q.description",
                "q.comments",
                "q.provider_name",
            ],
            search,
        );
    }

    async fn count_filtered(
        &self,
        params: &ProviderAccountListParams<'_>,
    ) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM (");
        Self::push_candidates(&mut builder, params)?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count provider accounts: {}", e)))
    }
}

impl ProviderAccountRepository for SqlxProviderAccountRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ProviderAccount>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(provider_account_row_columns!());
        builder.push(" FROM circuits_provideraccount pa WHERE pa.id = ");
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load provider account: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_hydrated(
        &self,
        params: ProviderAccountListParams<'_>,
    ) -> Result<(Vec<ProviderAccountListItem>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;

        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT q.*, COUNT(*) OVER() AS total_count FROM (");
        Self::push_candidates(&mut builder, &params)?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        push_order_by(
            &mut builder,
            PROVIDER_ACCOUNT_COLUMNS,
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
            AppError::Database(format!("Failed to list provider accounts hydrated: {}", e))
        })?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read provider account total_count: {}",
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
                Ok(ProviderAccountListItem {
                    record: Self::parse_row(row)?,
                    provider_name: col(row, "provider_name")?,
                })
            })
            .collect::<Result<Vec<ProviderAccountListItem>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_account: &ProviderAccountWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ProviderAccount, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The object decision precedes every data-dependent guard, so an
        // unauthorized caller cannot probe the referenced provider or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_account.id,
                Self::projection(),
            )
            .await?;
        // A create has no preimage, so its provider is always newly attached.
        Self::authorize_provider(&mut transaction, authorize, new_account.provider_id).await?;

        Self::insert_scalar(&mut *transaction, new_account).await?;
        // The insert and its FK/trigger waits can outlive the first decisions;
        // replay the stored identity and the attached provider before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_account.id,
                Self::projection(),
            )
            .await?;
        Self::authorize_provider(&mut transaction, authorize, new_account.provider_id).await?;
        let stored = Self::stored_row(&mut *transaction, new_account.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        account: &ProviderAccountWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ProviderAccount>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *transaction, account.id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row before the write, so an
        // unauthorized caller can never observe stored state through a conflict
        // or a data error.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                account.id,
                Self::projection(),
            )
            .await?;

        // Only a newly attached provider is an actual reference decision: the
        // stored provider the payload does not change needs no new read right.
        if account.provider_id != original.provider_id {
            Self::authorize_provider(&mut transaction, authorize, account.provider_id).await?;
        }

        // The payload replaces every column it owns. Tags, the owner, the
        // custom-field document and the import metadata belong to other owners
        // and are never reset here.
        let result = sqlx::query(
            r#"
            UPDATE circuits_provideraccount
            SET account = $2,
                name = $3,
                provider_id = $4,
                description = $5,
                comments = $6
            WHERE id = $1
            "#,
        )
        .bind(account.id)
        .bind(&account.account)
        .bind(&account.name)
        .bind(account.provider_id)
        .bind(&account.description)
        .bind(&account.comments)
        .execute(&mut *transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Provider account not found".to_string()));
        }

        // Replay immediately before commit; the update may have waited on a
        // trigger or row lock.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                account.id,
                Self::projection(),
            )
            .await?;
        if account.provider_id != original.provider_id {
            Self::authorize_provider(&mut transaction, authorize, account.provider_id).await?;
        }
        let stored = Self::stored_row(&mut *transaction, account.id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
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
        // Inbound `circuits_circuit.provider_account_id` and
        // `circuits_virtualcircuit.provider_account_id` are real blocking foreign
        // keys. The guard reports that block instead of detaching, cascading or
        // cleaning up the referencing rows.
        let deleted = super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "circuits_provideraccount",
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
