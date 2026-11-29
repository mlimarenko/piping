use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use uuid::Uuid;

use crate::api::connection_target_visibility::{
    InventoryReadVisibility, resolve_inventory_read_context,
};
use crate::api::middleware::{auth::AuthContext, error::handle_app_error, request_id::RequestId};
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Facet, VisibilityPredicate};
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::domain::ipam::vlan_translation_policy::{CONTENT_TYPE, VlanTranslationPolicy};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::ipam::vlan_translation_repository::{VLAN_TRANSLATION_POLICY_COLUMNS, VlanTranslationPolicyChanges, VlanTranslationPolicyFilter};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_strings, search_pattern};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;
use super::super::{InventoryListEnvelope, masked_custom_fields, masked_custom_fields_page, parse_uuid, validate_and_split_custom_fields};

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VlanTranslationPolicyCreatePayload {
    #[schema(min_length = 1, max_length = 100)]
    pub name: String,
    #[serde(default)]
    #[schema(max_length = 200)]
    pub description: String,
    #[serde(default)]
    pub comments: String,
    pub owner_id: Option<Uuid>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(schema_with = piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub tags: Option<Vec<String>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false)]
    pub custom_fields: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Default, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VlanTranslationPolicyPatchPayload {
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
    pub owner_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(schema_with = piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub tags: Option<Vec<String>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false)]
    pub custom_fields: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct VlanTranslationPolicyListQuery {
    pub search: Option<String>,
    pub name: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    /// Supported keys: name, description, created, last_updated.
    pub sort: Option<String>,
    pub order: Option<String>,
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `ipam.vlantranslationpolicy`
/// derives a coarse public policy row and declares no attribute keys today;
/// deriving keeps a future typed key from being silently dropped.
fn declared_policy_facets() -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(CONTENT_TYPE)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// The typed `Read × Inventory` row predicate of one policy request. No
/// applicable read grant is refused like the native collections; a hidden row
/// reads as missing. The predicate is passed to the page, its total, the empty
/// page and the detail read alike.
async fn policy_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let policy_context = resolve_inventory_read_context(state, context).await?;
    match policy_context.compile(CONTENT_TYPE, &declared_policy_facets())? {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

async fn mask(
    state: &AppState,
    mut item: VlanTranslationPolicy,
) -> Result<VlanTranslationPolicy, AppError> {
    item.custom_fields =
        masked_custom_fields(state, CONTENT_TYPE, item.id, &item.custom_fields).await?;
    Ok(item)
}

#[utoipa::path(get, path="/api/v1/inventory/vlan-translation-policies", tag="inventory", params(VlanTranslationPolicyListQuery), responses((status=200, description="Policies", body=InventoryListEnvelope<VlanTranslationPolicy>), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn list_vlan_translation_policies(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    auth: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<VlanTranslationPolicyListQuery>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, auth, &headers);
    let result = async {
        let visibility = policy_read_visibility(&state, &context).await?;
        let filter = VlanTranslationPolicyFilter {
            search: search_pattern(query.search.as_deref()),
            name: parse_csv_strings(query.name.as_deref()),
            sort: SortSpec::parse_columns(
                query.sort.as_deref(),
                query.order.as_deref(),
                VLAN_TRANSLATION_POLICY_COLUMNS,
            )?,
        };
        let (mut items, total) = state
            .repositories
            .vlan_translation_policies
            .list_paginated(query.limit, query.offset, filter, visibility.as_ref())
            .await?;
        let fields = masked_custom_fields_page(
            &state,
            CONTENT_TYPE,
            items
                .iter()
                .map(|item| (item.id, item.custom_fields.clone()))
                .collect(),
        )
        .await?;
        for (item, fields) in items.iter_mut().zip(fields) {
            item.custom_fields = fields;
        }
        Ok::<_, AppError>(InventoryListEnvelope {
            items,
            total,
            limit: clamp_limit(query.limit),
            offset: clamp_offset(query.offset),
        })
    }
    .await;
    match result {
        Ok(page) => Json(page).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(get, path="/api/v1/inventory/vlan-translation-policies/{id}", tag="inventory", params(("id"=Uuid, Path)), responses((status=200, description="Policy", body=VlanTranslationPolicy), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn get_vlan_translation_policy(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    auth: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, auth, &headers);
    let result = async {
        let id = parse_uuid(&id, "vlan_translation_policy_id")?;
        let visibility = policy_read_visibility(&state, &context).await?;
        let item = state
            .repositories
            .vlan_translation_policies
            .get_by_id(id, visibility.as_ref())
            .await?
            .ok_or_else(|| AppError::NotFound("VLAN translation policy not found".into()))?;
        mask(&state, item).await
    }
    .await;
    match result {
        Ok(item) => Json(item).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(post, path="/api/v1/inventory/vlan-translation-policies", tag="inventory", request_body=VlanTranslationPolicyCreatePayload, responses((status=201, description="Created", body=VlanTranslationPolicy), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn create_vlan_translation_policy(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<VlanTranslationPolicyCreatePayload>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        // The canonical writer decides Create on the candidate row and on the
        // owner reference inside its transaction; no route preflight stands in.
        let mut item = VlanTranslationPolicy {
            id: Uuid::now_v7(),
            name: payload.name,
            description: payload.description,
            comments: payload.comments,
            owner_id: payload.owner_id,
            tags: payload.tags.unwrap_or_default(),
            custom_fields: serde_json::json!({}),
            ..Default::default()
        };
        item.validate()?;
        let outcome = validate_and_split_custom_fields(
            &state,
            CONTENT_TYPE,
            payload.custom_fields.map(serde_json::Value::Object),
            true,
        )
        .await?;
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
        let mut access = MutationAccess::new(&state, &context);
        let item = state
            .repositories
            .vlan_translation_policies
            .create_with_secret_intents(&item, inputs, &mut access)
            .await?;
        mask(&state, item).await
    }
    .await;
    match result {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(patch, path="/api/v1/inventory/vlan-translation-policies/{id}", tag="inventory", params(("id"=Uuid, Path)), request_body=VlanTranslationPolicyPatchPayload, responses((status=200, description="Updated", body=VlanTranslationPolicy), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn patch_vlan_translation_policy(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<VlanTranslationPolicyPatchPayload>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let id = parse_uuid(&id, "vlan_translation_policy_id")?;
        // The canonical writer decides Update on the locked stored row and on a
        // changed owner reference inside its transaction.
        let mut changes = VlanTranslationPolicyChanges {
            name: payload.name,
            description: payload.description,
            comments: payload.comments,
            owner_id: payload.owner_id,
            tags: payload.tags,
            custom_fields: None,
        };
        changes.validate()?;
        let outcome = validate_and_split_custom_fields(
            &state,
            CONTENT_TYPE,
            payload.custom_fields.map(serde_json::Value::Object),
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
        let mut access = MutationAccess::new(&state, &context);
        let item = state
            .repositories
            .vlan_translation_policies
            .update_with_secret_intents(id, &changes, inputs, &mut access)
            .await?
            .ok_or_else(|| AppError::NotFound("VLAN translation policy not found".into()))?;
        mask(&state, item).await
    }
    .await;
    match result {
        Ok(item) => Json(item).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(delete, path="/api/v1/inventory/vlan-translation-policies/{id}", tag="inventory", params(("id"=Uuid, Path)), responses((status=204, description="Deleted"), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn delete_vlan_translation_policy(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let id = parse_uuid(&id, "vlan_translation_policy_id")?;
        let mut access = MutationAccess::new(&state, &context);
        state
            .repositories
            .vlan_translation_policies
            .delete(id, &mut access)
            .await
    }
    .await;
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => handle_app_error(
            crate::api::rest::request_context::project_inventory_delete_error(
                &state, &context, error,
            )
            .await,
        ),
    }
}
