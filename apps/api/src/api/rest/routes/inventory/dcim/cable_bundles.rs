//! Cable bundle REST handlers. Persistence belongs to the cable bundle repository.
//!
//! Every request resolves its typed Inventory read context once and hands the
//! compiled row predicate to the repository; writes pass the canonical
//! `MutationAccess` decision, which the repository evaluates on its own
//! transaction.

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
use crate::api::middleware::{auth::AuthContext, error::handle_app_error, request_id::RequestId};
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::VisibilityPredicate;
use piping_inventory_domain::inventory::infrastructure::persistence::{NewCableBundle, UpdateCableBundle, CableBundleRecord, CableBundleRepository};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::cable_bundle_repository::{CABLE_BUNDLE_COLUMNS, CABLE_BUNDLE_CONTENT_TYPE};
use piping_inventory_domain::shared::{list_query::SortSpec, pagination::{clamp_limit, clamp_offset}};
use piping_inventory_domain::errors::AppError;
use super::super::{InventoryListEnvelope, parse_required_string, parse_uuid, validate_and_split_custom_fields, masked_custom_fields};

#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct CableBundleListQuery {
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CableBundleCreatePayload {
    pub name: String,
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
pub struct CableBundleUpdatePayload {
    pub name: Option<String>,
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
pub struct CableBundleBulkCreatePayload {
    #[serde(deserialize_with = "crate::api::rest::routes::validation::deserialize_bulk_items")]
    #[schema(min_items = 1)]
    pub items: Vec<CableBundleCreatePayload>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CableBundleResponse {
    pub id: Uuid,
    pub external_id: Option<i64>,
    pub name: String,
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
pub struct BulkCableBundleResponse {
    pub created: Vec<CableBundleResponse>,
    pub errors: Vec<String>,
}

/// The typed Inventory row predicate of one bundle read. The class is a
/// registered coarse public type, so it declares no attribute keys.
fn read_predicate(
    policy_context: &InventoryReadPolicyContext,
) -> Result<VisibilityPredicate, AppError> {
    match policy_context.compile(CABLE_BUNDLE_CONTENT_TYPE, &[])? {
        InventoryReadVisibility::Filtered(predicate) => Ok(predicate),
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
    }
}

fn name(value: &str) -> Result<String, AppError> {
    let value = parse_required_string(value, "name")?;
    if value.chars().count() > 100 {
        return Err(AppError::Validation(
            "name must be at most 100 characters".into(),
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

async fn response(
    state: &AppState,
    record: CableBundleRecord,
) -> Result<CableBundleResponse, AppError> {
    let custom_fields = masked_custom_fields(
        state,
        CABLE_BUNDLE_CONTENT_TYPE,
        record.id,
        &record.custom_fields,
    )
    .await?;
    Ok(CableBundleResponse {
        id: record.id,
        external_id: record.external_id,
        name: record.name,
        description: record.description,
        comments: record.comments,
        owner_id: record.owner_id,
        tags: record.tags,
        custom_fields,
        created: record.created,
        last_updated: record.last_updated,
        piping_synced_at: record.piping_synced_at,
    })
}

async fn prepare_create(
    state: &AppState,
    payload: CableBundleCreatePayload,
) -> Result<
    (
        NewCableBundle,
        Vec<piping_inventory_domain::custom_fields::SecretWriteIntent>,
    ),
    AppError,
> {
    let name = name(&payload.name)?;
    validate_description(payload.description.as_deref())?;
    let outcome = validate_and_split_custom_fields(
        state,
        CABLE_BUNDLE_CONTENT_TYPE,
        payload.custom_fields,
        true,
    )
    .await?;
    let (custom_fields, intents) = match outcome {
        Some(outcome) => (Some(outcome.custom_field_data), outcome.secret_intents),
        None => (None, Vec::new()),
    };
    Ok((
        NewCableBundle {
            id: Uuid::now_v7(),
            name,
            description: payload.description,
            comments: payload.comments,
            owner_id: payload.owner_id,
            tags: payload.tags,
            custom_fields,
        },
        intents,
    ))
}

#[utoipa::path(get, path = "/api/v1/inventory/cable-bundles", tag = "inventory", params(CableBundleListQuery), responses((status = 200, description = "Successful response", body = InventoryListEnvelope<CableBundleResponse>), (status = "4XX", description = "Client error", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "5XX", description = "Server error", body = crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn list_cable_bundles(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<CableBundleListQuery>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, auth_context, &headers);
    let read_context = match resolve_inventory_read_context(&state, &context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = match read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        CABLE_BUNDLE_COLUMNS,
    ) {
        Ok(sort) => sort,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .cable_bundles
        .list(
            query.limit,
            query.offset,
            piping_inventory_domain::shared::list_query::search_pattern(query.search.as_deref()),
            sort,
            &visibility,
        )
        .await
    {
        Ok((records, total)) => {
            let mut items = Vec::with_capacity(records.len());
            for record in records {
                match response(&state, record).await {
                    Ok(item) => items.push(item),
                    Err(error) => return handle_app_error(error),
                }
            }
            (
                StatusCode::OK,
                Json(InventoryListEnvelope {
                    items,
                    total,
                    limit: clamp_limit(query.limit),
                    offset: clamp_offset(query.offset),
                }),
            )
                .into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(get, path = "/api/v1/inventory/cable-bundles/{id}", tag = "inventory", params(("id" = String, Path)), responses((status = 200, description = "Successful response", body = CableBundleResponse), (status = 404, description = "Resource not found", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "4XX", description = "Client error", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "5XX", description = "Server error", body = crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn get_cable_bundle(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, auth_context, &headers);
    let read_context = match resolve_inventory_read_context(&state, &context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = match read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "id") {
        Ok(id) => id,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .cable_bundles
        .get_by_id(id, &visibility)
        .await
    {
        Ok(Some(record)) => match response(&state, record).await {
            Ok(item) => (StatusCode::OK, Json(item)).into_response(),
            Err(error) => handle_app_error(error),
        },
        Ok(None) => handle_app_error(AppError::NotFound("Cable bundle not found".into())),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(post, path = "/api/v1/inventory/cable-bundles", tag = "inventory", request_body = CableBundleCreatePayload, responses((status = 201, description = "Resource created", body = CableBundleResponse), (status = "4XX", description = "Client error", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "5XX", description = "Server error", body = crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn create_cable_bundle(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CableBundleCreatePayload>,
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
    match state
        .repositories
        .cable_bundles
        .create(&item, inputs, &mut MutationAccess::new(&state, &context))
        .await
    {
        Ok(record) => match response(&state, record).await {
            Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
            Err(error) => handle_app_error(error),
        },
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(put, path = "/api/v1/inventory/cable-bundles/{id}", tag = "inventory", params(("id" = String, Path)), request_body = CableBundleUpdatePayload, responses((status = 200, description = "Successful response", body = CableBundleResponse), (status = 404, description = "Resource not found", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "4XX", description = "Client error", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "5XX", description = "Server error", body = crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn update_cable_bundle(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<CableBundleUpdatePayload>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, Some(auth_context), &headers);
    let id = match parse_uuid(&id, "id") {
        Ok(id) => id,
        Err(error) => return handle_app_error(error),
    };
    let name = match payload.name.as_deref().map(name).transpose() {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = validate_description(payload.description.as_deref()) {
        return handle_app_error(error);
    }
    let outcome = match validate_and_split_custom_fields(
        &state,
        CABLE_BUNDLE_CONTENT_TYPE,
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
    let changes = UpdateCableBundle {
        name,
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
    match state
        .repositories
        .cable_bundles
        .update(
            id,
            &changes,
            inputs,
            &mut MutationAccess::new(&state, &context),
        )
        .await
    {
        Ok(Some(record)) => match response(&state, record).await {
            Ok(item) => (StatusCode::OK, Json(item)).into_response(),
            Err(error) => handle_app_error(error),
        },
        Ok(None) => handle_app_error(AppError::NotFound("Cable bundle not found".into())),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(delete, path = "/api/v1/inventory/cable-bundles/{id}", tag = "inventory", params(("id" = String, Path)), responses((status = 204, description = "Cable bundle deleted"), (status = "4XX", description = "Client error", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "5XX", description = "Server error", body = crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn delete_cable_bundle(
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
    match state
        .repositories
        .cable_bundles
        .delete(id, &mut MutationAccess::new(&state, &context))
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(post, path = "/api/v1/inventory/cable-bundles/bulk", tag = "inventory", request_body = CableBundleBulkCreatePayload, responses((status = 200, description = "Successful response", body = BulkCableBundleResponse), (status = "4XX", description = "Client error", body = crate::api::rest::error_mapping::ApiErrorResponse), (status = "5XX", description = "Server error", body = crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn bulk_create_cable_bundles(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CableBundleBulkCreatePayload>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, Some(auth_context), &headers);
    let mut items = Vec::with_capacity(payload.items.len());
    let mut intents = std::collections::HashMap::new();
    for payload in payload.items {
        match prepare_create(&state, payload).await {
            Ok((item, item_intents)) => {
                let inputs = match state
                    .services
                    .custom_field_values
                    .prepare_secret_intents(item.id, item_intents)
                {
                    Ok(inputs) => inputs,
                    Err(error) => return handle_app_error(error),
                };
                intents.insert(item.id, inputs);
                items.push(item);
            }
            Err(error) => return handle_app_error(error),
        }
    }
    match state
        .repositories
        .cable_bundles
        .bulk_create(&items, intents, &mut MutationAccess::new(&state, &context))
        .await
    {
        Ok(result) => {
            let mut created = Vec::with_capacity(result.created.len());
            for record in result.created {
                match response(&state, record).await {
                    Ok(item) => created.push(item),
                    Err(error) => return handle_app_error(error),
                }
            }
            (
                StatusCode::OK,
                Json(BulkCableBundleResponse {
                    created,
                    errors: result.errors,
                }),
            )
                .into_response()
        }
        Err(error) => handle_app_error(error),
    }
}
