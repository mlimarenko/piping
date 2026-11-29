use std::future::Future;

use axum::{
    Extension, Json,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use uuid::Uuid;

use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::shared::request_context::RequestContext;

use super::{
    BulkError, BulkRequest, BulkResponse, BulkUpdate, DomainGroup, DomainPolicy, DomainRole,
    DomainUser, GroupInput, GroupResponse, PolicyInput, PolicyResponse, RoleInput, RoleResponse,
    UserInput, UserResponse, access_control_object_id, build_policy_from_input, build_user,
    ensure_collection_access, ensure_identity_administration, ensure_object_access,
    identity_binding_changes, parse_uuid,
};

/// Rejection message shared by the create and update phases of the user route.
const CREDENTIAL_NOT_SUPPORTED_IN_BULK: &str =
    "Credential operations are not supported in bulk user requests";

/// Authorize every object a bulk section names, before any phase runs.
///
/// The batch is authorized as a whole: the first denied object refuses the
/// request instead of applying the rest and reporting a per-item error, which
/// would leave a partially applied access-control change behind a 200. Items
/// whose id does not parse are skipped here — they cannot reach the service,
/// and their phase reports the parse error as an item error.
async fn ensure_bulk_object_access(
    state: &AppState,
    request_context: &RequestContext,
    action: Action,
    resource_type: ResourceType,
    ids: impl Iterator<Item = String>,
) -> Result<(), AppError> {
    for raw in ids {
        let Ok(id) = parse_uuid(&raw, "id") else {
            continue;
        };
        ensure_object_access(
            state,
            request_context,
            action.clone(),
            resource_type.clone(),
            access_control_object_id(&resource_type, id),
        )
        .await?;
    }
    Ok(())
}

/// User authority for a bulk batch, mirroring the single-user routes: object
/// scope for `UPDATE`/`DELETE` of the named accounts, collection scope for
/// `CREATE`, and the identity-administration pair (collection `UPDATE` on USER
/// plus collection `MANAGE_ROLES` on ROLE) for any item that rebinds an
/// authentication identity. Credentials are rejected per item, so a batch cannot
/// provision one.
async fn ensure_bulk_user_access(
    state: &AppState,
    request_context: &RequestContext,
    payload: &BulkRequest<UserInput>,
) -> Result<(), AppError> {
    if payload
        .create
        .as_ref()
        .is_some_and(|items| !items.is_empty())
    {
        ensure_collection_access(state, request_context, Action::Create, ResourceType::User)
            .await?;
        let external_binding = payload.create.iter().flatten().any(|item| {
            !item.auth_source.eq_ignore_ascii_case("local")
                || item
                    .external_id
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty())
        });
        if external_binding {
            ensure_identity_administration(state, request_context).await?;
        }
    }

    if let Some(update) = payload.update.as_ref().filter(|items| !items.is_empty()) {
        let service = state.services.access_control_admin.clone();
        let mut identity_authorized = false;
        for item in update {
            let Ok(user_id) = parse_uuid(&item.id, "id") else {
                continue;
            };
            ensure_object_access(
                state,
                request_context,
                Action::Update,
                ResourceType::User,
                access_control_object_id(&ResourceType::User, user_id),
            )
            .await?;
            let Some(existing) = service.get_user(user_id).await? else {
                continue;
            };
            if identity_binding_changes(&item.data, &existing) && !identity_authorized {
                ensure_identity_administration(state, request_context).await?;
                identity_authorized = true;
            }
        }
    }

    if let Some(delete) = payload.delete.as_ref().filter(|items| !items.is_empty()) {
        ensure_bulk_object_access(
            state,
            request_context,
            Action::Delete,
            ResourceType::User,
            delete.iter().cloned(),
        )
        .await?;
    }

    Ok(())
}

/// Group authority for a bulk batch: object scope for the updates and deletes
/// that name an existing group, collection scope for creates, and collection
/// role administration for every create and update — group membership is
/// resolved from `external_id` at login, so those two phases change who a
/// privileged group admits.
async fn ensure_bulk_group_access(
    state: &AppState,
    request_context: &RequestContext,
    payload: &BulkRequest<GroupInput>,
) -> Result<(), AppError> {
    if payload
        .create
        .as_ref()
        .is_some_and(|items| !items.is_empty())
    {
        ensure_collection_access(state, request_context, Action::Create, ResourceType::Group)
            .await?;
        ensure_collection_access(
            state,
            request_context,
            Action::ManageRoles,
            ResourceType::Role,
        )
        .await?;
    }
    if let Some(update) = payload.update.as_ref().filter(|items| !items.is_empty()) {
        ensure_bulk_object_access(
            state,
            request_context,
            Action::Update,
            ResourceType::Group,
            update.iter().map(|item| item.id.clone()),
        )
        .await?;
        ensure_collection_access(
            state,
            request_context,
            Action::ManageRoles,
            ResourceType::Role,
        )
        .await?;
    }
    if let Some(delete) = payload.delete.as_ref().filter(|items| !items.is_empty()) {
        ensure_bulk_object_access(
            state,
            request_context,
            Action::Delete,
            ResourceType::Group,
            delete.iter().cloned(),
        )
        .await?;
    }
    Ok(())
}

/// Policy authority for a bulk batch: every phase is collection-wide, because a
/// policy write rewrites grants regardless of which policy a section names. A
/// grant scoped to one policy would otherwise widen it through the bulk route
/// that the single-policy route refuses.
async fn ensure_bulk_policy_access(
    state: &AppState,
    request_context: &RequestContext,
    payload: &BulkRequest<PolicyInput>,
) -> Result<(), AppError> {
    let touched = |items: usize| items > 0;
    let creates = payload.create.as_ref().map_or(0, |items| items.len());
    let updates = payload.update.as_ref().map_or(0, |items| items.len());
    let deletes = payload.delete.as_ref().map_or(0, |items| items.len());
    if touched(creates) || touched(updates) || touched(deletes) {
        ensure_collection_access(
            state,
            request_context,
            Action::ManagePolicies,
            ResourceType::Policy,
        )
        .await?;
    }
    Ok(())
}

/// Role authority for a bulk batch: collection scope for creates (the ids are
/// server-generated) and object scope for the updates and deletes that name an
/// existing role.
async fn ensure_bulk_role_access(
    state: &AppState,
    request_context: &RequestContext,
    payload: &BulkRequest<RoleInput>,
) -> Result<(), AppError> {
    let action = Action::ManageRoles;
    let resource_type = ResourceType::Role;
    if payload
        .create
        .as_ref()
        .is_some_and(|items| !items.is_empty())
    {
        ensure_collection_access(
            state,
            request_context,
            action.clone(),
            resource_type.clone(),
        )
        .await?;
    }
    if let Some(update) = payload.update.as_ref().filter(|items| !items.is_empty()) {
        ensure_bulk_object_access(
            state,
            request_context,
            action.clone(),
            resource_type.clone(),
            update.iter().map(|item| item.id.clone()),
        )
        .await?;
    }
    if let Some(delete) = payload.delete.as_ref().filter(|items| !items.is_empty()) {
        ensure_bulk_object_access(
            state,
            request_context,
            action,
            resource_type,
            delete.iter().cloned(),
        )
        .await?;
    }
    Ok(())
}

/// Empty batch accumulator; the concrete response element type is fixed by the
/// caller's annotation.
fn empty_bulk_response<R>() -> BulkResponse<R> {
    BulkResponse {
        created: Vec::new(),
        updated: Vec::new(),
        deleted: Vec::new(),
        errors: Vec::new(),
    }
}

/// Record one rejected item without aborting the rest of the batch.
fn push_bulk_error(errors: &mut Vec<BulkError>, id: Option<String>, error: impl ToString) {
    errors.push(BulkError {
        id,
        error: error.to_string(),
    });
}

/// Resolve one bulk item id, recording a parse error and returning `None` so the
/// caller can skip the item.
fn resolve_bulk_id(raw: &str, errors: &mut Vec<BulkError>) -> Option<Uuid> {
    match parse_uuid(raw, "id") {
        Ok(id) => Some(id),
        Err(error) => {
            push_bulk_error(errors, Some(raw.to_string()), error);
            None
        }
    }
}

/// Shared create phase of every bulk route: build the domain entity, persist it,
/// then record either the mapped response or the item error.
async fn apply_bulk_create<T, D, R, Build, Create, Fut>(
    items: Vec<T>,
    response: &mut BulkResponse<R>,
    build: Build,
    create: Create,
) where
    T: Send,
    D: Send,
    R: Send + From<D>,
    Build: Fn(T) -> Result<D, AppError> + Send,
    Create: Fn(D) -> Fut + Send,
    Fut: Future<Output = Result<D, AppError>> + Send,
{
    for item in items {
        let domain = match build(item) {
            Ok(domain) => domain,
            Err(error) => {
                push_bulk_error(&mut response.errors, None, error);
                continue;
            }
        };
        match create(domain).await {
            Ok(domain) => response.created.push(R::from(domain)),
            Err(error) => push_bulk_error(&mut response.errors, None, error),
        }
    }
}

/// Shared update phase of every bulk route: resolve the target id, rebuild the
/// domain entity with that id, persist it and record the outcome per item.
async fn apply_bulk_update<T, D, R, Build, Update, Fut>(
    items: Vec<BulkUpdate<T>>,
    response: &mut BulkResponse<R>,
    build: Build,
    update: Update,
) where
    T: Send,
    D: Send,
    R: Send + From<D>,
    Build: Fn(T, Uuid) -> Result<D, AppError> + Send,
    Update: Fn(D) -> Fut + Send,
    Fut: Future<Output = Result<D, AppError>> + Send,
{
    for item in items {
        let Some(target_id) = resolve_bulk_id(&item.id, &mut response.errors) else {
            continue;
        };
        let domain = match build(item.data, target_id) {
            Ok(domain) => domain,
            Err(error) => {
                push_bulk_error(&mut response.errors, Some(target_id.to_string()), error);
                continue;
            }
        };
        match update(domain).await {
            Ok(domain) => response.updated.push(R::from(domain)),
            Err(error) => {
                push_bulk_error(&mut response.errors, Some(target_id.to_string()), error);
            }
        }
    }
}

/// Shared delete phase of every bulk route: resolve the target id, delete it and
/// record either the id or a `not_found` / service error per item.
async fn apply_bulk_delete<R, Delete, Fut>(
    items: Vec<String>,
    response: &mut BulkResponse<R>,
    not_found: &str,
    delete: Delete,
) where
    R: Send,
    Delete: Fn(Uuid) -> Fut + Send,
    Fut: Future<Output = Result<bool, AppError>> + Send,
{
    for item in items {
        let Some(target_id) = resolve_bulk_id(&item, &mut response.errors) else {
            continue;
        };
        match delete(target_id).await {
            Ok(true) => response.deleted.push(target_id.to_string()),
            Ok(false) => {
                push_bulk_error(&mut response.errors, Some(target_id.to_string()), not_found);
            }
            Err(error) => {
                push_bulk_error(&mut response.errors, Some(target_id.to_string()), error);
            }
        }
    }
}

/// Apply a bulk create/update/delete operation to users.
#[utoipa::path(
    post,
    path = "/api/v1/admin/access-control/users/bulk",
    tag = "access-control",
    request_body = BulkRequest<UserInput>,
    responses(
        (status = 200, description = "Bulk user result", body = BulkResponse<UserResponse>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_users(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<BulkRequest<UserInput>>,
) -> Response {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = payload.validate() {
        return handle_app_error(error);
    }
    if let Err(error) = ensure_bulk_user_access(&state, &request_context, &payload).await {
        return handle_app_error(error);
    }

    let service = state.services.access_control_admin.clone();
    let mut response: BulkResponse<UserResponse> = empty_bulk_response();

    if let Some(create) = payload.create {
        apply_bulk_create(
            create,
            &mut response,
            |item: UserInput| -> Result<DomainUser, AppError> {
                if item.credential.is_some() {
                    return Err(AppError::Validation(
                        CREDENTIAL_NOT_SUPPORTED_IN_BULK.to_string(),
                    ));
                }
                build_user(&item, Uuid::now_v7())
            },
            |user: DomainUser| {
                let service = service.clone();
                async move { service.create_user(user).await }
            },
        )
        .await;
    }

    if let Some(update) = payload.update {
        apply_bulk_update(
            update,
            &mut response,
            |data: UserInput, id: Uuid| -> Result<DomainUser, AppError> {
                if data.credential.is_some() {
                    return Err(AppError::Validation(
                        CREDENTIAL_NOT_SUPPORTED_IN_BULK.to_string(),
                    ));
                }
                build_user(&data, id)
            },
            |user: DomainUser| {
                let service = service.clone();
                async move { service.update_user(user).await }
            },
        )
        .await;
    }

    if let Some(delete) = payload.delete {
        apply_bulk_delete(delete, &mut response, "User not found", |id: Uuid| {
            let service = service.clone();
            async move { service.delete_user(id).await }
        })
        .await;
    }

    Json(response).into_response()
}

/// Apply a bulk create/update/delete operation to groups.
#[utoipa::path(
    post,
    path = "/api/v1/admin/access-control/groups/bulk",
    tag = "access-control",
    request_body = BulkRequest<GroupInput>,
    responses(
        (status = 200, description = "Bulk group result", body = BulkResponse<GroupResponse>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_groups(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<BulkRequest<GroupInput>>,
) -> Response {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = payload.validate() {
        return handle_app_error(error);
    }
    if let Err(error) = ensure_bulk_group_access(&state, &request_context, &payload).await {
        return handle_app_error(error);
    }

    let service = state.services.access_control_admin.clone();
    let mut response: BulkResponse<GroupResponse> = empty_bulk_response();

    if let Some(create) = payload.create {
        apply_bulk_create(
            create,
            &mut response,
            |item: GroupInput| -> Result<DomainGroup, AppError> {
                Ok(DomainGroup {
                    id: Uuid::now_v7(),
                    name: item.name,
                    external_id: item.external_id,
                })
            },
            |group: DomainGroup| {
                let service = service.clone();
                async move { service.create_group(group).await }
            },
        )
        .await;
    }

    if let Some(update) = payload.update {
        apply_bulk_update(
            update,
            &mut response,
            |data: GroupInput, id: Uuid| -> Result<DomainGroup, AppError> {
                Ok(DomainGroup {
                    id,
                    name: data.name,
                    external_id: data.external_id,
                })
            },
            |group: DomainGroup| {
                let service = service.clone();
                async move { service.update_group(group).await }
            },
        )
        .await;
    }

    if let Some(delete) = payload.delete {
        apply_bulk_delete(delete, &mut response, "Group not found", |id: Uuid| {
            let service = service.clone();
            async move { service.delete_group(id).await }
        })
        .await;
    }

    Json(response).into_response()
}

/// Apply a bulk create/update/delete operation to roles.
#[utoipa::path(
    post,
    path = "/api/v1/admin/access-control/roles/bulk",
    tag = "access-control",
    request_body = BulkRequest<RoleInput>,
    responses(
        (status = 200, description = "Bulk role result", body = BulkResponse<RoleResponse>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_roles(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<BulkRequest<RoleInput>>,
) -> Response {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = payload.validate() {
        return handle_app_error(error);
    }
    if let Err(error) = ensure_bulk_role_access(&state, &request_context, &payload).await {
        return handle_app_error(error);
    }

    let service = state.services.access_control_admin.clone();
    let mut response: BulkResponse<RoleResponse> = empty_bulk_response();

    if let Some(create) = payload.create {
        apply_bulk_create(
            create,
            &mut response,
            |item: RoleInput| -> Result<DomainRole, AppError> {
                Ok(DomainRole {
                    id: Uuid::now_v7(),
                    name: item.name,
                    description: item.description,
                })
            },
            |role: DomainRole| {
                let service = service.clone();
                async move { service.create_role(role).await }
            },
        )
        .await;
    }

    if let Some(update) = payload.update {
        apply_bulk_update(
            update,
            &mut response,
            |data: RoleInput, id: Uuid| -> Result<DomainRole, AppError> {
                Ok(DomainRole {
                    id,
                    name: data.name,
                    description: data.description,
                })
            },
            |role: DomainRole| {
                let service = service.clone();
                async move { service.update_role(role).await }
            },
        )
        .await;
    }

    if let Some(delete) = payload.delete {
        apply_bulk_delete(delete, &mut response, "Role not found", |id: Uuid| {
            let service = service.clone();
            async move { service.delete_role(id).await }
        })
        .await;
    }

    Json(response).into_response()
}

/// Apply a bulk create/update/delete operation to policies.
#[utoipa::path(
    post,
    path = "/api/v1/admin/access-control/policies/bulk",
    tag = "access-control",
    request_body = BulkRequest<PolicyInput>,
    responses(
        (status = 200, description = "Bulk policy result", body = BulkResponse<PolicyResponse>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_policies(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<BulkRequest<PolicyInput>>,
) -> Response {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = payload.validate() {
        return handle_app_error(error);
    }
    if let Err(error) = ensure_bulk_policy_access(&state, &request_context, &payload).await {
        return handle_app_error(error);
    }

    let service = state.services.access_control_admin.clone();
    let mut response: BulkResponse<PolicyResponse> = empty_bulk_response();

    if let Some(create) = payload.create {
        apply_bulk_create(
            create,
            &mut response,
            |item: PolicyInput| build_policy_from_input(item, Uuid::now_v7()),
            |policy: DomainPolicy| {
                let service = service.clone();
                async move { service.create_policy(policy).await }
            },
        )
        .await;
    }

    if let Some(update) = payload.update {
        apply_bulk_update(
            update,
            &mut response,
            |data: PolicyInput, id: Uuid| build_policy_from_input(data, id),
            |policy: DomainPolicy| {
                let service = service.clone();
                async move { service.update_policy(policy).await }
            },
        )
        .await;
    }

    if let Some(delete) = payload.delete {
        apply_bulk_delete(delete, &mut response, "Policy not found", |id: Uuid| {
            let service = service.clone();
            async move { service.delete_policy(id).await.map(|()| true) }
        })
        .await;
    }

    Json(response).into_response()
}
