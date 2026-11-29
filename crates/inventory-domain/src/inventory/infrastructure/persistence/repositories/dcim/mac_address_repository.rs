//! MAC address repository — typed read scope, the polymorphic assignment label
//! and transaction-bound writers.
//!
//! `dcim.macaddress` is a registered coarse public type: its closed projection is
//! the row identity plus the `object_type` discriminator, so no typed facet is
//! invented here. `assigned_object` is a polymorphic generic FK with no database
//! constraint: the persisted `(assigned_object_type_id, assigned_object_id)` pair
//! names its own table through `inventory_content_type`, so the kind is never
//! guessed from the UUID. A page resolves that pair through the caller's per-type
//! predicate; a writer echo decides the label on its own transaction.

use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use super::hardware_graph::lock_hardware_graph;
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::{
    closed_reference_projection, current_reference_read,
};
use crate::inventory::domain::content_type::{self, MAC_ASSIGNED_OBJECT_TYPES};
use crate::inventory::domain::native::dataflow::{DataflowEndpoint, EndpointType};
use crate::inventory::domain::{MacAddress, ObjectRef};
use crate::shared::list_query::{
    FilterKind, ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a MAC address row.
const MAC_ADDRESS_CONTENT_TYPE: &str = "dcim.macaddress";

/// The table the shared delete guard scans for inbound references.
const MAC_ADDRESS_TABLE: &str = "dcim_macaddress";

/// The two classes `dcim_macaddress.assigned_object` may name, and the host each
/// one renders its label through. A host is also a connection target, so its
/// label decision is the typed Inventory read ANDed with the
/// `Read × CONNECTION_TARGET` ceiling the host lists compile.
const MAC_ASSIGNED_INTERFACE_CONTENT_TYPE: &str = "dcim.interface";
const MAC_ASSIGNED_VMINTERFACE_CONTENT_TYPE: &str = "virtualization.vminterface";
const MAC_ASSIGNED_INTERFACE_HOST_CONTENT_TYPE: &str = "dcim.device";
const MAC_ASSIGNED_VMINTERFACE_HOST_CONTENT_TYPE: &str = "virtualization.virtualmachine";

/// The row predicate of `dcim.macaddress`. The class is a registered coarse
/// public type: the registry declares no attribute keys, so only the identity and
/// the discriminator are representable. A stored constraint naming another facet
/// is unrepresentable by this projection and compiles to "no row" at the route
/// boundary, never to an invented column.
const MAC_ADDRESS_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'dcim.macaddress'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

fn mac_address_policy_attributes() -> Value {
    json!({"object_type": MAC_ADDRESS_CONTENT_TYPE})
}

pub const MAC_ADDRESS_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable(
        "mac_address",
        "mac_address",
        "inventory.macAddresses.columns.macAddress",
    ),
    ListColumn::fk_filter(
        "assigned_object_type_id",
        "assigned_object_type_id",
        "assigned_object_type_id",
        "assigned_object_type_id",
        "contentTypes",
        "inventory.macAddresses.columns.assignedObjectType",
    ),
    ListColumn::fk_filter(
        "assigned_object_id",
        "assigned_object_id",
        "assigned_object_id",
        "assigned_object_id",
        "objects",
        "inventory.macAddresses.columns.assignedObject",
    ),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.macAddresses.columns.description",
    ),
    ListColumn::sortable(
        "comments",
        "comments",
        "inventory.macAddresses.columns.comments",
    ),
];

/// Selection, paging and ordering of one MAC address page.
#[derive(Debug, Clone, Default)]
pub struct MacAddressFilter {
    pub search: Option<String>,
    pub assigned_object_type_id: Vec<Uuid>,
    pub assigned_object_id: Vec<Uuid>,
    pub sort: Option<SortSpec>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row.
    pub visibility: Option<VisibilityPredicate>,
}

impl MacAddressFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some()
            || self.search.is_some()
            || !self.assigned_object_type_id.is_empty()
            || !self.assigned_object_id.is_empty()
    }
}

/// One `dcim_macaddress` row plus its materialized polymorphic assignment.
///
/// A read handler replaces `assigned_object` with the caller's per-type predicate
/// projection (`api::rest::routes::inventory::association_access`); a
/// writer echo carries the label decided on its own transaction. `None` means the
/// row stores no assignment.
#[derive(Debug, Clone)]
pub struct MacAddressRecord {
    pub id: Uuid,
    pub mac_address: String,
    pub assigned_object_type_id: Option<Uuid>,
    pub assigned_object_id: Option<Uuid>,
    pub description: String,
    pub comments: String,
    pub assigned_object: Option<ObjectRef>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait MacAddressRepository: Send + Sync {
    /// The one MAC address detail read: the caller's typed Inventory row
    /// predicate decides the row.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<MacAddressRecord>, AppError>;
    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: MacAddressFilter,
    ) -> Result<(Vec<MacAddressRecord>, i64), AppError>;
    /// Insert one address, decided by the canonical authorizer on the candidate
    /// row and on the interface it attaches.
    async fn create(
        &self,
        item: &MacAddress,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<MacAddressRecord, AppError>;
    /// Apply the payload's own columns to the locked row. `None` keeps the
    /// established not-found contract for a missing row.
    async fn update(
        &self,
        item: &MacAddress,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<MacAddressRecord>, AppError>;
    /// Remove one address. `false` reports a row that was already absent, so the
    /// caller keeps its established not-found response.
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<bool, AppError>;
}

/// The one row projection shared by the list candidate set, the detail read, the
/// locked preimage and the writer's stored echo. The assignment label is not a
/// row column: it is decided by a second scope, so it is never selected here.
const MAC_ADDRESS_SELECT_HEAD: &str = r#"
            SELECT t.id,
                   t.mac_address::text AS mac_address,
                   t.assigned_object_type_id,
                   t.assigned_object_id,
                   t.description,
                   t.comments
            "#;

const MAC_ADDRESS_SELECT_FROM: &str = r#"
            FROM dcim_macaddress t
            "#;

/// The registered definition a stored `inventory_content_type` id names.
///
/// The row is read on the writer's own connection and resolved through the
/// registry, so the assignment kind comes from the stored type — never from the
/// UUID — and only a class `dcim_macaddress.assigned_object` permits can be
/// attached.
async fn assignment_definition(
    connection: &mut PgConnection,
    type_id: Uuid,
) -> Result<&'static content_type::ContentTypeDef, AppError> {
    let row = sqlx::query_as::<_, (String, String)>(
        "SELECT app_label, model FROM inventory_content_type WHERE id = $1",
    )
    .bind(type_id)
    .fetch_optional(&mut *connection)
    .await
    .map_err(classify_sqlx_error_owned)?;
    let Some((app_label, model)) = row else {
        return Err(AppError::Validation(
            "assigned_object_type_id is not a seeded inventory content type".to_string(),
        ));
    };
    let definition = content_type::by_app_model(&app_label, &model).ok_or_else(|| {
        AppError::Validation(format!(
            "assigned_object_type_id names an unregistered content type '{app_label}.{model}'"
        ))
    })?;
    let token = definition.token();
    if !MAC_ASSIGNED_OBJECT_TYPES.contains(&token.as_str()) {
        return Err(AppError::Validation(format!(
            "Unsupported object_type {token:?}: expected one of: {}",
            MAC_ASSIGNED_OBJECT_TYPES.join(", ")
        )));
    }
    Ok(definition)
}

/// Authorize `Read` of the assignment target the payload attaches, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator.
async fn authorize_assignment_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    type_id: Uuid,
    object_id: Uuid,
) -> Result<(), AppError> {
    let definition = assignment_definition(transaction.as_mut(), type_id).await?;
    let token = definition.token();
    let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(definition.table)
        .push(" t WHERE t.id = ")
        .push_bind(object_id)
        .push(" FOR SHARE");
    let row: Option<Value> = query
        .build_query_scalar()
        .fetch_optional(&mut **transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let row =
        row.ok_or_else(|| AppError::Validation("assigned_object_id does not exist".to_string()))?;
    authorize
        .authorize(
            transaction.as_mut(),
            Action::Read,
            object_id,
            closed_reference_projection(&token, &row)?,
        )
        .await
}

/// The current parent qualifier of one rendered target label: the parent row must be
/// Inventory-readable (`current_reference_read`) and the `Read × CONNECTION_TARGET`
/// ceiling the host lists apply must admit it. A missing parent row, an absent
/// Inventory read and a denied ceiling withhold ONLY the qualifier — the caller
/// keeps the readable target's base label, exactly as the read projection decides a
/// hidden parent per parent row. Every other failure propagates.
async fn stored_parent_label(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &'static str,
    id: Uuid,
    endpoint: EndpointType,
) -> Result<Option<String>, AppError> {
    let Some(parent) = current_reference_read(transaction.as_mut(), authorize, token, id).await?
    else {
        return Ok(None);
    };
    match authorize
        .authorize_connection_target(
            transaction.as_mut(),
            Action::Read,
            DataflowEndpoint {
                object_type: endpoint,
                object_id: id,
            },
        )
        .await
    {
        // The read projection qualifies a label with the parent's `name` column.
        Ok(()) => Ok(parent["name"].as_str().map(str::to_owned)),
        Err(AppError::Forbidden(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(Clone)]
pub struct SqlxMacAddressRepository {
    pool: PgPool,
}

impl SqlxMacAddressRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED, native tag
    /// memberships, then the hardware graph. An assignment attaches a device or
    /// virtual-machine interface, so the component graph applies to the write; the
    /// row stores but does not author custom fields, so it takes no field-catalog
    /// lock.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *transaction)
            .await?;
        crate::inventory::infrastructure::persistence::repositories::write_transaction::initialize(
            &mut transaction,
        )
        .await?;
        lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    fn parse_row(row: &PgRow) -> Result<MacAddressRecord, AppError> {
        Ok(MacAddressRecord {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_macaddress id: {}", e))
            })?,
            mac_address: row.try_get("mac_address").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_macaddress mac_address: {}", e))
            })?,
            assigned_object_type_id: row.try_get("assigned_object_type_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_macaddress assigned_object_type_id: {}",
                    e
                ))
            })?,
            assigned_object_id: row.try_get("assigned_object_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read dcim_macaddress assigned_object_id: {}",
                    e
                ))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_macaddress description: {}", e))
            })?,
            comments: row.try_get("comments").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_macaddress comments: {}", e))
            })?,
            assigned_object: None,
        })
    }

    fn filter_values<'a>(filter: &'a MacAddressFilter, param: &str) -> &'a [Uuid] {
        match param {
            "assigned_object_type_id" => &filter.assigned_object_type_id,
            "assigned_object_id" => &filter.assigned_object_id,
            _ => &[],
        }
    }

    fn push_list_filters(builder: &mut QueryBuilder<Postgres>, filter: &MacAddressFilter) {
        if !filter.has_row_filter() {
            return;
        }

        let mut where_state = WhereState::new();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &MAC_ADDRESS_VISIBILITY_COLUMNS);
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &["mac_address", "description", "comments"],
            filter.search.as_deref(),
        );

        for column in MAC_ADDRESS_COLUMNS {
            let Some(column_filter) = column.filter else {
                continue;
            };
            if column_filter.kind == FilterKind::Uuid {
                push_uuid_in(
                    builder,
                    &mut where_state,
                    column_filter.sql,
                    Self::filter_values(filter, column_filter.param),
                );
            }
        }
    }

    async fn count_filtered(&self, filter: &MacAddressFilter) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_macaddress t");
        Self::push_list_filters(&mut builder, filter);
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count dcim_macaddresses: {}", e)))
    }

    fn push_projection(builder: &mut QueryBuilder<Postgres>, with_total: bool) {
        builder.push(MAC_ADDRESS_SELECT_HEAD);
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count\n            ");
        }
        builder.push(MAC_ADDRESS_SELECT_FROM);
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<MacAddressRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder.push(" WHERE t.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &MAC_ADDRESS_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load dcim_macaddress: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the only
    /// authority for the stored values an omission keeps and for deciding whether
    /// the assignment actually changed.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<MacAddressRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, false);
        builder
            .push(" WHERE t.id = ")
            .push_bind(id)
            .push(" FOR UPDATE OF t");
        let row = builder
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock dcim_macaddress: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The current materialized assignment of one stored row on the writer's own
    /// connection, taken after the final replay.
    ///
    /// The target decides whether a label exists: a readable target always renders
    /// its own registered label column, while a hidden or missing target keeps the
    /// stored identity and token and yields a null label. The parent decides only
    /// the qualifier, per parent row: a visible parent appends exactly `" @ <parent
    /// name>"`, and a denied or missing parent keeps the base label. An unknown
    /// content-type id keeps the canonical empty `object_type` fallback.
    async fn stored_assignment(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        type_id: Option<Uuid>,
        object_id: Option<Uuid>,
    ) -> Result<Option<ObjectRef>, AppError> {
        let (Some(type_id), Some(object_id)) = (type_id, object_id) else {
            return Ok(None);
        };
        let definition = assignment_definition(transaction.as_mut(), type_id).await?;
        let token = definition.token();
        let Some(reference) =
            current_reference_read(transaction.as_mut(), authorize, &token, object_id).await?
        else {
            return Ok(Some(ObjectRef {
                object_type: token,
                object_id,
                label: None,
            }));
        };
        // The registered label column of the target row: never an invented field.
        let Some(base) = reference[definition.label_column()]
            .as_str()
            .map(str::to_owned)
        else {
            return Ok(Some(ObjectRef {
                object_type: token,
                object_id,
                label: None,
            }));
        };

        let parent = match token.as_str() {
            MAC_ASSIGNED_INTERFACE_CONTENT_TYPE => {
                match reference["device_id"]
                    .as_str()
                    .and_then(|raw| Uuid::parse_str(raw).ok())
                {
                    Some(device_id) => {
                        stored_parent_label(
                            transaction,
                            authorize,
                            MAC_ASSIGNED_INTERFACE_HOST_CONTENT_TYPE,
                            device_id,
                            EndpointType::Device,
                        )
                        .await?
                    }
                    None => None,
                }
            }
            MAC_ASSIGNED_VMINTERFACE_CONTENT_TYPE => {
                match reference["virtual_machine_id"]
                    .as_str()
                    .and_then(|raw| Uuid::parse_str(raw).ok())
                {
                    Some(virtual_machine_id) => {
                        stored_parent_label(
                            transaction,
                            authorize,
                            MAC_ASSIGNED_VMINTERFACE_HOST_CONTENT_TYPE,
                            virtual_machine_id,
                            EndpointType::VirtualMachine,
                        )
                        .await?
                    }
                    None => None,
                }
            }
            _ => None,
        };

        Ok(Some(ObjectRef {
            label: Some(match parent {
                Some(parent) => format!("{base} @ {parent}"),
                None => base,
            }),
            object_type: token,
            object_id,
        }))
    }

    /// The post-mutation read-back on the writer's own transaction: the stored row
    /// plus the current label decision of its assignment. No preflight scope is
    /// restated and no row predicate is claimed — the mutation decision is the
    /// writer's authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<MacAddressRecord>, AppError> {
        let Some(mut record) = Self::load(transaction.as_mut(), id, None).await? else {
            return Ok(None);
        };
        record.assigned_object = Self::stored_assignment(
            transaction,
            authorize,
            record.assigned_object_type_id,
            record.assigned_object_id,
        )
        .await?;
        Ok(Some(record))
    }

    /// The candidate decision of one create: the object identity and the newly
    /// attached assignment target.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        item: &MacAddress,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the reference, so an unauthorized caller
        // cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                mac_address_policy_attributes(),
            )
            .await?;
        if let (Some(type_id), Some(object_id)) =
            (item.assigned_object_type_id, item.assigned_object_id)
        {
            authorize_assignment_reference(transaction, authorize, type_id, object_id).await?;
        }
        Ok(())
    }

    /// One create unit: candidate decision, the insert, the replay and the stored
    /// echo. The bulk route reuses it once per item, so a refused item keeps its
    /// own position and leaves no partial row.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        item: &MacAddress,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<MacAddressRecord, AppError> {
        Self::authorize_create_candidate(transaction, item, authorize).await?;
        Self::insert_row(transaction.as_mut(), item).await?;
        // The insert and its waits can outlive the first decision; replay the
        // stored identity and the attached reference before the commit.
        Self::authorize_create_candidate(transaction, item, authorize).await?;
        Self::stored_row(transaction, item.id, authorize)
            .await?
            .ok_or_else(|| AppError::Database("Created MAC address disappeared".to_string()))
    }

    async fn insert_row(connection: &mut PgConnection, item: &MacAddress) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO dcim_macaddress (
                id, custom_field_data, mac_address, assigned_object_type_id,
                assigned_object_id, description, comments
            )
            VALUES ($1, '{}'::jsonb, $2::macaddr, $3, $4, $5, $6)
            "#,
        )
        .bind(item.id)
        .bind(&item.mac_address)
        .bind(item.assigned_object_type_id)
        .bind(item.assigned_object_id)
        .bind(&item.description)
        .bind(&item.comments)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create dcim_macaddress: {}", e)))?;
        Ok(())
    }

    async fn update_row(connection: &mut PgConnection, item: &MacAddress) -> Result<(), AppError> {
        sqlx::query(
            r#"
            UPDATE dcim_macaddress
            SET mac_address = $2::macaddr, assigned_object_type_id = $3,
                assigned_object_id = $4, description = $5, comments = $6
            WHERE id = $1
            "#,
        )
        .bind(item.id)
        .bind(&item.mac_address)
        .bind(item.assigned_object_type_id)
        .bind(item.assigned_object_id)
        .bind(&item.description)
        .bind(&item.comments)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update dcim_macaddress: {}", e)))?;
        Ok(())
    }
}

impl MacAddressRepository for SqlxMacAddressRepository {
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<MacAddressRecord>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(
            &mut connection,
            id,
            (!visibility.is_always()).then_some(visibility),
        )
        .await
    }

    async fn list_paginated(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: MacAddressFilter,
    ) -> Result<(Vec<MacAddressRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, true);
        Self::push_list_filters(&mut builder, &filter);
        push_order_by(
            &mut builder,
            MAC_ADDRESS_COLUMNS,
            filter.sort.as_ref(),
            "mac_address",
        );
        builder.push(", t.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows =
            builder.build().fetch_all(&self.pool).await.map_err(|e| {
                AppError::Database(format!("Failed to list dcim_macaddresses: {}", e))
            })?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read dcim_macaddress total_count: {}", e))
            })?,
            None => self.count_filtered(&filter).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<MacAddressRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        item: &MacAddress,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<MacAddressRecord, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record = Self::create_in_transaction(&mut transaction, item, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        item: &MacAddress,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<MacAddressRecord>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, item.id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row. Update claims its own
        // action only: the payload restates the row's columns, so no standalone
        // MAC address read is claimed.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                item.id,
                mac_address_policy_attributes(),
            )
            .await?;
        // Only a newly attached or changed assignment needs its own Read; the
        // stored pair keeps the right it was written with.
        let assignment_changed = (
            existing.assigned_object_type_id,
            existing.assigned_object_id,
        ) != (item.assigned_object_type_id, item.assigned_object_id);
        let attached = (item.assigned_object_type_id, item.assigned_object_id);
        if assignment_changed && let (Some(type_id), Some(object_id)) = attached {
            authorize_assignment_reference(&mut transaction, authorize, type_id, object_id).await?;
        }

        Self::update_row(transaction.as_mut(), item).await?;

        // Replay immediately before commit; the write may have waited on a row
        // lock, a trigger or an index.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                item.id,
                mac_address_policy_attributes(),
            )
            .await?;
        if assignment_changed && let (Some(type_id), Some(object_id)) = attached {
            authorize_assignment_reference(&mut transaction, authorize, type_id, object_id).await?;
        }

        let record = Self::stored_row(&mut transaction, item.id, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<bool, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // Delete authority is decided on the requested identity inside the write
        // transaction, before the shared guard scans the graph.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                mac_address_policy_attributes(),
            )
            .await?;
        let removed = Self::lock_preimage(&mut transaction, id).await?.is_some();
        if removed {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                MAC_ADDRESS_TABLE,
                id,
            )
            .await?;
        }
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                mac_address_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(removed)
    }
}
