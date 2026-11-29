//! Service repository — typed read scope and transaction-bound writers over
//! `ipam_service`.
//!
//! Runtime sqlx only (`sqlx::query` + `.bind`) so the crate type-checks and the
//! contract verifies via `cargo check` without a database.
//!
//! The parent link is a Generic Foreign Key (GFK):
//! `parent_object_type_id` + `parent_object_id` (both uuid NOT NULL), and the
//! listener/egress bindings live in `ipam_service_ipaddresses`.
//!
//! `ipam.service` is a registered coarse public type, so its closed policy
//! projection is the `object_type` discriminator and the registry declares no
//! attribute keys. The collection read applies the caller's typed Inventory row
//! predicate; every mutation is decided by the canonical
//! [`InventoryMutationAuthorizer`] inside the write transaction, and the returned
//! record is read back on the writer's own connection.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::bulk_insert::{self, BulkCreateResult};
use super::super::delete_guard::delete_inventory_record_in_transaction;
use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::AppError;
use crate::errors::classify_sqlx_error_owned;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::{
    closed_reference_projection, current_reference_read,
};
use crate::inventory::domain::ObjectRef;
use crate::inventory::domain::content_type;
use crate::inventory::domain::ipam::service::validate_port_mappings;
use crate::inventory::domain::native::dataflow::{DataflowEndpoint, EndpointType};
use crate::shared::list_query::{
    FilterKind, ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a service row.
pub const SERVICE_CONTENT_TYPE: &str = "ipam.service";

/// The listener/egress binding reference type.
const SERVICE_IPADDRESS_CONTENT_TYPE: &str = "ipam.ipaddress";

/// The two parent types whose label is a connection target.
const SERVICE_DEVICE_CONTENT_TYPE: &str = "dcim.device";
const SERVICE_VM_CONTENT_TYPE: &str = "virtualization.virtualmachine";

/// The row predicate of `ipam.service`. The class is a registered coarse public
/// type with empty declared keys, so a stored constraint naming another facet is
/// unrepresentable here and compiles to "no row", never to an invented column.
const SERVICE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "ipam_service.id",
    object_type: "'ipam.service'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

pub const SERVICE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "name", "inventory.resources.fields.name"),
    ListColumn::sortable(
        "port_mappings",
        "port_mappings",
        "inventory.resources.fields.portMappings",
    ),
    ListColumn::fk_filter(
        "parentObject",
        "parent_object_id",
        "parent_object_id",
        "parent_object_id",
        "objects",
        "inventory.resources.fields.parentObject",
    ),
    ListColumn::sortable(
        "description",
        "description",
        "inventory.resources.fields.description",
    ),
    ListColumn::fk_filter(
        "owner",
        "owner_id",
        "owner_id",
        "owner_id",
        "users",
        "inventory.resources.fields.owner",
    ),
];

/// The row projection shared by the list page, the detail read, the locked
/// preimage and the writer's stored echo. Bindings are the ascending stored id
/// order, never the payload order.
const SERVICE_ROW_COLUMNS: &str = r#"
    ipam_service.id, ipam_service.name, ipam_service.port_mappings,
    ipam_service.parent_object_type_id, ipam_service.parent_object_id,
    ipam_service.description, ipam_service.owner_id, ipam_service.custom_field_data,
    (SELECT array_agg(ipaddress_id ORDER BY ipaddress_id)
       FROM ipam_service_ipaddresses WHERE service_id = ipam_service.id) AS ipaddresses
"#;

/// Representation of an `ipam_service` row exposed by the REST API.
///
/// `port_mappings` is the single ordered endpoint representation.
#[derive(Debug, Clone)]
pub struct ServiceRecord {
    pub id: Uuid,
    pub name: String,
    pub port_mappings: Vec<String>,
    pub ipaddresses: Vec<Uuid>,
    pub parent_object_type_id: Uuid,
    pub parent_object_id: Uuid,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub custom_fields: Option<serde_json::Value>,
}

/// One persisted service row together with the parent projection resolved on the
/// writer's own connection, so a mutation reply is never labelled from a
/// preflight predicate.
#[derive(Debug, Clone)]
pub struct WrittenService {
    pub record: ServiceRecord,
    pub parent_object: ObjectRef,
}

/// Input for creating a new `ipam_service` row.
#[derive(Debug, Clone)]
pub struct NewService {
    pub id: Uuid,
    pub name: String,
    pub port_mappings: Vec<String>,
    pub parent_object_type_id: Uuid,
    pub parent_object_id: Uuid,
    pub description: Option<String>,
    pub owner_id: Option<Uuid>,
    pub ipaddresses: Vec<Uuid>,
}

/// Fields that may be updated on an existing `ipam_service` row.
///
/// The locked preimage decides which references the payload actually changes:
/// an omitted column keeps its stored value, and `ipaddresses: None` keeps the
/// stored bindings while `Some(vec![])` clears them.
#[derive(Debug, Clone)]
pub struct UpdateService {
    pub name: Option<String>,
    pub port_mappings: Option<Vec<String>>,
    pub parent_object_type_id: Option<Uuid>,
    pub parent_object_id: Option<Uuid>,
    pub description: Option<String>,
    pub ipaddresses: Option<Vec<Uuid>>,
}

/// Selection, paging and ordering for the service collection, plus the caller's
/// typed Inventory row predicate.
pub struct ServiceListParams<'a> {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub search: Option<String>,
    pub parent_object_id: Vec<Uuid>,
    pub owner_id: Vec<Uuid>,
    pub sort: Option<SortSpec>,
    pub visibility: Option<&'a VisibilityPredicate>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ServiceRepository: Send + Sync {
    /// The one service detail read: the caller's typed Inventory row predicate
    /// decides the row, so a hidden row reads as missing.
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ServiceRecord>, AppError>;
    /// The filtered candidate set of one service page. The caller's typed row
    /// predicate participates, so the page, its total and an empty page all
    /// describe the same visible set.
    async fn list(
        &self,
        params: ServiceListParams<'_>,
    ) -> Result<(Vec<ServiceRecord>, i64), AppError>;
    /// Insert one service, decided by the canonical authorizer on the candidate
    /// row and on every newly attached reference.
    async fn create(
        &self,
        new_service: &NewService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<WrittenService, AppError>;
    /// Apply the payload's own columns to the locked row. Only the references
    /// the payload actually changes need a new `Read` decision.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<WrittenService>, AppError>;
    /// Bulk insert with the request's own per-item savepoints: every candidate is
    /// decided before the first insert, an authority refusal rolls the whole
    /// batch back, and a row conflict stays a per-item error while its siblings
    /// keep their outcomes.
    async fn bulk_create(
        &self,
        items: &[NewService],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkCreateResult<WrittenService>, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxServiceRepository {
    pool: PgPool,
}

fn service_policy_attributes() -> Value {
    json!({ "object_type": SERVICE_CONTENT_TYPE })
}

/// The typed `Read × CONNECTION_TARGET` host of one parent token, if the token is
/// a connection target at all.
fn host_endpoint(token: &str, object_id: Uuid) -> Option<DataflowEndpoint> {
    let object_type = match token {
        SERVICE_DEVICE_CONTENT_TYPE => EndpointType::Device,
        SERVICE_VM_CONTENT_TYPE => EndpointType::VirtualMachine,
        _ => return None,
    };
    Some(DataflowEndpoint {
        object_type,
        object_id,
    })
}

impl SqlxServiceRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_row(row: &PgRow) -> Result<ServiceRecord, AppError> {
        Ok(ServiceRecord {
            ipaddresses: row
                .try_get::<Option<Vec<Uuid>>, _>("ipaddresses")
                .map_err(classify_sqlx_error_owned)?
                .unwrap_or_default(),
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read service id: {}", e)))?,
            name: row
                .try_get("name")
                .map_err(|e| AppError::Database(format!("Failed to read service name: {}", e)))?,
            port_mappings: row
                .try_get::<Vec<String>, _>("port_mappings")
                .map_err(|e| {
                    AppError::Database(format!("Failed to read service port_mappings: {}", e))
                })?,
            parent_object_type_id: row.try_get("parent_object_type_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read service parent_object_type_id: {}",
                    e
                ))
            })?,
            parent_object_id: row.try_get("parent_object_id").map_err(|e| {
                AppError::Database(format!("Failed to read service parent_object_id: {}", e))
            })?,
            description: row
                .try_get::<Option<String>, _>("description")
                .ok()
                .flatten(),
            owner_id: row.try_get::<Option<Uuid>, _>("owner_id").map_err(|e| {
                AppError::Database(format!("Failed to read service owner_id: {}", e))
            })?,
            custom_fields: row
                .try_get::<Option<serde_json::Value>, _>("custom_field_data")
                .ok()
                .flatten(),
        })
    }

    /// The canonical content-type token of a persisted parent type id.
    async fn content_type_token(
        connection: &mut PgConnection,
        type_id: Uuid,
    ) -> Result<String, AppError> {
        let row: Option<(String, String)> =
            sqlx::query_as("SELECT app_label, model FROM inventory_content_type WHERE id = $1")
                .bind(type_id)
                .fetch_optional(&mut *connection)
                .await
                .map_err(classify_sqlx_error_owned)?;
        let (app_label, model) = row.ok_or_else(|| {
            AppError::Validation("Service parent type is not a registered content type".into())
        })?;
        Ok(content_type::token(&app_label, &model))
    }

    /// The canonical label of one persisted reference row, rendered by the
    /// registry's own closed label expression.
    async fn reference_label(
        connection: &mut PgConnection,
        token: &str,
        id: Uuid,
    ) -> Result<Option<String>, AppError> {
        let definition = content_type::by_token(token)
            .ok_or_else(|| AppError::Internal(format!("unregistered reference type: {token}")))?;
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(definition.label_expression())
            .push(" FROM ")
            .push(definition.table)
            .push(" t WHERE t.id = ")
            .push_bind(id);
        query
            .build_query_scalar::<String>()
            .fetch_optional(&mut *connection)
            .await
            .map_err(classify_sqlx_error_owned)
    }

    fn filter_values<'a>(
        params: &'a ServiceListParams<'_>,
        param: &str,
    ) -> ServiceFilterValues<'a> {
        match param {
            "parent_object_id" => ServiceFilterValues::Uuids(&params.parent_object_id),
            "owner_id" => ServiceFilterValues::Uuids(&params.owner_id),
            _ => ServiceFilterValues::None,
        }
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        params: &ServiceListParams<'_>,
    ) -> Result<(), AppError> {
        let has_filter = params.search.is_some()
            || !params.parent_object_id.is_empty()
            || !params.owner_id.is_empty()
            || params.visibility.is_some();
        if !has_filter {
            return Ok(());
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();
        if let Some(predicate) = params.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, predicate, &SERVICE_VISIBILITY_COLUMNS);
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &["name", "port_mappings", "description"],
            params.search.as_deref(),
        );

        for column in SERVICE_COLUMNS {
            let Some(column_filter) = column.filter else {
                continue;
            };
            if let (FilterKind::Uuid, ServiceFilterValues::Uuids(values)) = (
                column_filter.kind,
                Self::filter_values(params, column_filter.param),
            ) {
                push_uuid_in(builder, &mut where_state, column_filter.sql, values);
            }
        }
        Ok(())
    }

    async fn count_filtered(&self, params: &ServiceListParams<'_>) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM ipam_service");
        Self::push_list_filters(&mut builder, params)?;
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count services: {}", e)))
    }

    /// The one row load shared by the detail read, the locked preimage and the
    /// writer's stored echo. `visibility` is the caller's typed row predicate; a
    /// writer echo passes none because the mutation decision is its authority.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ServiceRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder
            .push(SERVICE_ROW_COLUMNS)
            .push(" FROM ipam_service WHERE id = ");
        builder.push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &SERVICE_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load service: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The lock statement completes
    /// before the load, so the preimage (and its bindings) is the state committed
    /// by a writer this request may have waited for.
    async fn locked_original(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<ServiceRecord>, AppError> {
        let locked: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM ipam_service WHERE id = $1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *connection)
                .await
                .map_err(|e| AppError::Database(format!("Failed to lock service: {}", e)))?;
        if locked.is_none() {
            return Ok(None);
        }
        Self::load(connection, id, None).await
    }

    /// The stored row read back inside the write transaction.
    async fn stored_row(
        connection: &mut PgConnection,
        id: Uuid,
    ) -> Result<ServiceRecord, AppError> {
        Self::load(connection, id, None)
            .await?
            .ok_or_else(|| AppError::NotFound("Service not found".to_string()))
    }

    /// The parent projection of a stored row, resolved with the CURRENT authority
    /// of the writer's own connection: a reference the caller may not read keeps
    /// its structural type and id and loses only its label.
    async fn stored_parent_object(
        connection: &mut PgConnection,
        authorize: &mut dyn InventoryMutationAuthorizer,
        parent_object_type_id: Uuid,
        parent_object_id: Uuid,
    ) -> Result<ObjectRef, AppError> {
        let token = Self::content_type_token(connection, parent_object_type_id).await?;
        let masked = ObjectRef {
            object_type: token.clone(),
            object_id: parent_object_id,
            label: None,
        };
        if current_reference_read(connection, authorize, &token, parent_object_id)
            .await?
            .is_none()
        {
            return Ok(masked);
        }
        if let Some(host) = host_endpoint(&token, parent_object_id) {
            match authorize
                .authorize_connection_target(&mut *connection, Action::Read, host)
                .await
            {
                Ok(()) => {}
                Err(AppError::Forbidden(_)) => return Ok(masked),
                Err(error) => return Err(error),
            }
        }
        let label = Self::reference_label(connection, &token, parent_object_id).await?;
        Ok(ObjectRef {
            object_type: token,
            object_id: parent_object_id,
            label,
        })
    }

    /// Read one persisted reference row under `FOR SHARE` and decide `Read` on its
    /// closed registered projection before the referencing row is written.
    async fn authorize_reference(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        token: &str,
        field: &str,
        id: Uuid,
    ) -> Result<(), AppError> {
        let definition = content_type::by_token(token).ok_or_else(|| {
            AppError::Internal(format!("unregistered service reference type: {token}"))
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
        let row =
            row.ok_or_else(|| AppError::Validation(format!("Service {field} does not exist")))?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Read,
                id,
                closed_reference_projection(token, &row)?,
            )
            .await
    }

    /// The `Read` decision of one newly attached parent reference. A generic
    /// `ObjectRef` attachment requires only the persisted target's own Inventory
    /// `Read`; a Device or VirtualMachine is not additionally a connection-target
    /// prerequisite. The label echo applies the current target Read plus the CT
    /// ceiling separately in [`Self::stored_parent_object`].
    async fn authorize_parent_reference(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        parent_object_type_id: Uuid,
        parent_object_id: Uuid,
    ) -> Result<(), AppError> {
        let token = Self::content_type_token(&mut *transaction, parent_object_type_id).await?;
        Self::authorize_reference(
            transaction,
            authorize,
            &token,
            "parent_object",
            parent_object_id,
        )
        .await
    }

    /// The `Read` decisions of the newly attached bindings. An unchanged binding
    /// keeps its row and needs no new read right; a removed one attaches nothing.
    async fn authorize_new_ipaddresses(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        ids: impl IntoIterator<Item = Uuid>,
    ) -> Result<(), AppError> {
        let mut ids: Vec<Uuid> = ids.into_iter().collect();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            Self::authorize_reference(
                transaction,
                authorize,
                SERVICE_IPADDRESS_CONTENT_TYPE,
                "ipaddress",
                id,
            )
            .await?;
        }
        Ok(())
    }

    /// The one canonical service write transaction. Isolation and the shared
    /// membership/graph/field-catalog locks match every other native Inventory
    /// writer, so the request decides against authority that is current when its
    /// row lock is granted.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// The one insert owner shared by the single and bulk writers.
    async fn insert_row(connection: &mut PgConnection, item: &NewService) -> Result<(), AppError> {
        let port_mappings = validate_port_mappings(&item.port_mappings)?;
        let description = item.description.clone().unwrap_or_default();
        sqlx::query(
            r#"
            INSERT INTO ipam_service (
                id, custom_field_data, name, port_mappings,
                parent_object_type_id, parent_object_id,
                description, comments, owner_id
            )
            VALUES ($1, '{}'::jsonb, $2, $3::text[], $4, $5, $6, '', $7)
            "#,
        )
        .bind(item.id)
        .bind(&item.name)
        .bind(&port_mappings)
        .bind(item.parent_object_type_id)
        .bind(item.parent_object_id)
        .bind(&description)
        .bind(item.owner_id)
        .execute(&mut *connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create service: {}", e)))?;
        replace_service_ipaddresses(connection, item.id, &item.ipaddresses).await
    }

    /// The candidate decision of one create: the object identity, the newly
    /// attached parent and every newly attached binding. A create has no
    /// preimage, so all of its references are new.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        item: &NewService,
    ) -> Result<(), AppError> {
        // The object decision precedes every reference, so an unauthorized
        // caller cannot probe a reference or a conflict.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                item.id,
                service_policy_attributes(),
            )
            .await?;
        Self::authorize_parent_reference(
            transaction,
            authorize,
            item.parent_object_type_id,
            item.parent_object_id,
        )
        .await?;
        Self::authorize_new_ipaddresses(transaction, authorize, item.ipaddresses.iter().copied())
            .await
    }

    /// The post-mutation echo of one persisted row: the stored record plus its
    /// parent projection resolved on the writer's own connection.
    async fn written_service(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        id: Uuid,
    ) -> Result<WrittenService, AppError> {
        let record = Self::stored_row(transaction.as_mut(), id).await?;
        let parent_object = Self::stored_parent_object(
            transaction.as_mut(),
            authorize,
            record.parent_object_type_id,
            record.parent_object_id,
        )
        .await?;
        Ok(WrittenService {
            record,
            parent_object,
        })
    }
}

enum ServiceFilterValues<'a> {
    Uuids(&'a [Uuid]),
    None,
}

/// Validate existing listener/egress bindings while their IP rows are locked.
async fn validate_service_ipaddresses(
    connection: &mut PgConnection,
    parent_type_id: Uuid,
    parent_id: Uuid,
    ids: &[Uuid],
) -> Result<(), AppError> {
    if ids.len() > 32 {
        return Err(AppError::Validation(
            "Service ipaddresses allows at most 32 bindings".into(),
        ));
    }
    let kind: Option<String> = sqlx::query_scalar(
        "SELECT app_label || '.' || model FROM inventory_content_type WHERE id = $1",
    )
    .bind(parent_type_id)
    .fetch_optional(&mut *connection)
    .await
    .map_err(classify_sqlx_error_owned)?;
    if kind.as_deref() == Some("ipam.fhrpgroup") {
        let group: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM ipam_fhrpgroup WHERE id = $1 FOR SHARE")
                .bind(parent_id)
                .fetch_optional(&mut *connection)
                .await
                .map_err(classify_sqlx_error_owned)?;
        if group.is_none() {
            return Err(AppError::Validation(
                "Service FHRP parent does not exist".into(),
            ));
        }
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        let bindings: Vec<(Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
            "SELECT assigned_object_type_id, assigned_object_id FROM ipam_ipaddress WHERE id = ANY($1) ORDER BY id FOR SHARE",
        ).bind(&ids).fetch_all(&mut *connection).await.map_err(classify_sqlx_error_owned)?;
        if bindings.len() != ids.len()
            || bindings.iter().any(|&(kind, id)| {
                !((kind.is_none() && id.is_none())
                    || (kind == Some(parent_type_id) && id == Some(parent_id)))
            })
        {
            return Err(AppError::Validation(
                "Service IP binding does not belong to its FHRP parent".into(),
            ));
        }
        return Ok(());
    }
    let parent_type = EndpointType::parse(kind.as_deref().unwrap_or(""))?;
    let statement = match parent_type {
        EndpointType::Device => "SELECT id FROM dcim_device WHERE id = $1 FOR SHARE",
        EndpointType::VirtualMachine => {
            "SELECT id FROM virtualization_virtualmachine WHERE id = $1 FOR SHARE"
        }
        _ => {
            return Err(AppError::Validation(
                "Service parent must be a device or VM".into(),
            ));
        }
    };
    let parent: Option<Uuid> = sqlx::query_scalar(statement)
        .bind(parent_id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(classify_sqlx_error_owned)?;
    if parent.is_none() {
        return Err(AppError::Validation(
            "Service parent host does not exist".into(),
        ));
    }
    let expected = DataflowEndpoint {
        object_type: parent_type,
        object_id: parent_id,
    };
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let rows: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as("SELECT id, assigned_object_id FROM ipam_ipaddress WHERE id = ANY($1) ORDER BY id FOR SHARE")
        .bind(&ids).fetch_all(&mut *connection).await.map_err(classify_sqlx_error_owned)?;
    if rows.len() != ids.len() {
        return Err(AppError::Validation(
            "Service IP binding does not exist".into(),
        ));
    }
    for (id, assigned) in rows {
        let owners =
            super::super::native::ipam_repository::address_host_owners(connection, id).await?;
        if !super::super::native::ipam_repository::address_assignment_valid(connection, id).await?
            || owners.iter().any(|owner| owner != &expected)
            || (assigned.is_some() && !owners.contains(&expected))
        {
            return Err(AppError::Validation(
                "Service IP binding does not belong to its parent host".into(),
            ));
        }
    }
    Ok(())
}

async fn replace_service_ipaddresses(
    connection: &mut PgConnection,
    service_id: Uuid,
    ids: &[Uuid],
) -> Result<(), AppError> {
    sqlx::query("DELETE FROM ipam_service_ipaddresses WHERE service_id = $1")
        .bind(service_id)
        .execute(&mut *connection)
        .await
        .map_err(classify_sqlx_error_owned)?;
    sqlx::query("INSERT INTO ipam_service_ipaddresses (service_id, ipaddress_id) SELECT $1, id FROM (SELECT DISTINCT unnest($2::uuid[]) AS id) bindings")
        .bind(service_id).bind(ids).execute(&mut *connection).await.map_err(classify_sqlx_error_owned)?;
    Ok(())
}

impl ServiceRepository for SqlxServiceRepository {
    async fn get_by_id(
        &self,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ServiceRecord>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(&mut connection, id, visibility).await
    }

    async fn list(
        &self,
        params: ServiceListParams<'_>,
    ) -> Result<(Vec<ServiceRecord>, i64), AppError> {
        let limit = clamp_limit(params.limit) as i64;
        let offset = clamp_offset(params.offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
        builder
            .push(SERVICE_ROW_COLUMNS)
            .push(", COUNT(*) OVER() AS total_count FROM ipam_service");
        Self::push_list_filters(&mut builder, &params)?;
        push_order_by(&mut builder, SERVICE_COLUMNS, params.sort.as_ref(), "name");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list services: {}", e)))?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!("Failed to read service total_count: {}", e))
            })?,
            // The empty page must report the same filtered total, never the
            // unfiltered row count.
            None => self.count_filtered(&params).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<ServiceRecord>, AppError>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_service: &NewService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<WrittenService, AppError> {
        let mut transaction = self.begin_mutation().await?;
        Self::authorize_create_candidate(&mut transaction, authorize, new_service).await?;

        validate_service_ipaddresses(
            transaction.as_mut(),
            new_service.parent_object_type_id,
            new_service.parent_object_id,
            &new_service.ipaddresses,
        )
        .await?;
        Self::insert_row(transaction.as_mut(), new_service).await?;

        // The insert and its reference waits can outlive the first decision;
        // replay the stored identity and the newly attached references.
        Self::authorize_create_candidate(&mut transaction, authorize, new_service).await?;
        let written = Self::written_service(&mut transaction, authorize, new_service.id).await?;
        transaction.commit().await?;
        Ok(written)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<WrittenService>, AppError> {
        let mappings = changes
            .port_mappings
            .as_deref()
            .map(validate_port_mappings)
            .transpose()?;
        let mut transaction = self.begin_mutation().await?;
        // The existing missing-id contract is kept: a missing row is `None`
        // before any authority decision.
        let Some(original) = Self::locked_original(transaction.as_mut(), id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row, before any
        // stored-state-dependent validation error.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                service_policy_attributes(),
            )
            .await?;

        let ipaddresses = changes
            .ipaddresses
            .as_deref()
            .unwrap_or(&original.ipaddresses);
        let mut effective_ips: Vec<Uuid> = ipaddresses.to_vec();
        effective_ips.sort_unstable();
        effective_ips.dedup();
        let stored_ips: BTreeSet<Uuid> = original.ipaddresses.iter().copied().collect();
        let added_ips: Vec<Uuid> = effective_ips
            .iter()
            .copied()
            .filter(|id| !stored_ips.contains(id))
            .collect();

        let name = changes
            .name
            .clone()
            .unwrap_or_else(|| original.name.clone());
        let parent_object_type_id = changes
            .parent_object_type_id
            .unwrap_or(original.parent_object_type_id);
        let parent_object_id = changes
            .parent_object_id
            .unwrap_or(original.parent_object_id);
        let parent_changed = (parent_object_type_id, parent_object_id)
            != (original.parent_object_type_id, original.parent_object_id);
        let description = if changes.description.is_some() {
            changes.description.clone()
        } else {
            original.description.clone()
        };

        // Only a reference the payload actually changes is newly attached; an
        // unchanged parent or binding keeps its row and needs no new read right.
        if parent_changed {
            Self::authorize_parent_reference(
                &mut transaction,
                authorize,
                parent_object_type_id,
                parent_object_id,
            )
            .await?;
        }
        Self::authorize_new_ipaddresses(&mut transaction, authorize, added_ips.iter().copied())
            .await?;

        validate_service_ipaddresses(
            transaction.as_mut(),
            parent_object_type_id,
            parent_object_id,
            ipaddresses,
        )
        .await?;

        sqlx::query(
            r#"
            UPDATE ipam_service
            SET name = $2,
                parent_object_type_id = $3, parent_object_id = $4,
                description = $5
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(parent_object_type_id)
        .bind(parent_object_id)
        .bind(description.clone().unwrap_or_default())
        .execute(&mut *transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
        if let Some(port_mappings) = mappings {
            sqlx::query("UPDATE ipam_service SET port_mappings = $2 WHERE id = $1")
                .bind(id)
                .bind(port_mappings)
                .execute(&mut *transaction)
                .await
                .map_err(classify_sqlx_error_owned)?;
        }
        replace_service_ipaddresses(transaction.as_mut(), id, &effective_ips).await?;

        // Replay the object decision and only the references this payload
        // changed, immediately before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Update,
                id,
                service_policy_attributes(),
            )
            .await?;
        if parent_changed {
            Self::authorize_parent_reference(
                &mut transaction,
                authorize,
                parent_object_type_id,
                parent_object_id,
            )
            .await?;
        }
        Self::authorize_new_ipaddresses(&mut transaction, authorize, added_ips.iter().copied())
            .await?;

        let written = Self::written_service(&mut transaction, authorize, id).await?;
        transaction.commit().await?;
        Ok(Some(written))
    }

    async fn bulk_create(
        &self,
        items: &[NewService],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkCreateResult<WrittenService>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        // A deferred unique violation would otherwise surface at the final
        // commit and roll back valid items too.
        bulk_insert::prepare(&mut transaction).await?;

        // Every concrete candidate is decided before the first insert. An
        // authority refusal is a request error and the whole batch is rolled
        // back: a partially authorized batch would let an unauthorized item hide
        // behind an authorized sibling.
        for item in items {
            Self::authorize_create_candidate(&mut transaction, authorize, item).await?;
        }

        let created =
            bulk_insert::execute_in_transaction(&mut transaction, items, |connection, item| {
                Box::pin(async move {
                    validate_service_ipaddresses(
                        connection,
                        item.parent_object_type_id,
                        item.parent_object_id,
                        &item.ipaddresses,
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                    SqlxServiceRepository::insert_row(connection, item)
                        .await
                        .map_err(|error| {
                            format!("Failed to insert service '{}': {error}", item.name)
                        })?;
                    // The savepoint reloads the persisted row, so its bindings
                    // are the stored ascending ids the detail read would return,
                    // never the payload's order or duplicates.
                    SqlxServiceRepository::load(connection, item.id, None)
                        .await
                        .map_err(|error| {
                            format!("Failed to insert service '{}': {error}", item.name)
                        })?
                        .ok_or_else(|| {
                            format!("Failed to insert service '{}': row disappeared", item.name)
                        })
                })
            })
            .await?;

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's reference lock, so the current authority of the
        // whole batch is re-decided after that wait. A failure here rolls back
        // the owning transaction instead of persisting a stale decision.
        for record in &created.created {
            self.authorize_persisted_create(&mut transaction, authorize, record)
                .await?;
        }
        let mut written = Vec::with_capacity(created.created.len());
        for record in &created.created {
            written.push(Self::written_service(&mut transaction, authorize, record.id).await?);
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!("Failed to commit bulk service insert: {}", e))
        })?;
        Ok(BulkCreateResult {
            created: written,
            errors: created.errors,
        })
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        // The established idempotent contract is kept: a missing row still
        // answers 204, and Delete authority is decided on the requested identity
        // either way.
        let stored = Self::locked_original(transaction.as_mut(), id).await?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                service_policy_attributes(),
            )
            .await?;
        if stored.is_some() {
            replace_service_ipaddresses(transaction.as_mut(), id, &[]).await?;
            // The shared guard reports an inbound block instead of detaching,
            // rewriting or cascading the referencing rows.
            delete_inventory_record_in_transaction(&mut transaction, "ipam_service", id).await?;
        }
        // The guard scans referencing rows after the first decision; re-authorize
        // the same identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                service_policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

impl SqlxServiceRepository {
    /// Replay the Create decision of one already-persisted bulk candidate on the
    /// batch transaction, including the references it actually attached.
    async fn authorize_persisted_create(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        record: &ServiceRecord,
    ) -> Result<(), AppError> {
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                record.id,
                service_policy_attributes(),
            )
            .await?;
        Self::authorize_parent_reference(
            transaction,
            authorize,
            record.parent_object_type_id,
            record.parent_object_id,
        )
        .await?;
        Self::authorize_new_ipaddresses(transaction, authorize, record.ipaddresses.iter().copied())
            .await
    }
}
