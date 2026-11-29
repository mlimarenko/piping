//! Provider repository — CRUD over `circuits_provider`.
//!
//! Runtime sqlx only (`sqlx::query` + `.bind`) so the crate type-checks and the
//! contract verifies via `cargo check` without a database.
//!
//! `circuits.provider` is a registered coarse public content type: its closed
//! projection is the `object_type` discriminator, the registry declares no
//! additional attribute keys, and the row addresses nothing but itself, so its
//! read predicate is the row id and its payload edits `name`, `slug`,
//! `description` and `comments`. Every mutation is decided by the canonical
//! [`InventoryMutationAuthorizer`] inside the write transaction, and the
//! returned record is read back from the database inside that transaction, so
//! the response is the stored row rather than an echo of the payload.
//!
//! The payload never owns `owner_id`, `tags`, the custom-field document or the
//! import watermark (`external_id`, `piping_synced_at`): the statements below do
//! not name those columns, so a stored value keeps its own owner. `comments` is
//! part of this payload, unlike the circuit-type catalog where it is not.
//!
//! The port has no `bulk_create`: the REST bulk route runs the same
//! per-item canonical writer, so every item keeps its own transaction,
//! authority decision and outcome.

use std::collections::BTreeSet;

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::super::push_uuid_in;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::Provider;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

/// The canonical content type of a circuit-provider row.
pub const PROVIDER_CONTENT_TYPE: &str = "circuits.provider";

/// The canonical content type of an ASN row linked via `circuits_provider_asns`.
pub const PROVIDER_ASN_CONTENT_TYPE: &str = "ipam.asn";

/// Deduplicate and sort ASN IDs deterministically before validating and persisting
/// `circuits_provider_asns` links.
pub fn normalize_provider_asn_ids(ids: &[Uuid]) -> Vec<Uuid> {
    let unique: BTreeSet<Uuid> = ids.iter().copied().collect();
    unique.into_iter().collect()
}

/// Return only the ASN IDs newly attached by a write compared to the locked preimage.
pub fn newly_attached_provider_asn_ids(existing: &[Uuid], desired: &[Uuid]) -> Vec<Uuid> {
    let current: BTreeSet<Uuid> = existing.iter().copied().collect();
    normalize_provider_asn_ids(desired)
        .into_iter()
        .filter(|id| !current.contains(id))
        .collect()
}

pub const PROVIDER_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "t.name", "inventory.resources.fields.name"),
    ListColumn::sortable("slug", "t.slug", "inventory.resources.fields.slug"),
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

/// The row projection shared by the list page, the detail read, the locked
/// preimage and the stored result of a write.
macro_rules! provider_row_columns {
    () => {
        r#"
    t.id, t.name, t.slug, t.description, t.comments, t.custom_field_data,
    COALESCE(
        ARRAY(
            SELECT pa.asn_id
            FROM circuits_provider_asns pa
            WHERE pa.provider_id = t.id
            ORDER BY pa.asn_id
        ),
        ARRAY[]::uuid[]
    ) AS asn_ids
"#
    };
}

/// The payload-owned columns of one provider write.
///
/// `asn_ids` uses explicit keep/set/clear semantics:
/// - `None`: preserve existing `circuits_provider_asns` rows untouched.
/// - `Some(vec![])`: clear all `circuits_provider_asns` rows for this provider.
/// - `Some(ids)`: replace the linked ASN set atomically after authorizing newly attached ASNs.
#[derive(Debug, Clone)]
pub struct ProviderWrite {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub description: String,
    pub comments: String,
    pub asn_ids: Option<Vec<Uuid>>,
}

/// Selection, paging, filtering and ordering for the provider collection, plus
/// the caller's typed Inventory row predicate.
pub struct ProviderListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub asn_id: Vec<Uuid>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    pub visibility: Option<&'a VisibilityPredicate>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ProviderRepository: Send + Sync {
    /// The one provider read. `visibility` is the caller's typed Inventory row
    /// predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        provider_id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<Provider>, AppError>;
    /// The filtered candidate set of one provider page. The caller's typed row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list_paginated(
        &self,
        params: ProviderListParams<'_>,
    ) -> Result<(Vec<Provider>, i64), AppError>;
    /// Insert one provider, decided by the canonical authorizer on the candidate
    /// row, and return the stored read-back.
    async fn create(
        &self,
        new_provider: &ProviderWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Provider, AppError>;
    /// Replace the payload's own columns on the locked row after the `Update`
    /// decision and return the stored read-back. A missing row is `None`.
    async fn update(
        &self,
        provider: &ProviderWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<Provider>, AppError>;
    /// Delete the requested identity after the `Delete` decision and the shared
    /// FK guard, and report how many rows the guard removed.
    async fn delete(
        &self,
        provider_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<u64, AppError>;
}

#[derive(Clone)]
pub struct SqlxProviderRepository {
    pool: PgPool,
}

impl SqlxProviderRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_provider_row(row: &PgRow) -> Result<Provider, AppError> {
        Ok(Provider {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read provider id: {}", e)))?,
            name: row
                .try_get("name")
                .map_err(|e| AppError::Database(format!("Failed to read provider name: {}", e)))?,
            slug: row
                .try_get("slug")
                .map_err(|e| AppError::Database(format!("Failed to read provider slug: {}", e)))?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!("Failed to read provider description: {}", e))
            })?,
            comments: row.try_get("comments").map_err(|e| {
                AppError::Database(format!("Failed to read provider comments: {}", e))
            })?,
            asn_ids: row.try_get("asn_ids").map_err(|e| {
                AppError::Database(format!("Failed to read provider asn_ids: {}", e))
            })?,
            custom_fields: col(row, "custom_field_data")?,
        })
    }

    fn definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(PROVIDER_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("Provider content type is not registered".into()))
    }

    /// The exact policy projection: `circuits.provider` is a registered coarse
    /// public type, so its closed projection is the `object_type` discriminator
    /// and the registry declares no additional attribute keys. The candidate, the
    /// locked original and the stored result project identically.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": PROVIDER_CONTENT_TYPE })
    }

    /// The caller's row predicate rendered against the `circuits_provider` row
    /// under the canonical `t` alias. The declared projection carries no facet
    /// column, so only the row id decides a row, exactly as the registry states.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::definition()?),
        );
        Ok(())
    }

    /// The one canonical provider write transaction. Isolation and the shared
    /// membership/graph/field-catalog locks match every other native Inventory
    /// writer, so the request decides against authority that is current when its
    /// row and catalog locks are granted.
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

    /// Lock the persisted row the payload replaces.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<Provider>, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            provider_row_columns!(),
            " FROM circuits_provider t WHERE t.id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock provider: {}", e)))?;
        row.map(|row| Self::parse_provider_row(&row)).transpose()
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds rather than what the payload asked for.
    async fn stored_row(connection: &mut PgConnection, id: Uuid) -> Result<Provider, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            provider_row_columns!(),
            " FROM circuits_provider t WHERE t.id = $1"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to reload provider: {}", e)))?
        .ok_or_else(|| AppError::NotFound("Provider not found".to_string()))?;
        Self::parse_provider_row(&row)
    }

    /// Insert the scalar row. Only the payload's columns and the `NOT NULL`
    /// columns without a schema default (`custom_field_data`) are named: `tags`,
    /// `owner_id`, `external_id` and `piping_synced_at` keep their own owners'
    /// defaults.
    async fn insert_scalar(
        connection: &mut PgConnection,
        new_provider: &ProviderWrite,
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO circuits_provider (
                id, custom_field_data, name, slug, description, comments
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5)
            "#,
        )
        .bind(new_provider.id)
        .bind(&new_provider.name)
        .bind(&new_provider.slug)
        .bind(&new_provider.description)
        .bind(&new_provider.comments)
        .execute(connection)
        .await
        .map_err(classify_sqlx_error_owned)?;
        Ok(())
    }

    async fn authorize_attached_asns(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        asn_ids: &[Uuid],
    ) -> Result<(), AppError> {
        if asn_ids.is_empty() {
            return Ok(());
        }
        let definition = content_type::by_token(PROVIDER_ASN_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("ASN content type is not registered".into()))?;
        let declared = content_type::inventory_type_attribute_keys(PROVIDER_ASN_CONTENT_TYPE)
            .ok_or_else(|| AppError::Internal("ASN has no inventory policy".into()))?;

        for asn_id in asn_ids {
            let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
            query
                .push(definition.table)
                .push(" t WHERE t.id = ")
                .push_bind(*asn_id)
                .push(" FOR SHARE");
            let row: Option<serde_json::Value> = query
                .build_query_scalar()
                .fetch_optional(&mut **transaction)
                .await?;
            let row = row
                .ok_or_else(|| AppError::Validation(format!("asn_id {asn_id} does not exist")))?;
            let mut attributes = serde_json::Map::new();
            attributes.insert(
                "object_type".to_string(),
                serde_json::json!(PROVIDER_ASN_CONTENT_TYPE),
            );
            for key in declared {
                let value = row.get(*key).ok_or_else(|| {
                    AppError::Internal(format!("ASN projection omits declared key {key}"))
                })?;
                attributes.insert((*key).to_string(), value.clone());
            }
            authorize
                .authorize(
                    transaction.as_mut(),
                    Action::Read,
                    *asn_id,
                    serde_json::Value::Object(attributes),
                )
                .await?;
        }
        Ok(())
    }

    async fn sync_provider_asns(
        connection: &mut PgConnection,
        provider_id: Uuid,
        desired: &[Uuid],
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            DELETE FROM circuits_provider_asns
            WHERE provider_id = $1
              AND NOT (asn_id = ANY($2::uuid[]))
            "#,
        )
        .bind(provider_id)
        .bind(desired)
        .execute(&mut *connection)
        .await
        .map_err(classify_sqlx_error_owned)?;

        if !desired.is_empty() {
            sqlx::query(
                r#"
                INSERT INTO circuits_provider_asns (provider_id, asn_id)
                SELECT $1, desired_asn_id
                FROM unnest($2::uuid[]) AS desired_asn_id
                WHERE NOT EXISTS (
                    SELECT 1
                    FROM circuits_provider_asns existing
                    WHERE existing.provider_id = $1
                      AND existing.asn_id = desired_asn_id
                )
                "#,
            )
            .bind(provider_id)
            .bind(desired)
            .execute(&mut *connection)
            .await
            .map_err(classify_sqlx_error_owned)?;
        }
        Ok(())
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        params: &ProviderListParams<'_>,
    ) -> Result<(), AppError> {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &["t.name", "t.slug", "t.description", "t.comments"],
            params.search.as_deref(),
        );
        if !params.asn_id.is_empty() {
            where_state.and(builder);
            builder.push(
                "EXISTS (SELECT 1 FROM circuits_provider_asns pa WHERE pa.provider_id = t.id AND ",
            );
            let mut inner = WhereState::new();
            push_uuid_in(builder, &mut inner, "pa.asn_id", &params.asn_id);
            builder.push(")");
        }
        if let Some(predicate) = params.visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    async fn count_filtered(&self, params: &ProviderListParams<'_>) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::new("SELECT COUNT(*) FROM circuits_provider t");
        Self::push_list_filters(&mut builder, params)?;
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count providers: {}", e)))
    }
}

impl ProviderRepository for SqlxProviderRepository {
    async fn get_by_id(
        &self,
        provider_id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<Provider>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(provider_row_columns!());
        builder.push(" FROM circuits_provider t WHERE t.id = ");
        builder.push_bind(provider_id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load provider: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_provider_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_paginated(
        &self,
        params: ProviderListParams<'_>,
    ) -> Result<(Vec<Provider>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder
            .push(provider_row_columns!())
            .push(", COUNT(*) OVER() AS total_count FROM circuits_provider t");
        Self::push_list_filters(&mut builder, &params)?;
        push_order_by(
            &mut builder,
            PROVIDER_COLUMNS,
            params.sort.as_ref(),
            "t.name",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list providers: {}", e)))?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read provider total_count: {}", e))
            })?,
            // The empty page must report the same filtered total, never the
            // unfiltered row count.
            None => self.count_filtered(&params).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_provider_row)
            .collect::<Result<Vec<Provider>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_provider: &ProviderWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Provider, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The object decision precedes the insert, so an unauthorized caller
        // cannot probe a duplicate name or slug.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_provider.id,
                Self::projection(),
            )
            .await?;

        let desired_asns = new_provider
            .asn_ids
            .as_deref()
            .map(normalize_provider_asn_ids);
        if let Some(asns) = desired_asns.as_deref() {
            Self::authorize_attached_asns(&mut transaction, authorize, asns).await?;
        }

        Self::insert_scalar(&mut *transaction, new_provider).await?;
        if let Some(asns) = desired_asns.as_deref() {
            Self::sync_provider_asns(&mut *transaction, new_provider.id, asns).await?;
        }
        // The insert and its trigger waits can outlive the first decision; replay
        // the stored identity and attached ASNs before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_provider.id,
                Self::projection(),
            )
            .await?;
        if let Some(asns) = desired_asns.as_deref() {
            Self::authorize_attached_asns(&mut transaction, authorize, asns).await?;
        }
        let stored = Self::stored_row(&mut *transaction, new_provider.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        provider: &ProviderWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<Provider>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *transaction, provider.id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row before the write, so an
        // unauthorized caller can never observe stored state through a conflict
        // or a data error.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                provider.id,
                Self::projection(),
            )
            .await?;

        let desired_asns = provider.asn_ids.as_deref().map(normalize_provider_asn_ids);
        let newly_attached = desired_asns
            .as_deref()
            .map(|desired| newly_attached_provider_asn_ids(&original.asn_ids, desired))
            .unwrap_or_default();
        if !newly_attached.is_empty() {
            Self::authorize_attached_asns(&mut transaction, authorize, &newly_attached).await?;
        }

        // The payload edits only its own columns. Tags, the owner, the
        // custom-field document and the import metadata belong to other owners
        // and are never reset here.
        let result = sqlx::query(
            r#"
            UPDATE circuits_provider
            SET name = $2,
                slug = $3,
                description = $4,
                comments = $5
            WHERE id = $1
            "#,
        )
        .bind(provider.id)
        .bind(&provider.name)
        .bind(&provider.slug)
        .bind(&provider.description)
        .bind(&provider.comments)
        .execute(&mut *transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Provider not found".to_string()));
        }

        if let Some(asns) = desired_asns.as_deref() {
            Self::sync_provider_asns(&mut *transaction, provider.id, asns).await?;
        }

        // Replay immediately before commit; the write may have waited on a
        // trigger or row lock.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                provider.id,
                Self::projection(),
            )
            .await?;
        if !newly_attached.is_empty() {
            Self::authorize_attached_asns(&mut transaction, authorize, &newly_attached).await?;
        }
        let stored = Self::stored_row(&mut *transaction, provider.id).await?;
        transaction.commit().await?;
        Ok(Some(stored))
    }

    async fn delete(
        &self,
        provider_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<u64, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The existing missing-id contract is kept: Delete authority is decided
        // on the requested identity even when the row is absent, so an
        // unauthorized caller gets the same refusal either way.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                provider_id,
                Self::projection(),
            )
            .await?;
        // Inbound `circuits_circuit.provider_id`, `circuits_provider_asns`,
        // `circuits_provideraccount` and `circuits_providernetwork` are real
        // blocking foreign keys. The guard reports that block instead of
        // detaching the account/network rows or clearing the ASN links, and it
        // detaches only the provider's own secret bindings.
        let deleted = super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "circuits_provider",
            provider_id,
        )
        .await?;
        // The guard scans referencing rows after the first decision; re-authorize
        // the same identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                provider_id,
                Self::projection(),
            )
            .await?;
        transaction.commit().await?;
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_provider_asn_ids_deterministically() {
        let a = Uuid::parse_str("00000000-0000-4000-8000-000000000001").unwrap();
        let b = Uuid::parse_str("00000000-0000-4000-8000-000000000002").unwrap();
        assert_eq!(normalize_provider_asn_ids(&[b, a, b]), vec![a, b]);
        assert_eq!(normalize_provider_asn_ids(&[]), Vec::<Uuid>::new());
    }

    #[test]
    fn computes_only_newly_attached_asns_against_preimage() {
        let a = Uuid::parse_str("00000000-0000-4000-8000-000000000001").unwrap();
        let b = Uuid::parse_str("00000000-0000-4000-8000-000000000002").unwrap();
        let c = Uuid::parse_str("00000000-0000-4000-8000-000000000003").unwrap();
        assert_eq!(newly_attached_provider_asn_ids(&[a, b], &[b, c, c]), vec![c]);
        assert_eq!(newly_attached_provider_asn_ids(&[a, b], &[a]), Vec::<Uuid>::new());
        assert_eq!(newly_attached_provider_asn_ids(&[a], &[]), Vec::<Uuid>::new());
    }
}
