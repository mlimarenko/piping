//! ContactAssignment repository — typed read scope and transaction-bound writers.
//!
//! `tenancy.contactassignment` is a registered coarse public type: its closed
//! projection is the row identity plus the `object_type` discriminator, so no
//! typed facet is invented here. The polymorphic target is decided by its own
//! class `Read` on the stored target identity, loaded from the type's registered
//! table, so the same UUID under another content type can never satisfy that
//! decision. Contact and role are separate classes with the same closed
//! projection. A create or an update therefore decides the assignment object, the
//! contact, the role and the target pair, and never claims a standalone read right
//! on the row it mutates.
//!
//! The response label of one assignment is rendered under the target class's own
//! read. On the read paths the route resolves a whole page through the canonical
//! visible object-reference resolver; on the writer paths the label is the current
//! decision on the writer's own transaction. A Device or VirtualMachine target is
//! additionally a connection target, so its label needs the
//! `Read × CONNECTION_TARGET` ceiling; a refused or absent target keeps the
//! structural `object_type`/`object_id` and loses only the label.

use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{Acquire, PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::{
    closed_reference_projection, current_reference_read,
};
use crate::inventory::domain::content_type;
use crate::inventory::domain::native::dataflow::{DataflowEndpoint, EndpointType};
use crate::inventory::infrastructure::persistence::repositories::content_type_lookup::lookup_content_type_id;
use crate::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_string_in,
    push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of an assignment row.
const CONTACT_ASSIGNMENT_CONTENT_TYPE: &str = "tenancy.contactassignment";

/// The content type of the contact a row references.
const CONTACT_CONTENT_TYPE: &str = "tenancy.contact";

/// The content type of the contact role a row references.
const CONTACT_ROLE_CONTENT_TYPE: &str = "tenancy.contactrole";

pub const CONTACT_ASSIGNMENT_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "contentType",
        "object_type_id",
        "content_type",
        "object_type_id",
        "contentTypes",
        "inventory.resources.fields.contentType",
    ),
    ListColumn::sortable("objectId", "object_id", "inventory.resources.fields.object"),
    ListColumn::fk_filter(
        "contact",
        "contact_id",
        "contact_id",
        "contact_id",
        "contacts",
        "inventory.resources.fields.contact",
    ),
    ListColumn::fk_filter(
        "role",
        "role_id",
        "role_id",
        "role_id",
        "contactRoles",
        "inventory.resources.fields.role",
    ),
    ListColumn::enum_filter(
        "priority",
        "priority",
        "priority",
        "inventory.resources.fields.priority",
    ),
];

/// The row predicate of `tenancy.contactassignment`. The class is a registered
/// coarse public type with no declared attribute keys, so only the identity and
/// the discriminator are representable; a stored constraint naming another facet
/// is unrepresentable here and compiles to "no row", never to an invented column.
const CONTACT_ASSIGNMENT_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "a.id",
    object_type: "'tenancy.contactassignment'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

/// Minimal representation of a `tenancy_contactassignment` row exposed by the REST API.
#[derive(Debug, Clone)]
pub struct ContactAssignmentRecord {
    pub id: Uuid,
    pub content_type: Uuid,
    pub object_id: Uuid,
    pub contact_id: Uuid,
    pub role_id: Uuid,
    pub priority: Option<String>,
}

/// The stored echo of one writer: the row plus its current target projection.
///
/// `object_type` is the stored target type token and `label` is the target's own
/// current label decision, so a refused or absent target keeps the type/id and
/// reports no label.
#[derive(Debug, Clone)]
pub struct ContactAssignmentEcho {
    pub record: ContactAssignmentRecord,
    pub object_type: String,
    pub label: Option<String>,
}

/// Input for creating a new `tenancy_contactassignment` row.
#[derive(Debug, Clone)]
pub struct NewContactAssignment {
    pub id: Uuid,
    pub content_type: Uuid,
    pub object_id: Uuid,
    pub contact_id: Uuid,
    pub role_id: Uuid,
    pub priority: Option<String>,
}

/// Fields that may be updated on an existing `tenancy_contactassignment` row.
#[derive(Debug, Clone)]
pub struct UpdateContactAssignment {
    pub content_type: Option<Uuid>,
    pub object_id: Option<Uuid>,
    pub contact_id: Option<Uuid>,
    pub role_id: Option<Uuid>,
    pub priority: Option<String>,
}

/// Result of a bulk-create operation.
pub type BulkContactAssignmentResult =
    super::super::bulk_insert::BulkCreateResult<ContactAssignmentEcho>;

/// Filters, search and sort of one `list` call.
#[derive(Debug, Clone, Default)]
pub struct ContactAssignmentFilter<'a> {
    pub content_types: &'a [Uuid],
    pub object_ids: &'a [Uuid],
    pub role_ids: &'a [Uuid],
    pub contact_ids: &'a [Uuid],
    pub priorities: &'a [String],
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row.
    pub visibility: Option<VisibilityPredicate>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait ContactAssignmentRepository: Send + Sync {
    /// The one public detail read: the caller's typed Inventory row predicate
    /// decides the row.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ContactAssignmentRecord>, AppError>;
    async fn list(
        &self,
        filter: ContactAssignmentFilter<'_>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<ContactAssignmentRecord>, i64), AppError>;
    /// Insert one assignment, decided by the canonical authorizer on the candidate
    /// row and on every newly attached reference.
    async fn create(
        &self,
        new_assignment: &NewContactAssignment,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ContactAssignmentEcho, AppError>;
    /// Apply the payload's own fields to the locked row.
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateContactAssignment,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ContactAssignmentEcho>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewContactAssignment],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkContactAssignmentResult, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

#[derive(Clone)]
pub struct SqlxContactAssignmentRepository {
    pool: PgPool,
}

/// The one row projection shared by the list candidate set, the detail read and
/// the writer's stored echo.
const CONTACT_ASSIGNMENT_SELECT: &str =
    "SELECT a.id, a.object_type_id, a.object_id, a.contact_id, a.role_id, a.priority";

const CONTACT_ASSIGNMENT_FROM: &str = " FROM tenancy_contactassignment a";

/// Authorize one persisted reference for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator.
async fn authorize_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &str,
    field: &str,
    id: Uuid,
) -> Result<(), AppError> {
    let definition = content_type::by_token(token)
        .ok_or_else(|| AppError::Internal(format!("unregistered reference type: {token}")))?;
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

/// The typed connection-target kind of a target class, if that class is a host.
fn connection_target_kind(token: &str) -> Option<EndpointType> {
    match token {
        "dcim.device" => Some(EndpointType::Device),
        "virtualization.virtualmachine" => Some(EndpointType::VirtualMachine),
        _ => None,
    }
}

impl SqlxContactAssignmentRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Resolve a NetBox-style content type (`app_label`, `model`) to its seeded
    /// `inventory_content_type` UUID. Pure SELECT — zero-legacy: the content-type
    /// vocabulary is seeded from the registry by migration, so write-time never
    /// mints a row. An unknown/unseeded type is a client error (400), never an
    /// INSERT.
    pub async fn resolve_content_type(
        &self,
        app_label: &str,
        model: &str,
    ) -> Result<Uuid, AppError> {
        lookup_content_type_id(&self.pool, app_label, model)
            .await?
            .ok_or_else(|| {
                AppError::Validation(format!(
                    "Unknown content type {:?}: not a seeded inventory content type",
                    content_type::token(app_label, model)
                ))
            })
    }

    /// The stored target type token of one `object_type_id`, read on the caller's
    /// connection.
    async fn target_token(
        connection: &mut PgConnection,
        type_id: Uuid,
    ) -> Result<Option<String>, AppError> {
        Ok(sqlx::query_as::<_, (String, String)>(
            "SELECT app_label, model FROM inventory_content_type WHERE id = $1",
        )
        .bind(type_id)
        .fetch_optional(connection)
        .await
        .map_err(classify_sqlx_error_owned)?
        .map(|(app_label, model)| content_type::token(&app_label, &model)))
    }

    fn parse_row(row: &PgRow) -> Result<ContactAssignmentRecord, AppError> {
        Ok(ContactAssignmentRecord {
            id: row.try_get("id").map_err(|e| {
                AppError::Database(format!("Failed to read contact_assignment id: {}", e))
            })?,
            content_type: row.try_get("object_type_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read contact_assignment object_type_id: {}",
                    e
                ))
            })?,
            object_id: row.try_get("object_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read contact_assignment object_id: {}",
                    e
                ))
            })?,
            contact_id: row.try_get("contact_id").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read contact_assignment contact_id: {}",
                    e
                ))
            })?,
            role_id: row.try_get("role_id").map_err(|e| {
                AppError::Database(format!("Failed to read contactassignment role_id: {}", e))
            })?,
            priority: row.try_get::<Option<String>, _>("priority").map_err(|e| {
                AppError::Database(format!("Failed to read contactassignment priority: {}", e))
            })?,
        })
    }

    /// The canonical native write transaction: READ COMMITTED, tag membership
    /// authorization, then the hardware graph. An assignment stores but never
    /// writes `tags` or `custom_field_data`, so it takes no field-catalog lock.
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
        Ok(transaction)
    }

    /// Load one row under the caller's row scope. `visibility` is the typed
    /// Inventory row predicate.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
    ) -> Result<Option<ContactAssignmentRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(CONTACT_ASSIGNMENT_SELECT);
        builder.push(CONTACT_ASSIGNMENT_FROM);
        builder.push(" WHERE a.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(
                &mut builder,
                predicate,
                &CONTACT_ASSIGNMENT_VISIBILITY_COLUMNS,
            );
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load contact_assignment: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for the stored references an omission keeps.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<ContactAssignmentRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new(CONTACT_ASSIGNMENT_SELECT);
        builder.push(CONTACT_ASSIGNMENT_FROM);
        builder.push(" WHERE a.id = ").push_bind(id);
        builder.push(" FOR UPDATE OF a");
        let row = builder
            .build()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| AppError::Database(format!("Failed to lock contact_assignment: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The one insert owner shared by the single and bulk writers.
    async fn insert_row(
        connection: &mut PgConnection,
        new_assignment: &NewContactAssignment,
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO tenancy_contactassignment (
                id, object_type_id, object_id, contact_id, role_id, priority, custom_field_data, tags
            )
            VALUES ($1, $2, $3, $4, $5, $6, '{}'::jsonb, '{}')
            "#,
        )
        .bind(new_assignment.id)
        .bind(new_assignment.content_type)
        .bind(new_assignment.object_id)
        .bind(new_assignment.contact_id)
        .bind(new_assignment.role_id)
        .bind(new_assignment.priority.as_deref())
        .execute(connection)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create contact_assignment: {}", e)))?;
        Ok(())
    }

    /// The exact policy projection of one assignment: a registered coarse public
    /// type, so its closed projection is the `object_type` discriminator.
    fn projection() -> Value {
        json!({ "object_type": CONTACT_ASSIGNMENT_CONTENT_TYPE })
    }

    /// Authorize one persisted target for `Read` on the target's own identity.
    ///
    /// The type token comes from the row's `object_type_id`, never from a guessed
    /// id space, so the same UUID under another content type is a different
    /// reference and does not satisfy this decision. The row is loaded from that
    /// type's registered table `FOR SHARE` and only its closed projection reaches
    /// the evaluator.
    async fn authorize_target(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        content_type_id: Uuid,
        object_id: Uuid,
    ) -> Result<(), AppError> {
        let token = Self::target_token(&mut **transaction, content_type_id)
            .await?
            .ok_or_else(|| {
                AppError::Validation(
                    "Contact assignment requires an existing contactable typed target".into(),
                )
            })?;
        authorize_reference(transaction, authorize, &token, "object_id", object_id).await
    }

    /// The candidate decision of one create: the object identity, then every newly
    /// attached reference. The single writer and each bulk savepoint call it before
    /// the insert, and the bulk batch replays it for every inserted candidate
    /// immediately before the owning commit.
    async fn authorize_create_candidate(
        transaction: &mut Transaction<'_, Postgres>,
        new_assignment: &NewContactAssignment,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        // The object decision precedes the references, so an unauthorized caller
        // cannot probe a contact, a role or a target.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Create,
                new_assignment.id,
                Self::projection(),
            )
            .await?;
        authorize_reference(
            transaction,
            authorize,
            CONTACT_CONTENT_TYPE,
            "contact_id",
            new_assignment.contact_id,
        )
        .await?;
        authorize_reference(
            transaction,
            authorize,
            CONTACT_ROLE_CONTENT_TYPE,
            "role_id",
            new_assignment.role_id,
        )
        .await?;
        Self::authorize_target(
            transaction,
            authorize,
            new_assignment.content_type,
            new_assignment.object_id,
        )
        .await
    }

    /// The current target projection of one stored row on the caller's
    /// connection: the stored type token plus the label under that target's own
    /// class read. Only a refusal or an absent row withholds the label; a Device
    /// or VirtualMachine additionally needs the connection-target ceiling, and any
    /// other failure propagates.
    async fn stored_label(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        record: &ContactAssignmentRecord,
    ) -> Result<(String, Option<String>), AppError> {
        let Some(token) = Self::target_token(transaction.as_mut(), record.content_type).await?
        else {
            return Ok((String::new(), None));
        };
        let Some(row) =
            current_reference_read(transaction.as_mut(), authorize, &token, record.object_id)
                .await?
        else {
            return Ok((token, None));
        };
        // Every contactable class labels itself by `name`, the same expression the
        // object-reference resolver reads; a host row is also a connection target,
        // so its label additionally needs the host's own ceiling.
        if let Some(object_type) = connection_target_kind(&token) {
            match authorize
                .authorize_connection_target(
                    transaction.as_mut(),
                    Action::Read,
                    DataflowEndpoint {
                        object_type,
                        object_id: record.object_id,
                    },
                )
                .await
            {
                Ok(()) => {}
                Err(AppError::Forbidden(_)) => return Ok((token, None)),
                Err(error) => return Err(error),
            }
        }
        Ok((token, row["name"].as_str().map(str::to_owned)))
    }

    /// The post-mutation read-back on the writer's own transaction: the stored row
    /// plus its current target label decision. No preflight scope is restated and
    /// no row predicate is claimed — the mutation decision is the writer's
    /// authority.
    async fn stored_echo(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ContactAssignmentEcho, AppError> {
        let record = Self::load(transaction.as_mut(), id, None)
            .await?
            .ok_or_else(|| AppError::Database("Contact assignment disappeared".to_string()))?;
        let (object_type, label) = Self::stored_label(transaction, authorize, &record).await?;
        Ok(ContactAssignmentEcho {
            record,
            object_type,
            label,
        })
    }

    /// One create unit: candidate decision, the insert, the replay and the stored
    /// echo. The single writer wraps it in its own transaction; the bulk writer
    /// wraps each item in a savepoint of the batch transaction, so a refused or
    /// failed item rolls back as one unit.
    async fn create_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        new_assignment: &NewContactAssignment,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ContactAssignmentEcho, AppError> {
        Self::authorize_create_candidate(transaction, new_assignment, authorize).await?;

        Self::insert_row(transaction.as_mut(), new_assignment).await?;

        // The insert and its FK waits can outlive the first decisions; replay the
        // stored identity and the attached references before the unit is released.
        Self::authorize_create_candidate(transaction, new_assignment, authorize).await?;

        Self::stored_echo(transaction, new_assignment.id, authorize).await
    }

    fn push_list_filters(
        builder: &mut QueryBuilder<Postgres>,
        filter: &ContactAssignmentFilter<'_>,
    ) {
        let ContactAssignmentFilter {
            content_types,
            object_ids,
            role_ids,
            contact_ids,
            priorities,
            search,
            sort: _,
            visibility,
        } = filter;
        let mut where_state = WhereState::new();
        if let Some(visibility) = visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &CONTACT_ASSIGNMENT_VISIBILITY_COLUMNS);
        }
        push_uuid_in(builder, &mut where_state, "a.object_type_id", content_types);
        push_uuid_in(builder, &mut where_state, "a.object_id", object_ids);
        push_uuid_in(builder, &mut where_state, "a.role_id", role_ids);
        push_uuid_in(builder, &mut where_state, "a.contact_id", contact_ids);
        push_string_in(builder, &mut where_state, "a.priority", priorities);
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "a.object_id",
                "a.priority",
                "ct.app_label",
                "ct.model",
                "c.name",
                "c.title",
                "c.phone",
                "c.email",
                "r.name",
                "r.slug",
            ],
            search.as_deref(),
        );
    }

    async fn count_filtered(&self, filter: &ContactAssignmentFilter<'_>) -> Result<i64, AppError> {
        let mut builder = QueryBuilder::new(
            r#"
            SELECT COUNT(*)
            FROM tenancy_contactassignment a
            LEFT JOIN inventory_content_type ct ON ct.id = a.object_type_id
            LEFT JOIN tenancy_contact c ON c.id = a.contact_id
            LEFT JOIN tenancy_contactrole r ON r.id = a.role_id
            "#,
        );
        Self::push_list_filters(&mut builder, filter);
        builder
            .build_query_scalar()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count contact_assignments: {e}")))
    }
}

impl ContactAssignmentRepository for SqlxContactAssignmentRepository {
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<ContactAssignmentRecord>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(
            &mut connection,
            id,
            (!visibility.is_always()).then_some(visibility),
        )
        .await
    }

    async fn list(
        &self,
        filter: ContactAssignmentFilter<'_>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<(Vec<ContactAssignmentRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::new(
            r#"
            SELECT a.id, a.object_type_id, a.object_id, a.contact_id, a.role_id, a.priority,
                   COUNT(*) OVER() AS total_count
            FROM tenancy_contactassignment a
            LEFT JOIN inventory_content_type ct ON ct.id = a.object_type_id
            LEFT JOIN tenancy_contact c ON c.id = a.contact_id
            LEFT JOIN tenancy_contactrole r ON r.id = a.role_id
            "#,
        );
        Self::push_list_filters(&mut builder, &filter);
        push_order_by(
            &mut builder,
            CONTACT_ASSIGNMENT_COLUMNS,
            filter.sort.as_ref(),
            "a.id",
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder.build().fetch_all(&self.pool).await.map_err(|e| {
            AppError::Database(format!("Failed to list contact_assignments: {}", e))
        })?;

        let total = match rows.first() {
            Some(row) => row.try_get("total_count").map_err(|e| {
                AppError::Database(format!(
                    "Failed to read contact_assignment total_count: {}",
                    e
                ))
            })?,
            None => self.count_filtered(&filter).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_assignment: &NewContactAssignment,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<ContactAssignmentEcho, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let record =
            Self::create_in_transaction(&mut transaction, new_assignment, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateContactAssignment,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<ContactAssignmentEcho>, AppError> {
        let mut transaction = self.begin_mutation().await?;
        let Some(existing) = Self::lock_preimage(&mut transaction, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row before any
        // stored-state-dependent reference decision.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;

        let content_type = changes.content_type.unwrap_or(existing.content_type);
        let object_id = changes.object_id.unwrap_or(existing.object_id);
        let contact_id = changes.contact_id.unwrap_or(existing.contact_id);
        let role_id = changes.role_id.unwrap_or(existing.role_id);
        let priority = if changes.priority.is_some() {
            changes.priority.clone()
        } else {
            existing.priority
        };
        // Only a reference the payload actually attaches is newly attached. The
        // merged target pair counts as one reference: a type-only change with the
        // same id is still a different target. An unchanged reference keeps its row
        // and needs no new read right; the required FKs have no clear path.
        let attaches_contact = contact_id != existing.contact_id;
        let attaches_role = role_id != existing.role_id;
        let attaches_target =
            (content_type, object_id) != (existing.content_type, existing.object_id);
        Self::authorize_attached_references(
            &mut transaction,
            authorize,
            contact_id,
            role_id,
            content_type,
            object_id,
            attaches_contact,
            attaches_role,
            attaches_target,
        )
        .await?;

        sqlx::query(
            r#"
            UPDATE tenancy_contactassignment
            SET object_type_id = $2, object_id = $3, contact_id = $4, role_id = $5, priority = $6
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(content_type)
        .bind(object_id)
        .bind(contact_id)
        .bind(role_id)
        .bind(priority.as_deref())
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update contact_assignment: {}", e)))?;

        // Replay immediately before commit; the write may have waited on a row
        // lock or a referenced row.
        authorize
            .authorize(transaction.as_mut(), Action::Update, id, Self::projection())
            .await?;
        Self::authorize_attached_references(
            &mut transaction,
            authorize,
            contact_id,
            role_id,
            content_type,
            object_id,
            attaches_contact,
            attaches_role,
            attaches_target,
        )
        .await?;

        let record = Self::stored_echo(&mut transaction, id, authorize).await?;
        transaction
            .commit()
            .await
            .map_err(classify_sqlx_error_owned)?;
        Ok(Some(record))
    }

    async fn bulk_create(
        &self,
        items: &[NewContactAssignment],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkContactAssignmentResult, AppError> {
        let mut inserted = Vec::new();
        let mut errors = Vec::new();

        // One batch transaction and one graph lock, with one savepoint per item: a
        // refused or failed item rolls back alone while the others still commit.
        // Constraints are made immediate so a bad reference or a duplicate surfaces
        // inside its own savepoint.
        let mut transaction = self.begin_mutation().await?;
        super::super::bulk_insert::prepare(&mut transaction).await?;

        for item in items {
            let mut savepoint = transaction.begin().await.map_err(|error| {
                AppError::Database(format!("Failed to open savepoint: {error}"))
            })?;
            match Self::create_in_transaction(&mut savepoint, item, authorize).await {
                Ok(_) => {
                    savepoint.commit().await.map_err(|error| {
                        AppError::Database(format!("Failed to release savepoint: {error}"))
                    })?;
                    // The echo is rebuilt after the final replay below, so no value
                    // read before a later wait is returned as current.
                    inserted.push(item.id);
                }
                Err(error) => {
                    savepoint.rollback().await.map_err(|rollback_error| {
                        AppError::Database(format!(
                            "Failed to roll back savepoint: {rollback_error}"
                        ))
                    })?;
                    errors.push(format!("Failed to insert contact_assignment: {error}"));
                }
            }
        }

        // The items inserted earlier completed their own replay before this batch
        // waited on a later item's locks, so the current authority of the whole
        // batch must be re-decided after that wait. A failure here rolls back the
        // owning transaction instead of persisting a stale decision.
        let persisted: Vec<&NewContactAssignment> = items
            .iter()
            .filter(|item| inserted.contains(&item.id))
            .collect();
        for item in &persisted {
            Self::authorize_create_candidate(&mut transaction, item, authorize).await?;
        }
        let mut created = Vec::with_capacity(persisted.len());
        for item in &persisted {
            created.push(Self::stored_echo(&mut transaction, item.id, authorize).await?);
        }

        transaction.commit().await.map_err(|e| {
            AppError::Database(format!(
                "Failed to commit bulk contact_assignment insert: {}",
                e
            ))
        })?;

        Ok(BulkContactAssignmentResult { created, errors })
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        // Delete authority is decided on the requested identity inside the write
        // transaction, before the shared guard scans the graph. An assignment has no
        // authored reference whose read could stand in for this decision.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        // A missing row keeps the established idempotent 204 contract.
        if Self::lock_preimage(&mut transaction, id).await?.is_some() {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut transaction,
                "tenancy_contactassignment",
                id,
            )
            .await?;
        }
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(transaction.as_mut(), Action::Delete, id, Self::projection())
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

impl SqlxContactAssignmentRepository {
    /// Decide the references an update newly attaches, in the same order as a
    /// create: contact, role, then the target pair.
    #[expect(
        clippy::too_many_arguments,
        reason = "the three effective references and their three changed flags describe one stored preimage/effective pair; a struct would copy this repository's row projection"
    )]
    async fn authorize_attached_references(
        transaction: &mut Transaction<'_, Postgres>,
        authorize: &mut dyn InventoryMutationAuthorizer,
        contact_id: Uuid,
        role_id: Uuid,
        content_type: Uuid,
        object_id: Uuid,
        attaches_contact: bool,
        attaches_role: bool,
        attaches_target: bool,
    ) -> Result<(), AppError> {
        if attaches_contact {
            authorize_reference(
                transaction,
                authorize,
                CONTACT_CONTENT_TYPE,
                "contact_id",
                contact_id,
            )
            .await?;
        }
        if attaches_role {
            authorize_reference(
                transaction,
                authorize,
                CONTACT_ROLE_CONTENT_TYPE,
                "role_id",
                role_id,
            )
            .await?;
        }
        if attaches_target {
            Self::authorize_target(transaction, authorize, content_type, object_id).await?;
        }
        Ok(())
    }
}
