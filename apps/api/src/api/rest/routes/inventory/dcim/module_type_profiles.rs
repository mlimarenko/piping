use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};

use crate::api::connection_target_visibility::{
    InventoryReadPolicyContext, InventoryReadVisibility, resolve_inventory_read_context,
};
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::{build_request_context, project_inventory_delete_error};
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::VisibilityPredicate;
use piping_inventory_domain::inventory::domain::dcim::module_type_profile::ModuleTypeProfile;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::module_type_profile_repository::MODULE_TYPE_PROFILE_COLUMNS;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::module_type_profile_repository::MODULE_TYPE_PROFILE_CONTENT_TYPE;
use piping_inventory_domain::shared::list_query::{SortSpec, search_pattern};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::errors::AppError;

use super::super::{InventoryListEnvelope, parse_uuid, masked_custom_fields, masked_custom_fields_page, validate_and_split_custom_fields};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::module_type_profile_repository::ModuleTypeProfileChanges;
use uuid::Uuid;

const CONTENT_TYPE: &str = MODULE_TYPE_PROFILE_CONTENT_TYPE;

/// The typed Inventory row scope of one module type profile read. The class is
/// coarse, so only the identity and the `dcim.moduletypeprofile` discriminator
/// are representable.
fn module_type_profile_read_predicate(
    policy_context: &InventoryReadPolicyContext,
) -> Result<VisibilityPredicate, AppError> {
    match policy_context.compile(CONTENT_TYPE, &[])? {
        InventoryReadVisibility::Filtered(predicate) => Ok(predicate),
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
    }
}

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModuleTypeProfileCreatePayload {
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(schema_with = piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub tags: Option<Vec<String>>,
    #[schema(min_length = 1, max_length = 100)]
    pub name: String,
    #[serde(default)]
    #[schema(max_length = 200)]
    pub description: String,
    #[serde(default)]
    pub comments: String,
    pub schema: Option<serde_json::Value>,
    pub owner_id: Option<Uuid>,
    pub custom_fields: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Default, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ModuleTypeProfilePatchPayload {
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(schema_with = piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub tags: Option<Vec<String>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false, min_length = 1, max_length = 100)]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false, max_length = 200)]
    pub description: Option<String>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false)]
    pub comments: Option<String>,
    #[serde(
        default,
        deserialize_with = "piping_contracts::nullable_patch::deserialize_nullable_patch"
    )]
    pub schema: Option<Option<serde_json::Value>>,
    #[serde(
        default,
        deserialize_with = "piping_contracts::nullable_patch::deserialize_nullable_patch"
    )]
    pub owner_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false)]
    pub custom_fields: Option<serde_json::Map<String, serde_json::Value>>,
}

fn validate_profile(changes: &ModuleTypeProfileChanges) -> Result<(), AppError> {
    if let Some(name) = &changes.name {
        if name.trim().is_empty() || name.chars().count() > 100 {
            return Err(AppError::Validation(
                "name must contain 1 to 100 characters".into(),
            ));
        }
    }
    if changes
        .description
        .as_ref()
        .is_some_and(|v| v.chars().count() > 200)
    {
        return Err(AppError::Validation(
            "description must be at most 200 characters".into(),
        ));
    }
    if let Some(Some(schema)) = &changes.schema {
        piping_inventory_domain::inventory::domain::dcim::module_type_profile::profile_validator(
            schema,
        )?;
    }
    Ok(())
}

async fn mask_profile(
    state: &AppState,
    mut item: ModuleTypeProfile,
) -> Result<ModuleTypeProfile, AppError> {
    item.custom_fields =
        masked_custom_fields(state, CONTENT_TYPE, item.id, &item.custom_fields).await?;
    Ok(item)
}

#[derive(Debug, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ModuleTypeProfileListQuery {
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub owner_id: Option<String>,
}

/// List module type profiles.
#[utoipa::path(
    get, path = "/api/v1/inventory/module-type-profiles", tag = "inventory",
    params(ModuleTypeProfileListQuery),
    responses(
        (status = 200, description = "Module type profiles", body = InventoryListEnvelope<ModuleTypeProfile>),
        (status = "4XX", description = "Request rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_module_type_profiles(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<ModuleTypeProfileListQuery>,
) -> impl IntoResponse {
    let context = build_request_context(&request_id, auth_context, &headers);
    let read_context = match resolve_inventory_read_context(&state, &context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = match module_type_profile_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        MODULE_TYPE_PROFILE_COLUMNS,
    ) {
        Ok(sort) => sort,
        Err(error) => return handle_app_error(error),
    };
    let owner_ids = match piping_inventory_domain::shared::list_query::parse_csv_uuids(
        query.owner_id.as_deref(),
        "owner_id",
    ) {
        Ok(ids) => ids,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .module_type_profiles
        .list_paginated(
            search_pattern(query.search.as_deref()),
            query.limit,
            query.offset,
            sort,
            &owner_ids,
            &visibility,
        )
        .await
    {
        Ok((mut items, total)) => {
            let inputs = items
                .iter()
                .map(|item| (item.id, item.custom_fields.clone()))
                .collect();
            let masked = match masked_custom_fields_page(&state, CONTENT_TYPE, inputs).await {
                Ok(values) => values,
                Err(error) => return handle_app_error(error),
            };
            for (item, fields) in items.iter_mut().zip(masked) {
                item.custom_fields = fields;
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

/// Get a module type profile.
#[utoipa::path(
    get, path = "/api/v1/inventory/module-type-profiles/{id}", tag = "inventory",
    params(("id" = String, Path, description = "Module type profile id")),
    responses(
        (status = 200, description = "Module type profile", body = ModuleTypeProfile),
        (status = 404, description = "Profile not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Request rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_module_type_profile(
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
    let visibility = match module_type_profile_read_predicate(&read_context) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let id = match parse_uuid(&id, "module_type_profile_id") {
        Ok(id) => id,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .module_type_profiles
        .get_visible_by_id(id, &visibility)
        .await
    {
        Ok(Some(profile)) => match mask_profile(&state, profile).await {
            Ok(item) => Json(item).into_response(),
            Err(error) => handle_app_error(error),
        },
        Ok(None) => handle_app_error(AppError::NotFound("Module type profile not found".into())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a module type attribute profile.
#[utoipa::path(post, path="/api/v1/inventory/module-type-profiles", tag="inventory", request_body=ModuleTypeProfileCreatePayload, responses((status=201, description="Created", body=ModuleTypeProfile), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn create_module_type_profile(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ModuleTypeProfileCreatePayload>,
) -> impl IntoResponse {
    let ctx = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let changes = ModuleTypeProfileChanges {
            name: Some(payload.name.clone()),
            description: Some(payload.description.clone()),
            schema: Some(payload.schema.clone()),
            ..Default::default()
        };
        validate_profile(&changes)?;
        let outcome = validate_and_split_custom_fields(
            &state,
            CONTENT_TYPE,
            payload.custom_fields.map(serde_json::Value::Object),
            true,
        )
        .await?;
        let mut item = ModuleTypeProfile {
            id: Uuid::now_v7(),
            name: payload.name,
            description: payload.description,
            comments: payload.comments,
            schema: payload.schema,
            owner_id: payload.owner_id,
            custom_fields: serde_json::json!({}),
            tags: payload.tags.unwrap_or_default(),
            created: None,
            last_updated: None,
        };
        let intents = if let Some(outcome) = outcome {
            item.custom_fields = outcome.custom_field_data;
            outcome.secret_intents
        } else {
            Vec::new()
        };
        let inputs = state
            .services
            .custom_field_values
            .prepare_secret_intents(item.id, intents)?;
        let item = state
            .repositories
            .module_type_profiles
            .create_with_secret_intents(&item, inputs, &mut MutationAccess::new(&state, &ctx))
            .await?;
        mask_profile(&state, item).await
    }
    .await;
    match result {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Partially update a module type attribute profile; null clears nullable fields.
#[utoipa::path(patch, path="/api/v1/inventory/module-type-profiles/{id}", tag="inventory", params(("id"=Uuid, Path)), request_body=ModuleTypeProfilePatchPayload, responses((status=200, description="Updated", body=ModuleTypeProfile), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn patch_module_type_profile(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<ModuleTypeProfilePatchPayload>,
) -> impl IntoResponse {
    let ctx = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let id = parse_uuid(&id, "module_type_profile_id")?;
        let mut changes = ModuleTypeProfileChanges {
            name: payload.name,
            description: payload.description,
            comments: payload.comments,
            schema: payload.schema,
            owner_id: payload.owner_id,
            custom_fields: payload.custom_fields.map(serde_json::Value::Object),
            tags: payload.tags,
        };
        validate_profile(&changes)?;
        let outcome = validate_and_split_custom_fields(
            &state,
            CONTENT_TYPE,
            changes.custom_fields.take(),
            false,
        )
        .await?;
        let intents = if let Some(outcome) = outcome {
            changes.custom_fields = Some(outcome.custom_field_data);
            outcome.secret_intents
        } else {
            Vec::new()
        };
        let inputs = state
            .services
            .custom_field_values
            .prepare_secret_intents(id, intents)?;
        let item = state
            .repositories
            .module_type_profiles
            .update_with_secret_intents(
                id,
                &changes,
                inputs,
                &mut MutationAccess::new(&state, &ctx),
            )
            .await?
            .ok_or_else(|| AppError::NotFound("Module type profile not found".into()))?;
        mask_profile(&state, item).await
    }
    .await;
    match result {
        Ok(item) => Json(item).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Delete an unreferenced module type attribute profile.
#[utoipa::path(delete, path="/api/v1/inventory/module-type-profiles/{id}", tag="inventory", params(("id"=Uuid, Path)), responses((status=204, description="Deleted"), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn delete_module_type_profile(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let ctx = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let id = parse_uuid(&id, "module_type_profile_id")?;
        state
            .repositories
            .module_type_profiles
            .delete(id, &mut MutationAccess::new(&state, &ctx))
            .await
    }
    .await;
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => handle_app_error(project_inventory_delete_error(&state, &ctx, error).await),
    }
}
