use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Transaction};
use uuid::Uuid;

use super::super::super::list_query::{
    ListColumn, push_custom_field_filters, push_id_filter, push_string_in, push_uuid_in,
};
use super::super::helpers::derive_slug;
use super::super::repository::{SiteFilter, SiteRepository};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::custom_fields::domain::ApplicabilitySqlSubject;
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::dcim::site::SiteType;
use crate::inventory::domain::{Site, SiteListView};
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::{
    VisibilityColumns, push_visibility_expr,
};
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::WhereState;
use crate::shared::list_query::{ListOrdering, ListValueType, push_list_ordering};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

pub const SITE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "s.name", "name"),
    ListColumn::sortable("slug", "s.slug", "inventory.resources.fields.slug"),
    ListColumn::enum_filter("status", "s.status", "s.status", "status"),
    ListColumn::fk_filter(
        "tenant",
        "t.name",
        "tenant_id",
        "s.tenant_id",
        "Tenants",
        "inventory.resources.fields.tenant",
    ),
    ListColumn::fk_filter(
        "region",
        "r.name",
        "region_id",
        "s.region_id",
        "Regions",
        "inventory.resources.fields.region",
    ),
    ListColumn::fk_filter(
        "site_group",
        "sg.name",
        "site_group_id",
        "s.group_id",
        "Site Groups",
        "inventory.resources.fields.siteGroup",
    ),
    ListColumn::fk_filter(
        "site_type",
        "st.name",
        "site_type_id",
        "s.site_type_id",
        "Site Types",
        "inventory.resources.fields.siteType",
    ),
    ListColumn::sortable(
        "facility",
        "s.facility",
        "inventory.resources.fields.facility",
    ),
    ListColumn::sortable(
        "time_zone",
        "s.time_zone",
        "inventory.resources.fields.timeZone",
    ),
    ListColumn::sortable(
        "latitude",
        "s.latitude",
        "inventory.resources.fields.latitude",
    )
    .with_value_type(ListValueType::Decimal),
    ListColumn::sortable(
        "longitude",
        "s.longitude",
        "inventory.resources.fields.longitude",
    )
    .with_value_type(ListValueType::Decimal),
];

pub const SITE_TYPE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "st.name", "name"),
    ListColumn::sortable("slug", "st.slug", "inventory.resources.fields.slug"),
    ListColumn::sortable(
        "description",
        "st.description",
        "inventory.resources.fields.description",
    ),
];

/// Canonical content-type token of a Site Type, as the registry publishes it.
const SITE_TYPE_OBJECT_TYPE: &str = "dcim.sitetype";

/// The row predicate of `dcim.sitetype`. A registered coarse public type: the
/// projection carries the identity and the discriminator only, so a stored
/// constraint naming another facet is unrepresentable here and compiles to "no
/// row", never to an invented column.
const SITE_TYPE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "st.id",
    object_type: "'dcim.sitetype'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

/// The one Site Type single-row projection. A Site Type declares no tags, no
/// change dates and no typed policy attributes, so the stored fields are exactly
/// the catalog columns. The detail read and the writer's preimage/echo share it,
/// so a stored value cannot be read under two different projections.
const SITE_TYPE_SELECT_HEAD: &str = "SELECT st.id, st.name, st.slug, st.description, \
     st.custom_field_data AS custom_fields FROM dcim_sitetype st WHERE st.id = ";

/// The row-projection attributes of one Site Type object decision: the
/// discriminator only, because the class declares no typed keys.
fn site_type_policy_attributes() -> Value {
    json!({"object_type": SITE_TYPE_OBJECT_TYPE})
}

/// The one projection `parse_site_row` understands. Kept as a single constant
/// so the SELECT list and the parser cannot drift apart per call site.
/// (`SITE_COLUMNS` above is the DataTable filter allowlist — a different thing.)
macro_rules! site_row_columns {
    () => {
        "id, external_id, name, slug, status, tenant_id, region_id, \
     facility, time_zone, group_id, description, physical_address, \
     shipping_address, latitude::float8 AS latitude, \
     longitude::float8 AS longitude, comments, \
     COALESCE((SELECT array_agg(sa.asn_id ORDER BY sa.asn_id) FROM dcim_site_asns sa WHERE sa.site_id = dcim_site.id), '{}'::uuid[]) AS asn_ids, \
     tags, custom_field_data, piping_synced_at, site_type_id, \
     (SELECT name FROM dcim_sitetype WHERE id = dcim_site.site_type_id) AS site_type_name"
    };
}

/// Canonical content-type token of a Site, as the registry publishes it.
const SITE_OBJECT_TYPE: &str = "dcim.site";

/// One Site parent reference whose newly attached or moved value needs the
/// referenced row's persisted read authority.
#[derive(Clone, Copy)]
struct SiteReference {
    field: &'static str,
    table: &'static str,
    object_type: &'static str,
}

impl SiteReference {
    const TENANT: Self = Self {
        field: "tenant_id",
        table: "tenancy_tenant",
        object_type: "tenancy.tenant",
    };
    const REGION: Self = Self {
        field: "region_id",
        table: "dcim_region",
        object_type: "dcim.region",
    };
    const SITE_GROUP: Self = Self {
        field: "site_group_id",
        table: "dcim_sitegroup",
        object_type: "dcim.sitegroup",
    };
    const SITE_TYPE: Self = Self {
        field: "site_type_id",
        table: "dcim_sitetype",
        object_type: "dcim.sitetype",
    };
    const ASN: Self = Self {
        field: "asn_ids",
        table: "ipam_asn",
        object_type: "ipam.asn",
    };
}

/// Writable identity and policy attributes of one locked `dcim_site` row.
#[derive(sqlx::FromRow)]
struct SiteMutationPreimage {
    tenant_id: Option<Uuid>,
    region_id: Option<Uuid>,
    site_group_id: Option<Uuid>,
    site_type_id: Option<Uuid>,
    status: String,
    asn_ids: Vec<Uuid>,
}

/// The row attributes the `dcim.site` policy matrix projection supplies.
///
/// Exactly the registry-declared keys (`tenant_id`, `status`) plus the canonical
/// discriminator. Never `to_jsonb(dcim_site)`: that projection carries
/// `custom_field_data`, including secret-backed values, into the evaluator
/// context and any diagnostic that renders it.
fn site_policy_attributes(tenant_id: Option<Uuid>, status: &str) -> Value {
    json!({
        "object_type": SITE_OBJECT_TYPE,
        "tenant_id": tenant_id.map(|id| id.to_string()),
        "status": status,
    })
}

/// The status the write actually persists, including the column default.
fn effective_site_status(site: &Site) -> &str {
    site.status.as_deref().unwrap_or("active")
}

async fn load_site_preimage(
    transaction: &mut Transaction<'_, Postgres>,
    site_id: Uuid,
) -> Result<Option<SiteMutationPreimage>, AppError> {
    sqlx::query_as::<_, SiteMutationPreimage>(
        "SELECT tenant_id, region_id, group_id AS site_group_id, site_type_id, status, \
                COALESCE((SELECT array_agg(sa.asn_id ORDER BY sa.asn_id) \
                            FROM dcim_site_asns sa \
                           WHERE sa.site_id = dcim_site.id), '{}'::uuid[]) AS asn_ids \
         FROM dcim_site WHERE id = $1 FOR UPDATE",
    )
    .bind(site_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(crate::errors::classify_sqlx_error_owned)
}

/// Validate one attached reference against its persisted row, then authorize
/// `Read` on that row's canonical policy identity.
///
/// The referenced row's projection carries only its discriminator today (the
/// registry declares no typed attribute keys for these catalog types), so no
/// request-supplied attribute can reach the evaluator.
async fn authorize_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    reference: SiteReference,
    id: Uuid,
) -> Result<(), AppError> {
    let mut query = QueryBuilder::<Postgres>::new("SELECT id FROM ");
    query
        .push(reference.table)
        .push(" WHERE id = ")
        .push_bind(id);
    let exists: Option<Uuid> = query
        .build_query_scalar()
        .fetch_optional(&mut **transaction)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
    if exists.is_none() {
        return Err(AppError::Validation(format!(
            "{} reference does not exist",
            reference.field
        )));
    }
    authorize
        .authorize(
            transaction.as_mut(),
            Action::Read,
            id,
            json!({"object_type": reference.object_type}),
        )
        .await
}

/// Authorize every reference the write attaches or moves.
///
/// A create has no preimage, so every supplied reference is new. An update skips
/// a reference equal to the locked preimage value: metadata-only writes must not
/// demand read authority on rows the caller never changed, while a move to a
/// different or cleared value is still checked.
async fn authorize_new_references(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    site: &Site,
    previous: Option<&SiteMutationPreimage>,
) -> Result<(), AppError> {
    let create = previous.is_none();
    if let Some(id) = site.tenant_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.tenant_id))
    {
        authorize_reference(transaction, authorize, SiteReference::TENANT, id).await?;
    }
    if let Some(id) = site.region_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.region_id))
    {
        authorize_reference(transaction, authorize, SiteReference::REGION, id).await?;
    }
    if let Some(id) = site.site_group_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.site_group_id))
    {
        authorize_reference(transaction, authorize, SiteReference::SITE_GROUP, id).await?;
    }
    if let Some(id) = site.site_type_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.site_type_id))
    {
        authorize_reference(transaction, authorize, SiteReference::SITE_TYPE, id).await?;
    }
    let previous_asns = previous.map(|preimage| preimage.asn_ids.as_slice()).unwrap_or(&[]);
    for asn_id in normalize_site_asn_ids(&site.asn_ids) {
        if create || !previous_asns.contains(&asn_id) {
            authorize_reference(transaction, authorize, SiteReference::ASN, asn_id).await?;
        }
    }
    Ok(())
}

fn normalize_site_asn_ids(asn_ids: &[Uuid]) -> Vec<Uuid> {
    let mut normalized = asn_ids.to_vec();
    normalized.sort_unstable();
    normalized.dedup();
    normalized
}

async fn sync_site_asns(
    transaction: &mut Transaction<'_, Postgres>,
    site_id: Uuid,
    asn_ids: &[Uuid],
) -> Result<(), AppError> {
    let normalized = normalize_site_asn_ids(asn_ids);
    sqlx::query("DELETE FROM dcim_site_asns WHERE site_id = $1")
        .bind(site_id)
        .execute(&mut **transaction)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
    for asn_id in normalized {
        sqlx::query("INSERT INTO dcim_site_asns (site_id, asn_id) VALUES ($1, $2)")
            .bind(site_id)
            .bind(asn_id)
            .execute(&mut **transaction)
            .await
            .map_err(crate::errors::classify_sqlx_error_owned)?;
    }
    Ok(())
}

#[derive(Clone)]
pub struct SqlxSiteRepository {
    pool: PgPool,
}

impl SqlxSiteRepository {
    /// Load one Site Type row on the given connection, outside any row predicate.
    /// `lock` takes the persisted row `FOR UPDATE`: the writer's preimage, which
    /// the payload replaces and the mutation decision is taken on. The unlocked
    /// form is the writer's own merge read and its in-transaction echo.
    async fn load_site_type_row(
        connection: &mut PgConnection,
        id: Uuid,
        lock: bool,
    ) -> Result<Option<SiteType>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(SITE_TYPE_SELECT_HEAD);
        builder.push_bind(id);
        if lock {
            builder.push(" FOR UPDATE OF st");
        }
        builder
            .build_query_as::<SiteType>()
            .fetch_optional(&mut *connection)
            .await
            .map_err(crate::errors::classify_sqlx_error_owned)
    }

    /// The writer's own preimage read of one Site Type: a create/update merges the
    /// stored row before the canonical transaction decides the mutation. It claims
    /// no policy scope and renders no response.
    pub async fn load_site_type(&self, id: Uuid) -> Result<Option<SiteType>, AppError> {
        Self::load_site_type_row(&mut *self.pool.acquire().await?, id, false).await
    }

    /// The one Site Type detail read: the caller's typed Inventory row predicate
    /// decides the row.
    pub async fn get_visible_site_type(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<SiteType>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(SITE_TYPE_SELECT_HEAD);
        builder.push_bind(id);
        if !visibility.is_always() {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, visibility, &SITE_TYPE_VISIBILITY_COLUMNS);
        }
        builder
            .build_query_as::<SiteType>()
            .fetch_optional(&self.pool)
            .await
            .map_err(crate::errors::classify_sqlx_error_owned)
    }

    /// List Site Types under the caller's typed row predicate. The predicate is
    /// part of the search/filter set, so the page and its total agree and an empty
    /// page still reports the honest scoped count.
    pub async fn list_site_types(
        &self,
        limit: i64,
        offset: i64,
        search: Option<&str>,
        ordering: &ListOrdering,
        visibility: &VisibilityPredicate,
    ) -> Result<(Vec<SiteType>, i64), AppError> {
        let pattern = search.map(|value| format!("%{value}%"));
        let mut count =
            QueryBuilder::<Postgres>::new("SELECT count(*) FROM dcim_sitetype st WHERE (");
        count
            .push_bind(pattern.clone())
            .push("::text IS NULL OR st.name ILIKE ")
            .push_bind(pattern.clone())
            .push(")");
        if !visibility.is_always() {
            count.push(" AND ");
            push_visibility_expr(&mut count, visibility, &SITE_TYPE_VISIBILITY_COLUMNS);
        }
        let total: i64 = count
            .build_query_scalar()
            .fetch_one(&self.pool)
            .await
            .map_err(crate::errors::classify_sqlx_error_owned)?;
        let mut builder = QueryBuilder::<Postgres>::new(
            "SELECT st.id, st.name, st.slug, st.description, st.custom_field_data AS custom_fields FROM dcim_sitetype st WHERE (",
        );
        builder
            .push_bind(pattern)
            .push("::text IS NULL OR st.name ILIKE ")
            .push_bind(search.map(|value| format!("%{value}%")))
            .push(")");
        if !visibility.is_always() {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, visibility, &SITE_TYPE_VISIBILITY_COLUMNS);
        }
        push_list_ordering(
            &mut builder,
            ordering,
            "st.custom_field_data",
            ApplicabilitySqlSubject::Other,
            "st.id",
            &[],
            |builder| {
                builder.push("TRUE");
                Ok(())
            },
        )?;
        builder
            .push(" LIMIT ")
            .push_bind(limit)
            .push(" OFFSET ")
            .push_bind(offset);
        let rows = builder
            .build_query_as::<SiteType>()
            .fetch_all(&self.pool)
            .await
            .map_err(crate::errors::classify_sqlx_error_owned)?;
        Ok((rows, total))
    }

    /// The canonical catalog mutation transaction: READ COMMITTED so the decision
    /// taken after a lock wait sees the authority committed during it, then the
    /// native tag memberships. A Site Type is a catalog row and writes no hardware
    /// graph and no interface association.
    async fn begin_catalog_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        Ok(transaction)
    }

    /// Create or update one Site Type inside the canonical transaction: the
    /// field-catalog intent batch, the candidate decision, the write, its replay
    /// and the stored echo. `dcim.sitetype` has no references, so the payload
    /// attaches nothing that needs a `Read` decision.
    pub async fn save_site_type(
        &self,
        item: &SiteType,
        create: bool,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<SiteType, AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = self.begin_catalog_mutation().await?;
        lock_field_intent_batch(&mut tx, &inputs).await?;
        if !create {
            // The persisted preimage is locked `FOR UPDATE`: it is the row this
            // write replaces, and the decision below is taken on it. A missing row
            // keeps the established 404 contract.
            if Self::load_site_type_row(&mut tx, item.id, true)
                .await?
                .is_none()
            {
                return Err(AppError::NotFound("Site type not found".into()));
            }
        }
        // The object decision precedes the insert: a denied caller cannot probe a
        // conflict.
        let action = if create {
            Action::Create
        } else {
            Action::Update
        };
        authorize
            .authorize(
                tx.as_mut(),
                action.clone(),
                item.id,
                site_type_policy_attributes(),
            )
            .await?;
        let query = if create {
            "INSERT INTO dcim_sitetype (id, name, slug, description, custom_field_data) VALUES ($1, $2, $3, $4, $5)"
        } else {
            "UPDATE dcim_sitetype SET name=$2, slug=$3, description=$4, custom_field_data=$5 WHERE id=$1"
        };
        let result = sqlx::query(query)
            .bind(item.id)
            .bind(&item.name)
            .bind(&item.slug)
            .bind(&item.description)
            .bind(&item.custom_fields)
            .execute(&mut *tx)
            .await
            .map_err(crate::errors::classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Site type not found".into()));
        }
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut tx, inputs)
            .await?;
        // Replay immediately before commit: the write may have waited on the row
        // lock.
        authorize
            .authorize(tx.as_mut(), action, item.id, site_type_policy_attributes())
            .await?;
        let stored = Self::load_site_type_row(&mut tx, item.id, false)
            .await?
            .ok_or_else(|| AppError::Database("Saved site type disappeared".to_string()))?;
        tx.commit().await?;
        Ok(stored)
    }

    /// Delete one Site Type: the mutation decision on the requested identity, the
    /// locked preimage, the shared in-transaction guard and its replay.
    pub async fn delete_site_type(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<bool, AppError> {
        let mut tx = self.begin_catalog_mutation().await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Delete,
                id,
                site_type_policy_attributes(),
            )
            .await?;
        if Self::load_site_type_row(&mut tx, id, true).await?.is_none() {
            return Ok(false);
        }
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut tx,
            "dcim_sitetype",
            id,
        )
        .await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Delete,
                id,
                site_type_policy_attributes(),
            )
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        filter: &SiteFilter,
        search: Option<&str>,
    ) {
        let mut where_state = WhereState::new();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(
                builder,
                visibility,
                &VisibilityColumns {
                    id: "s.id",
                    object_type: "'dcim.site'",
                    role_id: "NULL::text",
                    site_id: "NULL::text",
                    region_id: "s.region_id",
                    tenant_id: "s.tenant_id",
                    platform_id: "NULL::text",
                    cluster_id: "NULL::text",
                    status: "s.status",
                    inventory_attributes: None,
                },
            );
        }
        push_id_filter(builder, &mut where_state, "s.id", filter.ids.as_deref());
        push_uuid_in(builder, &mut where_state, "s.region_id", &filter.region_id);
        push_uuid_in(builder, &mut where_state, "s.tenant_id", &filter.tenant_id);
        push_uuid_in(
            builder,
            &mut where_state,
            "s.site_type_id",
            &filter.site_type_id,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            "s.group_id",
            &filter.site_group_id,
        );
        push_string_in(builder, &mut where_state, "s.status", &filter.status);
        push_custom_field_filters(
            builder,
            &mut where_state,
            "s.custom_field_data",
            "s.id",
            &filter.custom_fields,
            |builder| {
                builder.push("TRUE");
            },
        );
        if let Some(search_term) = search {
            where_state.and(builder);
            builder.push("s.name ILIKE ");
            builder.push_bind(search_term.to_owned());
        }
    }

    /// Parse one `SITE_COLUMNS` row. Every caller selects exactly that list,
    /// so a missing column or a type mismatch is a programming error and fails
    /// the request with the column name — nothing is silently `None`.
    /// Nullability lives in the requested type: several columns are `NOT NULL`
    /// in the schema but optional in the NetBox-shaped domain model, and
    /// reading them as `Option` keeps that contract without swallowing errors.
    fn parse_site_row(row: &PgRow) -> Result<Site, AppError> {
        Ok(Site {
            id: col(row, "id")?,
            external_id: col(row, "external_id")?,
            name: col(row, "name")?,
            slug: col(row, "slug")?,
            status: col(row, "status")?,
            tenant_id: col(row, "tenant_id")?,
            region_id: col(row, "region_id")?,
            site_group_id: col(row, "group_id")?,
            site_type_id: col(row, "site_type_id")?,
            site_type_name: col(row, "site_type_name")?,
            facility: col(row, "facility")?,
            time_zone: col(row, "time_zone")?,
            description: col(row, "description")?,
            physical_address: col(row, "physical_address")?,
            shipping_address: col(row, "shipping_address")?,
            latitude: col(row, "latitude")?,
            longitude: col(row, "longitude")?,
            comments: col(row, "comments")?,
            asn_ids: col(row, "asn_ids")?,
            tags: col(row, "tags")?,
            custom_fields: col(row, "custom_field_data")?,
            piping_synced_at: col(row, "piping_synced_at")?,
        })
    }
}

impl SiteRepository for SqlxSiteRepository {
    async fn get_by_id(&self, site_id: Uuid) -> Result<Option<Site>, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            site_row_columns!(),
            " FROM dcim_site WHERE id = $1"
        ))
        .bind(site_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to load site: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_site_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<Site>, AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let rows = sqlx::query(concat!(
            "SELECT ",
            site_row_columns!(),
            " FROM dcim_site ORDER BY name LIMIT $1 OFFSET $2"
        ))
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to list sites: {}", e)))?;

        rows.iter()
            .map(Self::parse_site_row)
            .collect::<Result<Vec<Site>, AppError>>()
    }

    async fn list_hydrated(
        &self,
        filter: SiteFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
    ) -> Result<(Vec<SiteListView>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new(
            r#"
            SELECT s.id, s.name, s.slug, s.status,
                   s.tenant_id, t.name AS tenant_name,
                   s.region_id, r.name AS region_name,
                   s.group_id AS site_group_id, sg.name AS site_group_name,
                   s.site_type_id, st.name AS site_type_name,
                   s.facility, s.time_zone, s.description, s.physical_address,
                   s.shipping_address, s.latitude::float8 AS latitude,
                   s.longitude::float8 AS longitude,
                   s.custom_field_data,
                   COUNT(*) OVER() AS total_count
            FROM dcim_site s
            LEFT JOIN tenancy_tenant t ON t.id = s.tenant_id
            LEFT JOIN dcim_region r ON r.id = s.region_id
            LEFT JOIN dcim_sitegroup sg ON sg.id = s.group_id
            LEFT JOIN dcim_sitetype st ON st.id = s.site_type_id
            "#,
        );

        Self::push_list_filters(&mut builder, &filter, search);

        if let Some(ordering) = &filter.ordering {
            push_list_ordering(
                &mut builder,
                ordering,
                "s.custom_field_data",
                ApplicabilitySqlSubject::Site,
                "s.id",
                &[],
                |builder| {
                    builder.push("TRUE");
                    Ok(())
                },
            )?;
        } else {
            builder.push(" ORDER BY s.name COLLATE public.natural_sort ASC NULLS LAST, s.id ASC");
        }
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list sites hydrated: {}", e)))?;

        // `unwrap_or(0)` on the window count would report an empty first page
        // on a decode error instead of failing; read it like every other column.
        let total: i64 = match rows.first() {
            Some(row) => col(row, "total_count")?,
            None if offset > 0 => {
                let mut count = QueryBuilder::new("SELECT COUNT(*) FROM dcim_site s");
                Self::push_list_filters(&mut count, &filter, search);
                count.build_query_scalar().fetch_one(&self.pool).await?
            }
            None => 0,
        };

        let items = rows
            .iter()
            .map(|row| {
                Ok(SiteListView {
                    id: col(row, "id")?,
                    name: col(row, "name")?,
                    slug: col(row, "slug")?,
                    status: col(row, "status")?,
                    tenant_id: col(row, "tenant_id")?,
                    tenant_name: col(row, "tenant_name")?,
                    region_id: col(row, "region_id")?,
                    region_name: col(row, "region_name")?,
                    site_group_id: col(row, "site_group_id")?,
                    site_group_name: col(row, "site_group_name")?,
                    site_type_id: col(row, "site_type_id")?,
                    site_type_name: col(row, "site_type_name")?,
                    facility: col(row, "facility")?,
                    time_zone: col(row, "time_zone")?,
                    description: col(row, "description")?,
                    physical_address: col(row, "physical_address")?,
                    shipping_address: col(row, "shipping_address")?,
                    latitude: col(row, "latitude")?,
                    longitude: col(row, "longitude")?,
                    custom_fields: col(row, "custom_field_data")?,
                })
            })
            .collect::<Result<Vec<SiteListView>, AppError>>()?;

        Ok((items, total))
    }

    async fn create(
        &self,
        site: &Site,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        self.create_with_secret_intents(site, Vec::new(), authorize)
            .await
    }

    async fn update(
        &self,
        site: &Site,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        self.update_with_secret_intents(site, Vec::new(), authorize)
            .await
    }

    async fn delete(
        &self,
        site_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        self.delete_authorized(site_id, authorize).await
    }
}

impl SqlxSiteRepository {
    /// Start a Site mutation transaction whose policy reads see authority
    /// committed after the caller's lock wait.
    ///
    /// `SET TRANSACTION ISOLATION LEVEL READ COMMITTED` runs before the first
    /// statement so the graph-lock query's snapshot cannot be reused for the
    /// object authorization that follows it, even when the session default is
    /// REPEATABLE READ. The tag membership guard and hardware graph lock keep
    /// their existing order.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    /// Delete one Site after authorizing the locked existing row.
    ///
    /// Lock order matches the shared delete guard: graph, field catalog, then
    /// the target row, so this pre-row authorization cannot invert the
    /// catalog/target order the guard's cascade lock expects.
    async fn delete_authorized(
        &self,
        site_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        let preimage = load_site_preimage(&mut transaction, site_id)
            .await?
            .ok_or_else(|| AppError::NotFound("Site not found".into()))?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                site_id,
                site_policy_attributes(preimage.tenant_id, &preimage.status),
            )
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_site",
            site_id,
        )
        .await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                site_id,
                site_policy_attributes(preimage.tenant_id, &preimage.status),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    pub async fn update_with_secret_intents(
        &self,
        site: &Site,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = self.begin_mutation().await?;
        // Field-catalog and owner-scope locks precede the target row lock, the
        // same order the shared delete guard and every native secret writer use.
        lock_field_intent_batch(&mut tx, &inputs).await?;
        let preimage = load_site_preimage(&mut tx, site.id)
            .await?
            .ok_or_else(|| AppError::NotFound("Site not found".into()))?;
        // The locked preimage authorizes the row as it exists; the effective
        // candidate authorizes where the write would move it. Both legs run
        // before any secret intent or row mutation.
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                site.id,
                site_policy_attributes(preimage.tenant_id, &preimage.status),
            )
            .await?;
        authorize_new_references(&mut tx, authorize, site, Some(&preimage)).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                site.id,
                site_policy_attributes(preimage.tenant_id, &preimage.status),
            )
            .await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                site.id,
                site_policy_attributes(site.tenant_id, effective_site_status(site)),
            )
            .await?;
        let slug = site.slug.clone().unwrap_or_else(|| derive_slug(&site.name));
        sqlx::query(
            r#"
            UPDATE dcim_site
            SET name = $2,
                slug = $3,
                status = $4,
                tenant_id = $5,
                region_id = $6,
                facility = $7,
                time_zone = $8,
                group_id = $9,
                physical_address = $10,
                shipping_address = $11,
                latitude = $12,
                longitude = $13,
                description = $14,
                comments = $15,
                tags = $16,
                custom_field_data = COALESCE($17, custom_field_data),
                external_id = COALESCE($18, external_id),
                piping_synced_at = COALESCE($19, piping_synced_at),
                site_type_id = $20
            WHERE id = $1
            "#,
        )
        .bind(site.id)
        .bind(&site.name)
        .bind(slug.as_str())
        .bind(site.status.as_deref().unwrap_or("active"))
        .bind(site.tenant_id)
        .bind(site.region_id)
        .bind(site.facility.as_deref().unwrap_or(""))
        .bind(site.time_zone.as_deref())
        .bind(site.site_group_id)
        .bind(site.physical_address.as_deref().unwrap_or(""))
        .bind(site.shipping_address.as_deref().unwrap_or(""))
        .bind(site.latitude)
        .bind(site.longitude)
        .bind(site.description.as_deref().unwrap_or(""))
        .bind(site.comments.as_deref().unwrap_or(""))
        .bind(&site.tags)
        .bind(site.custom_fields.clone())
        .bind(site.external_id)
        .bind(site.piping_synced_at)
        .bind(site.site_type_id)
        .execute(&mut *tx)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
        sync_site_asns(&mut tx, site.id, &site.asn_ids).await?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut tx, inputs)
            .await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                site.id,
                site_policy_attributes(preimage.tenant_id, &preimage.status),
            )
            .await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                site.id,
                site_policy_attributes(site.tenant_id, effective_site_status(site)),
            )
            .await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn create_with_secret_intents(
        &self,
        site: &Site,
        inputs: Vec<ApplySecretFieldIntentInput>,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = self.begin_mutation().await?;
        // Secret owner scopes and the field catalog are locked before the row is
        // inserted, matching every native secret writer's lock order.
        lock_field_intent_batch(&mut tx, &inputs).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                site.id,
                site_policy_attributes(site.tenant_id, effective_site_status(site)),
            )
            .await?;
        authorize_new_references(&mut tx, authorize, site, None).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                site.id,
                site_policy_attributes(site.tenant_id, effective_site_status(site)),
            )
            .await?;
        let slug = site.slug.clone().unwrap_or_else(|| derive_slug(&site.name));
        sqlx::query(
            r#"
            INSERT INTO dcim_site (
                id, custom_field_data, name, slug, status, tenant_id, region_id,
                facility, time_zone, group_id, physical_address, shipping_address,
                latitude, longitude, description, comments, tags,
                external_id, piping_synced_at, site_type_id
            )
            VALUES (
                $1, COALESCE($2, '{}'::jsonb), $3, $4, $5, $6, $7, $8, $9,
                $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20
            )
            "#,
        )
        .bind(site.id)
        .bind(site.custom_fields.clone())
        .bind(&site.name)
        .bind(slug.as_str())
        .bind(site.status.as_deref().unwrap_or("active"))
        .bind(site.tenant_id)
        .bind(site.region_id)
        .bind(site.facility.as_deref().unwrap_or(""))
        .bind(site.time_zone.as_deref())
        .bind(site.site_group_id)
        .bind(site.physical_address.as_deref().unwrap_or(""))
        .bind(site.shipping_address.as_deref().unwrap_or(""))
        .bind(site.latitude)
        .bind(site.longitude)
        .bind(site.description.as_deref().unwrap_or(""))
        .bind(site.comments.as_deref().unwrap_or(""))
        .bind(&site.tags)
        .bind(site.external_id)
        .bind(site.piping_synced_at)
        .bind(site.site_type_id)
        .execute(&mut *tx)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
        sync_site_asns(&mut tx, site.id, &site.asn_ids).await?;
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(self.pool.clone())))
            .apply_intents_in_transaction(&mut tx, inputs)
            .await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                site.id,
                site_policy_attributes(site.tenant_id, effective_site_status(site)),
            )
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
