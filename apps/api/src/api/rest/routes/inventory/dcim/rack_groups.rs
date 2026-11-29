//! Rack group REST routes — full CRUD + bulk.
//!
//! Handlers never run SQL directly; all persistence goes through
//! `RackGroupRepository` on `AppState`. Reads are scoped by the caller's typed
//! Inventory row predicate and every mutation is decided by the canonical
//! authorizer inside the repository's write transaction.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::connection_target_visibility::{
    InventoryReadVisibility, resolve_typed_inventory_read_decision,
};
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::{build_request_context, project_inventory_delete_error};
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::VisibilityPredicate;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    BulkCreateResult, NewRackGroup, NewRackGroupCandidate, RackGroupRecord, RackGroupRepository,
    UpdateRackGroup,
};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::derive_slug;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::rack_group_repository::{
    RACK_GROUP_COLUMNS, RACK_GROUP_CONTENT_TYPE,
};
use piping_inventory_domain::shared::list_query::SortSpec;
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::{
    InventoryListEnvelope, masked_custom_fields, masked_custom_fields_page, parse_required_string,
    parse_uuid, validate_and_split_custom_fields,
};

#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct RackGroupListQuery {
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RackGroupCreatePayload {
    pub name: String,
    pub slug: Option<String>,
    pub description: Option<String>,
    pub comments: Option<String>,
    pub owner_id: Option<Uuid>,
    #[serde(default)]
    #[schema(schema_with = piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub tags: Vec<String>,
    pub custom_fields: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RackGroupUpdatePayload {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub description: Option<String>,
    pub comments: Option<String>,
    #[serde(
        default,
        deserialize_with = "piping_contracts::nullable_patch::deserialize_nullable_patch"
    )]
    pub owner_id: Option<Option<Uuid>>,
    #[schema(schema_with = piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub tags: Option<Vec<String>>,
    pub custom_fields: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RackGroupBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<RackGroupCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RackGroupResponse {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub name: String,
    pub slug: String,
    pub description: String,
    pub comments: String,
    pub owner_id: Option<Uuid>,
    pub tags: Vec<String>,
    pub custom_fields: serde_json::Value,
    pub created: Option<chrono::DateTime<chrono::Utc>>,
    pub last_updated: Option<chrono::DateTime<chrono::Utc>>,
    pub piping_synced_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkRackGroupResponse {
    pub created: Vec<RackGroupResponse>,
    pub errors: Vec<String>,
}

fn required(value: &str, field: &str) -> Result<String, AppError> {
    let value = parse_required_string(value, field)?;
    if value.chars().count() > 100 {
        return Err(AppError::Validation(format!(
            "{field} must be at most 100 characters"
        )));
    }
    Ok(value)
}

fn slug(value: &str) -> Result<String, AppError> {
    let value = required(value, "slug")?;
    if !value
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err(AppError::Validation(
            "slug must contain only ASCII letters, digits, hyphens or underscores".into(),
        ));
    }
    Ok(value)
}

fn validate_description(value: Option<&str>) -> Result<(), AppError> {
    if value.is_some_and(|value| value.chars().count() > 200) {
        return Err(AppError::Validation(
            "description must be at most 200 characters".into(),
        ));
    }
    Ok(())
}

fn map_record(record: RackGroupRecord) -> RackGroupResponse {
    RackGroupResponse {
        id: record.id,
        external_id: record.external_id,
        name: record.name,
        slug: record.slug,
        description: record.description,
        comments: record.comments,
        owner_id: record.owner_id,
        tags: record.tags,
        custom_fields: record.custom_fields,
        created: record.created,
        last_updated: record.last_updated,
        piping_synced_at: record.piping_synced_at,
    }
}

/// The typed Inventory row scope of one rack-group read. No applicable read
/// grant is refused like the native collections; a hidden row reads as missing.
async fn rack_group_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    match resolve_typed_inventory_read_decision(state, context, RACK_GROUP_CONTENT_TYPE, &[])
        .await?
    {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// Materialize one rack group's custom fields with secrets masked.
async fn mask(state: &AppState, mut group: RackGroupRecord) -> Result<RackGroupRecord, AppError> {
    group.custom_fields = masked_custom_fields(
        state,
        RACK_GROUP_CONTENT_TYPE,
        group.id,
        &group.custom_fields,
    )
    .await?;
    Ok(group)
}

/// Materialize a whole page of rack-group custom fields with secrets masked in
/// one batched pass, never per row.
async fn mask_page(state: &AppState, groups: &mut [RackGroupRecord]) -> Result<(), AppError> {
    if groups.is_empty() {
        return Ok(());
    }
    let entities: Vec<(Uuid, serde_json::Value)> = groups
        .iter()
        .map(|group| (group.id, group.custom_fields.clone()))
        .collect();
    let masked = masked_custom_fields_page(state, RACK_GROUP_CONTENT_TYPE, entities).await?;
    for (group, value) in groups.iter_mut().zip(masked) {
        group.custom_fields = value;
    }
    Ok(())
}

async fn prepare_create(
    state: &AppState,
    payload: RackGroupCreatePayload,
) -> Result<
    (
        NewRackGroup,
        Vec<piping_inventory_domain::custom_fields::SecretWriteIntent>,
    ),
    AppError,
> {
    let name = required(&payload.name, "name")?;
    let slug = slug(&payload.slug.unwrap_or_else(|| derive_slug(&name)))?;
    validate_description(payload.description.as_deref())?;
    let outcome = validate_and_split_custom_fields(
        state,
        RACK_GROUP_CONTENT_TYPE,
        payload.custom_fields,
        true,
    )
    .await?;
    let (custom_fields, intents) = match outcome {
        Some(outcome) => (Some(outcome.custom_field_data), outcome.secret_intents),
        None => (None, Vec::new()),
    };
    Ok((
        NewRackGroup {
            id: Uuid::now_v7(),
            name,
            slug,
            description: payload.description,
            comments: payload.comments,
            owner_id: payload.owner_id,
            tags: payload.tags,
            custom_fields,
        },
        intents,
    ))
}

#[utoipa::path(get, path = "/api/v1/inventory/rack-groups", tag = "inventory", params(RackGroupListQuery), responses((status = 200, description = "Successful response", body = InventoryListEnvelope<RackGroupResponse>), (status = "4XX", description = "Client error", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "5XX", description = "Server error", body = crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn list_rack_groups(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<RackGroupListQuery>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match rack_group_read_visibility(&state, &context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let resolved_limit = clamp_limit(query.limit);
    let resolved_offset = clamp_offset(query.offset);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        RACK_GROUP_COLUMNS,
    ) {
        Ok(sort) => sort,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .rack_groups
        .list(
            query.limit,
            query.offset,
            piping_inventory_domain::shared::list_query::search_pattern(query.search.as_deref()),
            sort,
            visibility.as_ref(),
        )
        .await
    {
        Ok((mut records, total)) => {
            if let Err(error) = mask_page(&state, &mut records).await {
                return handle_app_error(error);
            }
            let items: Vec<RackGroupResponse> = records.into_iter().map(map_record).collect();
            (
                StatusCode::OK,
                Json(InventoryListEnvelope {
                    items,
                    total,
                    limit: resolved_limit,
                    offset: resolved_offset,
                }),
            )
                .into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(get, path = "/api/v1/inventory/rack-groups/{id}", tag = "inventory", params(("id" = String, Path)), responses((status = 200, description = "Successful response", body = RackGroupResponse), (status = 404, description = "Resource not found", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "4XX", description = "Client error", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "5XX", description = "Server error", body = crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn get_rack_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, auth_context, &headers);
    let visibility = match rack_group_read_visibility(&state, &context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(id) => id,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .rack_groups
        .get_by_id(id, visibility.as_ref())
        .await
    {
        Ok(Some(record)) => match mask(&state, record).await {
            Ok(record) => (StatusCode::OK, Json(map_record(record))).into_response(),
            Err(error) => handle_app_error(error),
        },
        Ok(None) => handle_app_error(AppError::NotFound("Rack group not found".into())),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(post, path = "/api/v1/inventory/rack-groups", tag = "inventory", request_body = RackGroupCreatePayload, responses((status = 201, description = "Resource created", body = RackGroupResponse), (status = "4XX", description = "Client error", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "5XX", description = "Server error", body = crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn create_rack_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<RackGroupCreatePayload>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, Some(auth_context), &headers);
    let (item, intents) = match prepare_create(&state, payload).await {
        Ok(item) => item,
        Err(error) => return handle_app_error(error),
    };
    let inputs = match state
        .services
        .custom_field_values
        .prepare_secret_intents(item.id, intents)
    {
        Ok(inputs) => inputs,
        Err(error) => return handle_app_error(error),
    };
    let mut access =
        crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(&state, &context);
    match state
        .repositories
        .rack_groups
        .create(&item, inputs, &mut access)
        .await
    {
        Ok(record) => match mask(&state, record).await {
            Ok(record) => (StatusCode::CREATED, Json(map_record(record))).into_response(),
            Err(error) => handle_app_error(error),
        },
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(put, path = "/api/v1/inventory/rack-groups/{id}", tag = "inventory", params(("id" = String, Path)), request_body = RackGroupUpdatePayload, responses((status = 200, description = "Successful response", body = RackGroupResponse), (status = 404, description = "Resource not found", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "4XX", description = "Client error", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "5XX", description = "Server error", body = crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn update_rack_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<RackGroupUpdatePayload>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, Some(auth_context), &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(id) => id,
        Err(error) => return handle_app_error(error),
    };
    let name = match payload
        .name
        .as_deref()
        .map(|value| required(value, "name"))
        .transpose()
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let slug = match payload.slug.as_deref().map(slug).transpose() {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = validate_description(payload.description.as_deref()) {
        return handle_app_error(error);
    }
    // An omitted payload field leaves the stored column untouched; an explicit
    // custom-field payload is the validated key-level delta the repository
    // merges into the locked stored object.
    let outcome = match validate_and_split_custom_fields(
        &state,
        RACK_GROUP_CONTENT_TYPE,
        payload.custom_fields,
        false,
    )
    .await
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let (custom_fields, intents) = match outcome {
        Some(outcome) => (Some(outcome.custom_field_data), outcome.secret_intents),
        None => (None, Vec::new()),
    };
    let changes = UpdateRackGroup {
        name,
        slug,
        description: payload.description,
        comments: payload.comments,
        owner_id: payload.owner_id,
        tags: payload.tags,
        custom_fields,
    };
    let inputs = match state
        .services
        .custom_field_values
        .prepare_secret_intents(id, intents)
    {
        Ok(inputs) => inputs,
        Err(error) => return handle_app_error(error),
    };
    let mut access =
        crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(&state, &context);
    match state
        .repositories
        .rack_groups
        .update(id, &changes, inputs, &mut access)
        .await
    {
        Ok(Some(record)) => match mask(&state, record).await {
            Ok(record) => (StatusCode::OK, Json(map_record(record))).into_response(),
            Err(error) => handle_app_error(error),
        },
        Ok(None) => handle_app_error(AppError::NotFound("Rack group not found".into())),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(delete, path = "/api/v1/inventory/rack-groups/{id}", tag = "inventory", params(("id" = String, Path)), responses((status = 204, description = "Rack group deleted"), (status = "4XX", description = "Client error", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "5XX", description = "Server error", body = crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn delete_rack_group(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, Some(auth_context), &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(id) => id,
        Err(error) => return handle_app_error(error),
    };
    let mut access =
        crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(&state, &context);
    match state.repositories.rack_groups.delete(id, &mut access).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &context, error).await)
        }
    }
}

#[utoipa::path(post, path = "/api/v1/inventory/rack-groups/bulk", tag = "inventory", request_body = RackGroupBulkCreatePayload, responses((status = 200, description = "Successful response", body = BulkRackGroupResponse), (status = "4XX", description = "Client error", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "5XX", description = "Server error", body = crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn bulk_create_rack_groups(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<RackGroupBulkCreatePayload>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, Some(auth_context), &headers);
    // The whole request is parsed and validated before the batch transaction
    // starts: a malformed item is a request error, not a partial result.
    let mut candidates = Vec::with_capacity(payload.items.len());
    for payload in payload.items {
        let (group, intents) = match prepare_create(&state, payload).await {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
        let secret_intents = match state
            .services
            .custom_field_values
            .prepare_secret_intents(group.id, intents)
        {
            Ok(inputs) => inputs,
            Err(error) => return handle_app_error(error),
        };
        candidates.push(NewRackGroupCandidate {
            group,
            secret_intents,
        });
    }
    let mut access =
        crate::api::rest::routes::inventory::mutation_access::MutationAccess::new(&state, &context);
    let result = match state
        .repositories
        .rack_groups
        .bulk_create(&candidates, &mut access)
        .await
    {
        Ok(result) => result,
        Err(error) => return handle_app_error(error),
    };
    let BulkCreateResult {
        mut created,
        errors,
    } = result;
    if let Err(error) = mask_page(&state, &mut created).await {
        return handle_app_error(error);
    }
    (
        StatusCode::OK,
        Json(BulkRackGroupResponse {
            created: created.into_iter().map(map_record).collect(),
            errors,
        }),
    )
        .into_response()
}
