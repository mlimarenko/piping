//! Virtual Circuit repository — CRUD over `circuits_virtualcircuit`.
//!
//! Runtime sqlx only (`sqlx::query` + `.bind`) so the crate type-checks and the
//! contract verifies via `cargo check` without a database.
//!
//! `circuits.virtualcircuit` is a registered coarse public content type: its
//! closed projection is the `object_type` discriminator, the registry declares no
//! additional attribute keys, and the row addresses itself plus its references.
//! Its read predicate is therefore the row id. The hydrated
//! `provider_network_name`, `type_name`, `provider_account_name` and `tenant_name`
//! labels are decided separately, each through the referenced row's own typed
//! predicate, so a reference the caller may not read contributes no name while
//! the structural id and the virtual-circuit row stay visible.
//!
//! Every mutation is decided by the canonical [`InventoryMutationAuthorizer`]
//! inside the write transaction, and the returned record is read back from the
//! database inside that transaction, so the response is the stored row rather
//! than an echo of the payload. A mutation only ever authorizes the virtual
//! circuit itself plus the references a create/update newly attaches; it never
//! demands a standalone read of the virtual circuit being written and never
//! substitutes a parent read.
//!
//! The payload owns `cid`, `status`, `provider_network_id`, `type_id`,
//! `provider_account_id`, `tenant_id`, `description` and `comments` only.
//! `owner_id`, `tags`, the custom-field document and the import watermark
//! (`external_id`, `piping_synced_at`) are absent by construction: no statement
//! below names those columns, so a stored value keeps its own owner.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::domain::VirtualCircuit;
use crate::inventory::domain::content_type;
use crate::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use crate::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

/// The canonical content type of a virtual-circuit row.
pub const VIRTUAL_CIRCUIT_CONTENT_TYPE: &str = "circuits.virtualcircuit";

/// The content type of the required provider network, used both for the newly
/// attached reference decision and for the hydrated label.
pub const VIRTUAL_CIRCUIT_PROVIDER_NETWORK_CONTENT_TYPE: &str = "circuits.providernetwork";

/// The content type of the required virtual-circuit type.
pub const VIRTUAL_CIRCUIT_TYPE_CONTENT_TYPE: &str = "circuits.virtualcircuittype";

/// The content type of the optional provider account.
pub const VIRTUAL_CIRCUIT_PROVIDER_ACCOUNT_CONTENT_TYPE: &str = "circuits.provideraccount";

/// The content type of the optional tenant.
pub const VIRTUAL_CIRCUIT_TENANT_CONTENT_TYPE: &str = "tenancy.tenant";

pub const VIRTUAL_CIRCUIT_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("cid", "q.cid", "inventory.resources.fields.cid"),
    ListColumn::enum_filter(
        "status",
        "q.status",
        "vc.status",
        "inventory.resources.fields.status",
    ),
    // The reference columns sort by the projected label alias, never by the
    // joined raw name: a reference the caller may not read projects `NULL`
    // there, so the ordering cannot compare a name that is not visible.
    ListColumn::fk_filter(
        "provider_network",
        "q.provider_network_name",
        "provider_network_id",
        "vc.provider_network_id",
        "Provider Networks",
        "inventory.resources.fields.providerNetwork",
    ),
    ListColumn::fk_filter(
        "virtual_circuit_type",
        "q.type_name",
        "type_id",
        "vc.type_id",
        "Virtual Circuit Types",
        "inventory.resources.fields.virtualCircuitType",
    ),
    ListColumn::fk_filter(
        "provider_account",
        "q.provider_account_name",
        "provider_account_id",
        "vc.provider_account_id",
        "Provider Accounts",
        "inventory.resources.fields.providerAccount",
    ),
    ListColumn::fk_filter(
        "tenant",
        "q.tenant_name",
        "tenant_id",
        "vc.tenant_id",
        "Tenants",
        "inventory.resources.fields.tenant",
    ),
    ListColumn::sortable(
        "description",
        "q.description",
        "inventory.resources.fields.description",
    ),
    ListColumn::sortable(
        "comments",
        "q.comments",
        "inventory.resources.fields.comments",
    ),
];

/// Hydrated list row for `circuits_virtualcircuit` — includes the four reference
/// labels resolved for the collection list endpoint. A label is `None` when the
/// referenced row is missing or not readable by the caller. The collection DTO
/// carries no custom-field column, so the hydrated `record` keeps its stored
/// document for the projection owner to drop, not for this read to rewrite.
#[derive(Debug, Clone)]
pub struct VirtualCircuitListItem {
    pub record: VirtualCircuit,
    pub provider_network_name: Option<String>,
    pub type_name: Option<String>,
    pub provider_account_name: Option<String>,
    pub tenant_name: Option<String>,
}

/// The payload-owned columns of one virtual-circuit write.
///
/// The custom-field document, `owner_id`, `tags` and the import watermark are
/// absent by construction: they belong to other owners and no statement here
/// rewrites them. `description` and `comments` are `NOT NULL` without a schema
/// default, so the route resolves an omitted or explicit-`null` value to the
/// empty string exactly as the request DTO spells it.
#[derive(Debug, Clone)]
pub struct VirtualCircuitWrite {
    pub id: Uuid,
    pub cid: String,
    pub status: String,
    pub provider_network_id: Uuid,
    pub type_id: Uuid,
    pub provider_account_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub description: String,
    pub comments: String,
}

/// The separate read scopes of the four labels a virtual-circuit collection row
/// hydrates. No scope is inherited from the virtual-circuit rows: each label is
/// decided on the referenced class's own predicate, and a missing grant stays the
/// constant `Never` (label withheld).
#[derive(Debug, Clone, Copy, Default)]
pub struct VirtualCircuitLabelVisibility<'a> {
    pub provider_network: Option<&'a VisibilityPredicate>,
    pub virtual_circuit_type: Option<&'a VisibilityPredicate>,
    pub provider_account: Option<&'a VisibilityPredicate>,
    pub tenant: Option<&'a VisibilityPredicate>,
}

/// Selection, paging, filtering and ordering for the virtual-circuit
/// collection, plus the caller's typed Inventory row predicate and the separate
/// predicates of the labels it hydrates.
pub struct VirtualCircuitListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub status: Vec<String>,
    pub provider_network_ids: Vec<Uuid>,
    pub type_ids: Vec<Uuid>,
    pub provider_account_ids: Vec<Uuid>,
    pub tenant_ids: Vec<Uuid>,
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    /// The virtual-circuit row predicate; a hidden row is absent from page and
    /// total.
    pub visibility: Option<&'a VisibilityPredicate>,
    /// The four label predicates; a hidden reference keeps its structural id but
    /// contributes no name.
    pub labels: VirtualCircuitLabelVisibility<'a>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait VirtualCircuitRepository: Send + Sync {
    /// The one virtual-circuit read. `visibility` is the caller's typed
    /// Inventory row predicate; a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<VirtualCircuit>, AppError>;
    /// The filtered candidate set of one virtual-circuit page. The caller's row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list_hydrated(
        &self,
        params: VirtualCircuitListParams<'_>,
    ) -> Result<(Vec<VirtualCircuitListItem>, i64), AppError>;
    /// Insert one circuit after the canonical `Create` decision and the `Read`
    /// decisions on the references it attaches, and return the stored read-back.
    async fn create(
        &self,
        new_circuit: &VirtualCircuitWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualCircuit, AppError>;
    /// Replace the payload's own columns on the locked row after the `Update`
    /// decision and, only for newly attached references, their `Read` decisions.
    async fn update(
        &self,
        circuit: &VirtualCircuitWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VirtualCircuit>, AppError>;
    /// Delete the requested identity after the `Delete` decision and the shared
    /// guard (circuit-group membership, custom-field/secret lifecycle, inbound
    /// FK scan), and report how many rows the guard removed.
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<u64, AppError>;
}

#[derive(Clone)]
pub struct SqlxVirtualCircuitRepository {
    pool: PgPool,
}

/// The row projection shared by the list page, the detail read, the locked
/// preimage and the stored result of a write. The stored custom-field document
/// is read so the single-object response can be masked by its canonical owner;
/// no statement in this port ever rewrites it.
macro_rules! virtual_circuit_row_columns {
    () => {
        r#"
    vc.id, vc.cid, vc.status, vc.provider_network_id, vc.type_id,
    vc.provider_account_id, vc.tenant_id, vc.description, vc.comments,
    vc.custom_field_data
"#
    };
}

impl SqlxVirtualCircuitRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<VirtualCircuit, AppError> {
        Ok(VirtualCircuit {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read circuits_virtualcircuit id: {}", e))
            })?,
            cid: row.try_get("cid").map_err(|e| {
                AppError::Database(format!("Failed to read circuits_virtualcircuit cid: {}", e))
            })?,
            status: row.try_get("status").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_virtualcircuit status: {}",
                    e
                ))
            })?,
            provider_network_id: row.try_get("provider_network_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_virtualcircuit provider_network_id: {}",
                    e
                ))
            })?,
            type_id: row.try_get("type_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_virtualcircuit type_id: {}",
                    e
                ))
            })?,
            provider_account_id: row.try_get("provider_account_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_virtualcircuit provider_account_id: {}",
                    e
                ))
            })?,
            tenant_id: row.try_get("tenant_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_virtualcircuit tenant_id: {}",
                    e
                ))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_virtualcircuit description: {}",
                    e
                ))
            })?,
            comments: row.try_get("comments").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read circuits_virtualcircuit comments: {}",
                    e
                ))
            })?,
            custom_fields: col(row, "custom_field_data")?,
        })
    }

    fn definition() -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(VIRTUAL_CIRCUIT_CONTENT_TYPE).ok_or_else(|| {
            AppError::Internal("Virtual circuit content type is not registered".into())
        })
    }

    fn definition_of(
        token: &'static str,
        what: &str,
    ) -> Result<&'static content_type::ContentTypeDef, AppError> {
        content_type::by_token(token)
            .ok_or_else(|| AppError::Internal(format!("{what} content type is not registered")))
    }

    /// The exact policy projection: `circuits.virtualcircuit` is a registered
    /// coarse public type, so its closed projection is the `object_type`
    /// discriminator and the registry declares no additional attribute keys.
    /// The candidate, the locked original and the stored result project
    /// identically; the mutation adapter refuses a projection that omits a
    /// declared key, so a future typed key cannot be silently dropped here.
    fn projection() -> serde_json::Value {
        serde_json::json!({ "object_type": VIRTUAL_CIRCUIT_CONTENT_TYPE })
    }

    /// The one canonical virtual-circuit write transaction. Isolation and the
    /// shared membership/graph/field-catalog locks match every other native
    /// Inventory writer, so the request decides against authority that is
    /// current when its row, reference and catalog locks are granted.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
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

    /// Authorize one reference row for `Read` on its own persisted identity,
    /// locked `FOR SHARE` first so authority is decided on the row that will
    /// actually be referenced. The canonical content-type registry names the
    /// table and the declared facet keys, so the reference reaches the evaluator
    /// as its closed projection.
    async fn authorize_reference(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &'static str,
        field: &str,
        id: Uuid,
    ) -> Result<(), AppError> {
        let definition = Self::definition_of(token, "Virtual circuit reference")?;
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
        let row = row.ok_or_else(|| AppError::Validation(format!("{field} does not exist")))?;
        let declared = content_type::inventory_type_attribute_keys(token).ok_or_else(|| {
            AppError::Internal("Virtual circuit reference has no inventory policy".into())
        })?;
        let mut attributes = serde_json::Map::new();
        attributes.insert("object_type".to_string(), serde_json::json!(token));
        for key in declared {
            let value = row.get(*key).ok_or_else(|| {
                AppError::Internal(format!(
                    "Virtual circuit reference projection omits declared key {key}"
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

    /// Every reference a create attaches: the two required rows and the two
    /// optional ones when the payload names them.
    async fn authorize_new_references(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        circuit: &VirtualCircuitWrite,
    ) -> Result<(), AppError> {
        Self::authorize_reference(
            transaction,
            authorize,
            VIRTUAL_CIRCUIT_PROVIDER_NETWORK_CONTENT_TYPE,
            "provider_network_id",
            circuit.provider_network_id,
        )
        .await?;
        Self::authorize_reference(
            transaction,
            authorize,
            VIRTUAL_CIRCUIT_TYPE_CONTENT_TYPE,
            "type_id",
            circuit.type_id,
        )
        .await?;
        if let Some(provider_account_id) = circuit.provider_account_id {
            Self::authorize_reference(
                transaction,
                authorize,
                VIRTUAL_CIRCUIT_PROVIDER_ACCOUNT_CONTENT_TYPE,
                "provider_account_id",
                provider_account_id,
            )
            .await?;
        }
        if let Some(tenant_id) = circuit.tenant_id {
            Self::authorize_reference(
                transaction,
                authorize,
                VIRTUAL_CIRCUIT_TENANT_CONTENT_TYPE,
                "tenant_id",
                tenant_id,
            )
            .await?;
        }
        Ok(())
    }

    /// The `Read` decisions of the references the update actually changes. An
    /// unchanged reference keeps its row and needs no new read right; a removed
    /// optional reference attaches nothing.
    async fn authorize_changed_references(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        original: &VirtualCircuit,
        circuit: &VirtualCircuitWrite,
    ) -> Result<(), AppError> {
        if circuit.provider_network_id != original.provider_network_id {
            Self::authorize_reference(
                transaction,
                authorize,
                VIRTUAL_CIRCUIT_PROVIDER_NETWORK_CONTENT_TYPE,
                "provider_network_id",
                circuit.provider_network_id,
            )
            .await?;
        }
        if circuit.type_id != original.type_id {
            Self::authorize_reference(
                transaction,
                authorize,
                VIRTUAL_CIRCUIT_TYPE_CONTENT_TYPE,
                "type_id",
                circuit.type_id,
            )
            .await?;
        }
        match (circuit.provider_account_id, original.provider_account_id) {
            (Some(new_id), Some(old_id)) if new_id == old_id => {}
            (Some(new_id), _) => {
                Self::authorize_reference(
                    transaction,
                    authorize,
                    VIRTUAL_CIRCUIT_PROVIDER_ACCOUNT_CONTENT_TYPE,
                    "provider_account_id",
                    new_id,
                )
                .await?;
            }
            (None, _) => {}
        }
        match (circuit.tenant_id, original.tenant_id) {
            (Some(new_id), Some(old_id)) if new_id == old_id => {}
            (Some(new_id), _) => {
                Self::authorize_reference(
                    transaction,
                    authorize,
                    VIRTUAL_CIRCUIT_TENANT_CONTENT_TYPE,
                    "tenant_id",
                    new_id,
                )
                .await?;
            }
            (None, _) => {}
        }
        Ok(())
    }

    /// Lock the persisted row the payload replaces.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<VirtualCircuit>, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            virtual_circuit_row_columns!(),
            " FROM circuits_virtualcircuit vc WHERE vc.id = $1 FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock virtual circuit: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The stored row read back inside the write transaction, so the response is
    /// what the database holds rather than what the payload asked for.
    async fn stored_row(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<VirtualCircuit, AppError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            virtual_circuit_row_columns!(),
            " FROM circuits_virtualcircuit vc WHERE vc.id = $1"
        ))
        .bind(id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to reload virtual circuit: {}", e)))?
        .ok_or_else(|| AppError::NotFound("Virtual circuit not found".to_string()))?;
        Self::parse_row(&row)
    }

    /// Insert the scalar row. Only the payload's columns and the `NOT NULL`
    /// column without a schema default (`custom_field_data`) are named: `tags`,
    /// `owner_id`, `external_id` and `piping_synced_at` keep their own owners'
    /// defaults.
    async fn insert_scalar(
        connection: &mut PgConnection,
        circuit: &VirtualCircuitWrite,
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO circuits_virtualcircuit (
                id, custom_field_data, cid, status, provider_network_id, type_id,
                provider_account_id, tenant_id, description, comments
            )
            VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, $8, $9)
            "#,
        )
        .bind(circuit.id)
        .bind(&circuit.cid)
        .bind(&circuit.status)
        .bind(circuit.provider_network_id)
        .bind(circuit.type_id)
        .bind(circuit.provider_account_id)
        .bind(circuit.tenant_id)
        .bind(&circuit.description)
        .bind(&circuit.comments)
        .execute(connection)
        .await
        .map_err(classify_sqlx_error_owned)?;
        Ok(())
    }

    /// The caller's row predicate as a correlated `EXISTS` over the same
    /// `circuits_virtualcircuit` row under the canonical `t` alias, so the
    /// shared visibility columns render unchanged while the candidate query keeps
    /// its own `vc` alias.
    fn push_row_visibility(
        builder: &mut QueryBuilder<Postgres>,
        predicate: &VisibilityPredicate,
    ) -> Result<(), AppError> {
        builder.push("EXISTS (SELECT 1 FROM circuits_virtualcircuit t WHERE t.id = vc.id AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(Self::definition()?),
        );
        builder.push(")");
        Ok(())
    }

    /// One hydrated label under its referenced class's own scope. A reference the
    /// caller may not read contributes `NULL` while its structural FK id and the
    /// virtual-circuit row stay visible; the alias is also the only expression
    /// search and ordering see. A referenced row that no longer exists is covered
    /// by the same `EXISTS`: the row keeps rendering with no label.
    fn push_label(
        builder: &mut QueryBuilder<Postgres>,
        token: &'static str,
        table: &str,
        foreign_key: &str,
        joined_alias: &str,
        label_alias: &str,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<(), AppError> {
        let Some(predicate) = visibility else {
            builder.push(joined_alias);
            builder.push(".name::text AS ");
            builder.push(label_alias);
            return Ok(());
        };
        let definition = Self::definition_of(token, "Virtual circuit label")?;
        builder.push("CASE WHEN EXISTS (SELECT 1 FROM ");
        builder.push(table);
        builder.push(" t WHERE t.id = vc.");
        builder.push(foreign_key);
        builder.push(" AND ");
        push_visibility_expr(
            builder,
            predicate,
            &object_ref_visibility_columns(definition),
        );
        builder.push(") THEN ");
        builder.push(joined_alias);
        builder.push(".name::text ELSE NULL END AS ");
        builder.push(label_alias);
        Ok(())
    }

    /// The one hydrated-candidate projection: row columns, the four scoped label
    /// aliases, the joins they read, and every non-search filter plus the
    /// caller's row predicate. The page, its total and an empty page are all
    /// built from this same filtered set.
    fn push_candidates(
        builder: &mut QueryBuilder<Postgres>,
        params: &VirtualCircuitListParams<'_>,
    ) -> Result<(), AppError> {
        builder.push("SELECT ");
        builder.push(virtual_circuit_row_columns!());
        builder.push(", ");
        Self::push_label(
            builder,
            VIRTUAL_CIRCUIT_PROVIDER_NETWORK_CONTENT_TYPE,
            "circuits_providernetwork",
            "provider_network_id",
            "pn",
            "provider_network_name",
            params.labels.provider_network,
        )?;
        builder.push(", ");
        Self::push_label(
            builder,
            VIRTUAL_CIRCUIT_TYPE_CONTENT_TYPE,
            "circuits_virtualcircuittype",
            "type_id",
            "vct",
            "type_name",
            params.labels.virtual_circuit_type,
        )?;
        builder.push(", ");
        Self::push_label(
            builder,
            VIRTUAL_CIRCUIT_PROVIDER_ACCOUNT_CONTENT_TYPE,
            "circuits_provideraccount",
            "provider_account_id",
            "pa",
            "provider_account_name",
            params.labels.provider_account,
        )?;
        builder.push(", ");
        Self::push_label(
            builder,
            VIRTUAL_CIRCUIT_TENANT_CONTENT_TYPE,
            "tenancy_tenant",
            "tenant_id",
            "tt",
            "tenant_name",
            params.labels.tenant,
        )?;
        builder.push(
            r#"
            FROM circuits_virtualcircuit vc
            LEFT JOIN circuits_providernetwork pn ON pn.id = vc.provider_network_id
            LEFT JOIN circuits_virtualcircuittype vct ON vct.id = vc.type_id
            LEFT JOIN circuits_provideraccount pa ON pa.id = vc.provider_account_id
            LEFT JOIN tenancy_tenant tt ON tt.id = vc.tenant_id
            "#,
        );

        let mut where_state = WhereState::new();
        push_uuid_in(
            builder,
            &mut where_state,
            "vc.provider_network_id",
            &params.provider_network_ids,
        );
        push_uuid_in(builder, &mut where_state, "vc.type_id", &params.type_ids);
        push_uuid_in(
            builder,
            &mut where_state,
            "vc.provider_account_id",
            &params.provider_account_ids,
        );
        push_uuid_in(
            builder,
            &mut where_state,
            "vc.tenant_id",
            &params.tenant_ids,
        );
        if let Some(predicate) = params.visibility {
            where_state.and(builder);
            Self::push_row_visibility(builder, predicate)?;
        }
        Ok(())
    }

    /// The free-text search runs over the projected row and label aliases only,
    /// so it can neither match nor disclose a reference the caller cannot read.
    fn push_search(builder: &mut QueryBuilder<Postgres>, search: Option<&str>) {
        let mut where_state = WhereState::new();
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "q.cid",
                "q.status",
                "q.description",
                "q.comments",
                "q.provider_network_name",
                "q.type_name",
                "q.provider_account_name",
                "q.tenant_name",
            ],
            search,
        );
    }

    async fn count_filtered(&self, params: &VirtualCircuitListParams<'_>) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM (");
        Self::push_candidates(&mut builder, params)?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count virtual circuits: {}", e)))
    }
}

impl VirtualCircuitRepository for SqlxVirtualCircuitRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<VirtualCircuit>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder.push(virtual_circuit_row_columns!());
        builder.push(" FROM circuits_virtualcircuit vc WHERE vc.id = ");
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            Self::push_row_visibility(&mut builder, predicate)?;
        }
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load virtual circuit: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list_hydrated(
        &self,
        params: VirtualCircuitListParams<'_>,
    ) -> Result<(Vec<VirtualCircuitListItem>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;

        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT q.*, COUNT(*) OVER() AS total_count FROM (");
        Self::push_candidates(&mut builder, &params)?;
        builder.push(") q");
        Self::push_search(&mut builder, params.search.as_deref());
        push_order_by(
            &mut builder,
            VIRTUAL_CIRCUIT_COLUMNS,
            params.sort.as_ref(),
            "q.cid ASC, q.id",
        );
        if params.sort.is_some() {
            builder.push(", q.id");
        }
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!("Failed to list virtual circuits hydrated: {}", e))
        })?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read virtual circuit total_count: {}", e))
            })?,
            // The empty page must report the same filtered total, never the
            // unfiltered row count.
            None => self.count_filtered(&params).await?,
        };

        let items = rows
            .iter()
            .map(|row| {
                Ok(VirtualCircuitListItem {
                    record: Self::parse_row(row)?,
                    provider_network_name: col(row, "provider_network_name")?,
                    type_name: col(row, "type_name")?,
                    provider_account_name: col(row, "provider_account_name")?,
                    tenant_name: col(row, "tenant_name")?,
                })
            })
            .collect::<Result<Vec<VirtualCircuitListItem>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_circuit: &VirtualCircuitWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<VirtualCircuit, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The object decision precedes every data-dependent guard, so an
        // unauthorized caller cannot probe a referenced row or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_circuit.id,
                Self::projection(),
            )
            .await?;
        // A create has no preimage, so every reference it names is newly
        // attached.
        Self::authorize_new_references(&mut transaction, authorize, new_circuit).await?;

        Self::insert_scalar(&mut *transaction, new_circuit).await?;
        // The insert and its FK/trigger waits can outlive the first decisions;
        // replay the stored identity and the attached references before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_circuit.id,
                Self::projection(),
            )
            .await?;
        Self::authorize_new_references(&mut transaction, authorize, new_circuit).await?;
        let stored = Self::stored_row(&mut *transaction, new_circuit.id).await?;
        transaction.commit().await?;
        Ok(stored)
    }

    async fn update(
        &self,
        circuit: &VirtualCircuitWrite,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<VirtualCircuit>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The locked preimage keeps the existing missing-id contract: a missing
        // row is `None` before any authority decision.
        let Some(original) = Self::locked_original(&mut *transaction, circuit.id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row before the write, so an
        // unauthorized caller can never observe stored state through a conflict
        // or a data error.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                circuit.id,
                Self::projection(),
            )
            .await?;
        Self::authorize_changed_references(&mut transaction, authorize, &original, circuit).await?;

        // The payload replaces every column it owns. Tags, the owner, the
        // custom-field document and the import metadata belong to other owners
        // and are never reset here.
        let result = sqlx::query(
            r#"
            UPDATE circuits_virtualcircuit
            SET cid = $2, status = $3, provider_network_id = $4, type_id = $5,
                provider_account_id = $6, tenant_id = $7, description = $8, comments = $9
            WHERE id = $1
            "#,
        )
        .bind(circuit.id)
        .bind(&circuit.cid)
        .bind(&circuit.status)
        .bind(circuit.provider_network_id)
        .bind(circuit.type_id)
        .bind(circuit.provider_account_id)
        .bind(circuit.tenant_id)
        .bind(&circuit.description)
        .bind(&circuit.comments)
        .execute(&mut *transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Virtual circuit not found".to_string()));
        }

        // Replay immediately before commit; the update may have waited on a
        // trigger or row lock.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                circuit.id,
                Self::projection(),
            )
            .await?;
        Self::authorize_changed_references(&mut transaction, authorize, &original, circuit).await?;
        let stored = Self::stored_row(&mut *transaction, circuit.id).await?;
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
        // authorized request keeps its missing-row outcome.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        // The shared guard holds the circuit-group graph and refuses a member
        // deletion, then retires the row's custom-field/secret consumers and
        // reports any inbound `NO ACTION`/`RESTRICT` reference instead of
        // detaching, cascading or cleaning up the referencing rows itself.
        let deleted = super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "circuits_virtualcircuit",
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
