//! ContactAssignments REST routes — full CRUD.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `ContactAssignmentRepository` on `AppState`. `tenancy.contactassignment` is a
//! registered coarse type, so its row predicate carries the identity and the
//! discriminator only, and a grant matching no row is an empty page while a
//! hidden row reads as missing.
//!
//! The polymorphic target is decided by its own class `Read`: the page collects
//! every `(object_type_id, object_id)` pair and resolves labels through the
//! canonical visible object-reference resolver, so a target the caller may not
//! read keeps its structural `object_type`/`object_id` and reports no label. A
//! Device or VirtualMachine target additionally carries the
//! `Read × CONNECTION_TARGET` ceiling the host lists apply. The writers decide the
//! object, the contact, the role and the target pair inside the write
//! transaction, and render the stored echo label under that same current
//! authority.

use std::collections::HashMap;

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::connection_target_visibility::{
    InventoryReadPolicyContext, InventoryReadVisibility, resolve_inventory_read_context,
};
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::inventory::association_access::resolve_association_refs;
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::VisibilityPredicate;
use piping_inventory_domain::inventory::domain::ObjectRef;
use piping_inventory_domain::inventory::domain::content_type::CONTACT_ASSIGNMENT_OBJECT_TYPES;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    CONTACT_ASSIGNMENT_COLUMNS, ContactAssignmentFilter, ContactAssignmentRecord,
    ContactAssignmentRepository, NewContactAssignment, UpdateContactAssignment,
};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::tenancy::contact_assignment_repository::ContactAssignmentEcho;
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_strings, parse_csv_uuids};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::{InventoryListEnvelope, parse_optional_uuid, parse_uuid};

const CONTENT_TYPE_CONTACT_ASSIGNMENT: &str = "tenancy.contactassignment";

#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct ContactAssignmentListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    /// Filter assignments by comma-separated content-type UUIDs.
    pub content_type: Option<String>,
    /// Filter assignments by comma-separated target entity UUIDs.
    pub object_id: Option<String>,
    /// Filter assignments by comma-separated contact role UUIDs.
    pub role_id: Option<String>,
    /// Filter assignments by comma-separated contact UUIDs.
    pub contact_id: Option<String>,
    /// Filter assignments by comma-separated priority values.
    pub priority: Option<String>,
    /// Maximum number of contact assignments to return.
    pub limit: Option<u32>,
    /// Number of contact assignments to skip.
    pub offset: Option<u32>,
    /// Supported list-column key.
    pub sort: Option<String>,
    /// Sort direction.
    pub order: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ContactAssignmentCreatePayload {
    /// Target content type in NetBox `app_label.model` form (e.g. `"dcim.site"`,
    /// `"tenancy.tenant"`, `"dcim.device"`). Resolved to a seeded content-type
    /// UUID server-side, so the caller does not need to know the random UUID.
    pub object_type: String,
    pub object_id: String,
    pub contact_id: String,
    pub role_id: String,
    pub priority: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ContactAssignmentUpdatePayload {
    /// Target content type in NetBox `app_label.model` form. When present it is
    /// re-resolved to a seeded content-type UUID server-side.
    pub object_type: Option<String>,
    pub object_id: Option<String>,
    pub contact_id: Option<String>,
    pub role_id: Option<String>,
    pub priority: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ContactAssignmentBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<ContactAssignmentCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ContactAssignmentResponse {
    pub id: Uuid,
    /// Materialized polymorphic target. NOT NULL on this entity.
    pub object: ObjectRef,
    pub contact_id: Uuid,
    pub role_id: Uuid,
    pub priority: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkContactAssignmentResponse {
    pub created: Vec<ContactAssignmentResponse>,
    pub errors: Vec<String>,
}

/// Split a NetBox-style `app_label.model` string (e.g. `"dcim.site"`) into its
/// two segments, rejecting anything that is not exactly two non-empty parts or
/// is not a canonical contactable content type (see [`CONTACT_ASSIGNMENT_OBJECT_TYPES`]).
fn split_object_type(object_type: &str) -> Result<(String, String), AppError> {
    let trimmed = object_type.trim();
    let mut parts = trimmed.splitn(2, '.');
    match (parts.next(), parts.next()) {
        (Some(app_label), Some(model))
            if !app_label.trim().is_empty() && !model.trim().is_empty() && !model.contains('.') =>
        {
            let app_label = app_label.trim().to_string();
            let model = model.trim().to_string();
            let canonical = format!("{app_label}.{model}");
            if !CONTACT_ASSIGNMENT_OBJECT_TYPES.contains(&canonical.as_str()) {
                return Err(AppError::Validation(format!(
                    "Unsupported object_type {object_type:?}: not a contactable content type. \
                     Expected one of: {}",
                    CONTACT_ASSIGNMENT_OBJECT_TYPES.join(", ")
                )));
            }
            Ok((app_label, model))
        }
        _ => Err(AppError::Validation(format!(
            "Invalid object_type: expected \"app_label.model\" (e.g. \"dcim.site\"), got {object_type:?}"
        ))),
    }
}

fn map_contact_assignment(
    record: ContactAssignmentRecord,
    object: ObjectRef,
) -> ContactAssignmentResponse {
    ContactAssignmentResponse {
        id: record.id,
        object,
        contact_id: record.contact_id,
        role_id: record.role_id,
        priority: record.priority,
    }
}

/// Map one page of stored rows against the visible label projection of its
/// targets. A pair the resolver did not return keeps its structural id and
/// reports no label.
fn map_contact_assignments(
    records: Vec<ContactAssignmentRecord>,
    refs: &HashMap<(Uuid, Uuid), ObjectRef>,
) -> Vec<ContactAssignmentResponse> {
    records
        .into_iter()
        .map(|record| {
            let object = refs
                .get(&(record.content_type, record.object_id))
                .cloned()
                .unwrap_or(ObjectRef {
                    object_type: String::new(),
                    object_id: record.object_id,
                    label: None,
                });
            map_contact_assignment(record, object)
        })
        .collect()
}

/// The writer's stored echo: the row plus the target projection the writer's own
/// transaction decided.
fn map_contact_assignment_echo(echo: ContactAssignmentEcho) -> ContactAssignmentResponse {
    let record = echo.record;
    let object = ObjectRef {
        object_type: echo.object_type,
        object_id: record.object_id,
        label: echo.label,
    };
    map_contact_assignment(record, object)
}

/// The typed Inventory row scope of one assignment read. The class is coarse, so
/// only the identity and the `tenancy.contactassignment` discriminator are
/// representable. No applicable grant is refused; a grant matching no row is an
/// empty page.
fn contact_assignment_read_predicate(
    policy_context: &InventoryReadPolicyContext,
) -> Result<VisibilityPredicate, AppError> {
    match policy_context.compile(CONTENT_TYPE_CONTACT_ASSIGNMENT, &[])? {
        InventoryReadVisibility::Filtered(predicate) => Ok(predicate),
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
    }
}

/// Resolve the visible label projection of one page of targets. Each distinct
/// stored type token is compiled to its own class read (with the request-level
/// ConnectionTarget ceiling for hosts), so a target the caller may not read keeps
/// its structural id and reports no label.
async fn visible_target_refs(
    state: &AppState,
    context: &RequestContext,
    records: &[ContactAssignmentRecord],
) -> Result<HashMap<(Uuid, Uuid), ObjectRef>, AppError> {
    let pairs: Vec<(Uuid, Uuid)> = records
        .iter()
        .map(|record| (record.content_type, record.object_id))
        .collect();
    resolve_association_refs(state, context, &pairs).await
}

/// List contact assignments.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/contact-assignments",
    tag = "inventory",
    params(ContactAssignmentListQuery),
    responses(
        (status = 200, description = "Contact assignments", body = InventoryListEnvelope<ContactAssignmentResponse>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_contact_assignments(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<ContactAssignmentListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let read_context = match resolve_inventory_read_context(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = match contact_assignment_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let role_ids = match parse_csv_uuids(query.role_id.as_deref(), "role_id") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let contact_ids = match parse_csv_uuids(query.contact_id.as_deref(), "contact_id") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let content_types = match parse_csv_uuids(query.content_type.as_deref(), "content_type") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let object_ids = match parse_csv_uuids(query.object_id.as_deref(), "object_id") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let priorities = parse_csv_strings(query.priority.as_deref());
    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        CONTACT_ASSIGNMENT_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    match state
        .repositories
        .contact_assignments
        .list(
            ContactAssignmentFilter {
                content_types: &content_types,
                object_ids: &object_ids,
                role_ids: &role_ids,
                contact_ids: &contact_ids,
                priorities: &priorities,
                search: piping_inventory_domain::shared::list_query::search_pattern(
                    query.search.as_deref(),
                ),
                sort,
                visibility: (!visibility.is_always()).then_some(visibility),
            },
            query.limit,
            query.offset,
        )
        .await
    {
        Ok((records, total)) => {
            match visible_target_refs(&state, &request_context, &records).await {
                Ok(refs) => (
                    StatusCode::OK,
                    Json(InventoryListEnvelope {
                        items: map_contact_assignments(records, &refs),
                        total,
                        limit: resolved_limit,
                        offset: resolved_offset,
                    }),
                )
                    .into_response(),
                Err(error) => handle_app_error(error),
            }
        }
        Err(error) => handle_app_error(error),
    }
}

/// Get a contact assignment.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/contact-assignments/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Contact assignment ID"),
    ),
    responses(
        (status = 200, description = "Contact assignment", body = ContactAssignmentResponse),
        (status = 404, description = "Contact assignment not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_contact_assignment(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let read_context = match resolve_inventory_read_context(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = match contact_assignment_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let record = match state
        .repositories
        .contact_assignments
        .get_visible_by_id(id, &visibility)
        .await
    {
        Ok(Some(record)) => record,
        Ok(None) => {
            return handle_app_error(AppError::NotFound(
                "ContactAssignment not found".to_string(),
            ));
        }
        Err(error) => return handle_app_error(error),
    };
    match visible_target_refs(&state, &request_context, std::slice::from_ref(&record)).await {
        Ok(refs) => {
            let item = map_contact_assignments(vec![record], &refs)
                .pop()
                .ok_or_else(|| AppError::Internal("contact assignment projection is empty".into()));
            match item {
                Ok(body) => (StatusCode::OK, Json(body)).into_response(),
                Err(error) => handle_app_error(error),
            }
        }
        Err(error) => handle_app_error(error),
    }
}

/// Create a contact assignment.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/contact-assignments",
    tag = "inventory",
    request_body = ContactAssignmentCreatePayload,
    responses(
        (status = 201, description = "Contact assignment created", body = ContactAssignmentResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_contact_assignment(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ContactAssignmentCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let (app_label, model) = match split_object_type(&payload.object_type) {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let object_id = match parse_uuid(&payload.object_id, "object_id") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let contact_id = match parse_uuid(&payload.contact_id, "contact_id") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let role_id = match parse_uuid(&payload.role_id, "role_id") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let content_type = match state
        .repositories
        .contact_assignments
        .resolve_content_type(&app_label, &model)
        .await
    {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let new_assignment = NewContactAssignment {
        id: Uuid::now_v7(),
        content_type,
        object_id,
        contact_id,
        role_id,
        priority: payload.priority,
    };

    // The object and reference decisions are the canonical authorizer's on the
    // writer connection, so an unreadable contact, role or target refuses the
    // create before anything is stored.
    match state
        .repositories
        .contact_assignments
        .create(
            &new_assignment,
            &mut MutationAccess::new(&state, &request_context),
        )
        .await
    {
        Ok(echo) => (StatusCode::CREATED, Json(map_contact_assignment_echo(echo))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update a contact assignment.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/contact-assignments/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Contact assignment ID"),
    ),
    request_body = ContactAssignmentUpdatePayload,
    responses(
        (status = 200, description = "Contact assignment updated", body = ContactAssignmentResponse),
        (status = 404, description = "Contact assignment not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_contact_assignment(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<ContactAssignmentUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let contact_id = match parse_optional_uuid(payload.contact_id, "contact_id") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let role_id = match parse_optional_uuid(payload.role_id, "role_id") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let content_type = match payload.object_type {
        Some(object_type) => {
            let (app_label, model) = match split_object_type(&object_type) {
                Ok(v) => v,
                Err(error) => return handle_app_error(error),
            };
            match state
                .repositories
                .contact_assignments
                .resolve_content_type(&app_label, &model)
                .await
            {
                Ok(v) => Some(v),
                Err(error) => return handle_app_error(error),
            }
        }
        None => None,
    };
    let object_id = match parse_optional_uuid(payload.object_id, "object_id") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    let changes = UpdateContactAssignment {
        content_type,
        object_id,
        contact_id,
        role_id,
        priority: payload.priority,
    };

    // The stored preimage, the merged reference pair and every newly attached
    // reference are decided inside the write transaction; the route reads no
    // stored state and takes no standalone read right.
    match state
        .repositories
        .contact_assignments
        .update(
            id,
            &changes,
            &mut MutationAccess::new(&state, &request_context),
        )
        .await
    {
        Ok(Some(echo)) => (StatusCode::OK, Json(map_contact_assignment_echo(echo))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound(
            "ContactAssignment not found".to_string(),
        )),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a contact assignment.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/contact-assignments/{id}",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Contact assignment ID"),
    ),
    responses(
        (status = 204, description = "Contact assignment deleted"),
    ),
)]
pub async fn delete_contact_assignment(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(v) => v,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .contact_assignments
        .delete(id, &mut MutationAccess::new(&state, &request_context))
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Bulk-create contact assignments.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/contact-assignments/bulk",
    tag = "inventory",
    request_body = ContactAssignmentBulkCreatePayload,
    responses(
        (status = 200, description = "Bulk contact assignment create result", body = BulkContactAssignmentResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_contact_assignments(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ContactAssignmentBulkCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let mut items = Vec::new();
    for (index, p) in payload.items.into_iter().enumerate() {
        let (app_label, model) = match split_object_type(&p.object_type) {
            Ok(v) => v,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        let object_id = match parse_uuid(&p.object_id, "object_id") {
            Ok(v) => v,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        let contact_id = match parse_uuid(&p.contact_id, "contact_id") {
            Ok(v) => v,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        let role_id = match parse_uuid(&p.role_id, "role_id") {
            Ok(v) => v,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        let content_type = match state
            .repositories
            .contact_assignments
            .resolve_content_type(&app_label, &model)
            .await
        {
            Ok(v) => v,
            Err(error) => {
                return handle_app_error(AppError::Validation(format!("item {index}: {error:?}")));
            }
        };
        items.push(NewContactAssignment {
            id: Uuid::now_v7(),
            content_type,
            object_id,
            contact_id,
            role_id,
            priority: p.priority,
        });
    }

    // Each item's references are decided inside its own savepoint of the one
    // batch transaction, and the successful candidates are replayed before commit.
    match state
        .repositories
        .contact_assignments
        .bulk_create(&items, &mut MutationAccess::new(&state, &request_context))
        .await
    {
        Ok(result) => {
            let response = BulkContactAssignmentResponse {
                created: result
                    .created
                    .into_iter()
                    .map(map_contact_assignment_echo)
                    .collect(),
                errors: result.errors,
            };
            (StatusCode::OK, Json(response)).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}
