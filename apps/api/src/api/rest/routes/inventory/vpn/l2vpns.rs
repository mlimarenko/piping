use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use uuid::Uuid;

use crate::api::connection_target_visibility::{
    InventoryReadPolicyContext, InventoryReadVisibility, resolve_inventory_read_context,
};
use crate::api::middleware::{auth::AuthContext, error::handle_app_error, request_id::RequestId};
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::{build_request_context, project_inventory_delete_error};
use crate::api::rest::routes::inventory::association_access::{
    HostVisibility, resolve_inventory_type_read_predicate,
};
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Facet, VisibilityPredicate};
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::domain::vpn::l2vpn::{CONTENT_TYPE, L2Vpn, STATUSES, VPN_TYPES, parse_identifier};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::vpn::l2vpn_repository::{
    L2VPN_COLUMNS, L2VPN_TENANT_CONTENT_TYPE, L2VpnChanges, L2VpnFilter, L2VpnReadScope,
};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_strings, parse_csv_uuids, search_pattern};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::{
    InventoryListEnvelope, StoredCustomFieldMerge, masked_custom_fields, masked_custom_fields_page,
    parse_uuid, validate_and_split_custom_fields,
};

fn active_status() -> String {
    "active".into()
}

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct L2VpnCreatePayload {
    #[schema(min_length = 1, max_length = 100)]
    pub name: String,
    #[schema(min_length = 1, max_length = 100, pattern = "^[A-Za-z0-9_-]+$")]
    pub slug: String,
    #[serde(rename = "type")]
    #[schema(schema_with=piping_inventory_domain::inventory::domain::vpn::l2vpn::type_schema)]
    pub vpn_type: String,
    #[serde(default = "active_status")]
    #[schema(schema_with=piping_inventory_domain::inventory::domain::vpn::l2vpn::status_schema)]
    pub status: String,
    #[schema(pattern = "^(0|-?[1-9][0-9]*)$")]
    pub identifier: Option<String>,
    pub tenant_id: Option<Uuid>,
    pub owner_id: Option<Uuid>,
    #[serde(default)]
    #[schema(max_length = 200)]
    pub description: String,
    #[serde(default)]
    pub comments: String,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false, schema_with=piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub import_targets: Option<Vec<Uuid>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false, schema_with=piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub export_targets: Option<Vec<Uuid>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(schema_with=piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub tags: Option<Vec<String>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false)]
    pub custom_fields: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Default, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct L2VpnPatchPayload {
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false, min_length = 1, max_length = 100)]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(
        nullable = false,
        min_length = 1,
        max_length = 100,
        pattern = "^[A-Za-z0-9_-]+$"
    )]
    pub slug: Option<String>,
    #[serde(
        default,
        rename = "type",
        deserialize_with = "super::super::native::owners::present"
    )]
    #[schema(schema_with=piping_inventory_domain::inventory::domain::vpn::l2vpn::type_schema)]
    pub vpn_type: Option<String>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(schema_with=piping_inventory_domain::inventory::domain::vpn::l2vpn::status_schema)]
    pub status: Option<String>,
    #[serde(
        default,
        deserialize_with = "piping_contracts::nullable_patch::deserialize_nullable_patch"
    )]
    #[schema(value_type=Option<String>, pattern="^(0|-?[1-9][0-9]*)$")]
    pub identifier: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "piping_contracts::nullable_patch::deserialize_nullable_patch"
    )]
    pub tenant_id: Option<Option<Uuid>>,
    #[serde(
        default,
        deserialize_with = "piping_contracts::nullable_patch::deserialize_nullable_patch"
    )]
    pub owner_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false, max_length = 200)]
    pub description: Option<String>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false)]
    pub comments: Option<String>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false, schema_with=piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub import_targets: Option<Vec<Uuid>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false, schema_with=piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub export_targets: Option<Vec<Uuid>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(schema_with=piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub tags: Option<Vec<String>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false)]
    pub custom_fields: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in=Query)]
pub struct L2VpnListQuery {
    pub search: Option<String>,
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub vpn_type: Option<String>,
    pub status: Option<String>,
    pub identifier: Option<String>,
    pub tenant_id: Option<String>,
    pub owner_id: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

async fn mask(state: &AppState, mut item: L2Vpn) -> Result<L2Vpn, AppError> {
    item.custom_fields =
        masked_custom_fields(state, CONTENT_TYPE, item.id, &item.custom_fields).await?;
    Ok(item)
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `vpn.l2vpn` derives a coarse
/// public policy row and declares no attribute keys today; deriving keeps a
/// future typed key from being silently dropped from the read predicate.
fn declared_facets() -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(CONTENT_TYPE)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// One L2VPN request's read scope: the typed `Read × Inventory` row predicate and
/// the `tenancy.tenant` label predicate. No applicable read grant is refused like
/// the native collections; a hidden row reads as missing.
struct L2VpnRequestScope {
    row: VisibilityPredicate,
    tenant_label: Option<VisibilityPredicate>,
}

impl L2VpnRequestScope {
    fn borrow(&self) -> L2VpnReadScope<'_> {
        L2VpnReadScope {
            row: (!self.row.is_always()).then_some(&self.row),
            tenant_label: self.tenant_label.as_ref(),
        }
    }
}

/// The `tenancy.tenant` label scope of one request, shared by the read path and
/// the writer echo. The label keeps the Tenant class's own existing `Read` scope;
/// nothing here grants or restates a parent `Read` on the L2VPN row.
async fn tenant_label_scope(
    state: &AppState,
    context: &RequestContext,
    policy_context: &InventoryReadPolicyContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let mut host_visibility = HostVisibility::default();
    let predicate = resolve_inventory_type_read_predicate(
        state,
        context,
        policy_context,
        &mut host_visibility,
        L2VPN_TENANT_CONTENT_TYPE,
    )
    .await?;
    Ok((!predicate.is_always()).then_some(predicate))
}

async fn l2vpn_read_scope(
    state: &AppState,
    context: &RequestContext,
) -> Result<L2VpnRequestScope, AppError> {
    let policy_context = resolve_inventory_read_context(state, context).await?;
    let facets = declared_facets();
    let row = match policy_context.compile(CONTENT_TYPE, &facets)? {
        InventoryReadVisibility::NoGrant => {
            return Err(AppError::Forbidden("Access denied".to_string()));
        }
        InventoryReadVisibility::Filtered(predicate) => predicate,
    };
    let tenant_label = tenant_label_scope(state, context, &policy_context).await?;
    Ok(L2VpnRequestScope { row, tenant_label })
}

#[utoipa::path(get, path="/api/v1/inventory/l2vpns", tag="inventory", params(L2VpnListQuery), responses((status=200, description="L2VPNs", body=InventoryListEnvelope<L2Vpn>), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn list_l2vpns(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    auth: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<L2VpnListQuery>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, auth, &headers);
    let result = async {
        // The typed row decision replaces the coarse collection preflight: an
        // object-scoped grant renders exactly its own row, and a request with no
        // Inventory read grant is refused instead of answered with an empty page.
        let scope = l2vpn_read_scope(&state, &context).await?;
        let vpn_type = parse_csv_strings(query.vpn_type.as_deref());
        let status = parse_csv_strings(query.status.as_deref());
        if vpn_type.iter().any(|v| !VPN_TYPES.contains(&v.as_str()))
            || status.iter().any(|v| !STATUSES.contains(&v.as_str()))
        {
            return Err(AppError::Validation(
                "unsupported L2VPN type or status filter".into(),
            ));
        }
        let filter = L2VpnFilter {
            search: search_pattern(query.search.as_deref()),
            name: parse_csv_strings(query.name.as_deref()),
            vpn_type,
            status,
            identifier: query
                .identifier
                .as_deref()
                .map(parse_identifier)
                .transpose()?,
            tenant_id: parse_csv_uuids(query.tenant_id.as_deref(), "tenant_id")?,
            owner_id: parse_csv_uuids(query.owner_id.as_deref(), "owner_id")?,
            sort: SortSpec::parse_columns(
                query.sort.as_deref(),
                query.order.as_deref(),
                L2VPN_COLUMNS,
            )?,
        };
        let (mut items, total) = state
            .repositories
            .l2vpns
            .list_paginated(query.limit, query.offset, filter, scope.borrow())
            .await?;
        let fields = masked_custom_fields_page(
            &state,
            CONTENT_TYPE,
            items
                .iter()
                .map(|i| (i.id, i.custom_fields.clone()))
                .collect(),
        )
        .await?;
        if fields.len() != items.len() {
            return Err(AppError::Internal(
                "custom-field projection count mismatch".into(),
            ));
        }
        for (item, value) in items.iter_mut().zip(fields) {
            item.custom_fields = value;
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
        Ok(items) => Json(items).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(get, path="/api/v1/inventory/l2vpns/{id}", tag="inventory", params(("id"=Uuid, Path)), responses((status=200, description="L2VPN", body=L2Vpn), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn get_l2vpn(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    auth: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, auth, &headers);
    let result = async {
        let id = parse_uuid(&id, "l2vpn_id")?;
        let scope = l2vpn_read_scope(&state, &context).await?;
        let item = state
            .repositories
            .l2vpns
            .get_by_id(id, scope.borrow())
            .await?
            .ok_or_else(|| AppError::NotFound("L2VPN not found".into()))?;
        mask(&state, item).await
    }
    .await;
    match result {
        Ok(item) => Json(item).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(post, path="/api/v1/inventory/l2vpns", tag="inventory", request_body=L2VpnCreatePayload, responses((status=201, description="Created", body=L2Vpn), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn create_l2vpn(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<L2VpnCreatePayload>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let mut item = L2Vpn {
            id: Uuid::now_v7(),
            name: payload.name,
            slug: payload.slug,
            vpn_type: payload.vpn_type,
            status: payload.status,
            identifier: payload
                .identifier
                .as_deref()
                .map(parse_identifier)
                .transpose()?,
            tenant_id: payload.tenant_id,
            owner_id: payload.owner_id,
            description: payload.description,
            comments: payload.comments,
            import_targets: payload.import_targets.unwrap_or_default(),
            export_targets: payload.export_targets.unwrap_or_default(),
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
        // The create decision and the echo's Tenant label are both taken on the
        // writer connection, never from this request's preflight.
        let mut access = MutationAccess::new(&state, &context);
        let item = state
            .repositories
            .l2vpns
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

#[utoipa::path(patch, path="/api/v1/inventory/l2vpns/{id}", tag="inventory", params(("id"=Uuid, Path)), request_body=L2VpnPatchPayload, responses((status=200, description="Updated", body=L2Vpn), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn patch_l2vpn(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<L2VpnPatchPayload>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let id = parse_uuid(&id, "l2vpn_id")?;
        let changes = L2VpnChanges {
            name: payload.name,
            slug: payload.slug,
            vpn_type: payload.vpn_type,
            status: payload.status,
            identifier: payload
                .identifier
                .map(|v| v.as_deref().map(parse_identifier).transpose())
                .transpose()?,
            tenant_id: payload.tenant_id,
            owner_id: payload.owner_id,
            description: payload.description,
            comments: payload.comments,
            import_targets: payload.import_targets,
            export_targets: payload.export_targets,
            tags: payload.tags,
        };
        // The custom fields reach the writer as data only: the merge against the
        // locked stored document happens inside the write transaction, after the
        // `Update` decision. The echo's Tenant label is decided there as well.
        let merge = StoredCustomFieldMerge {
            state: &state,
            content_type: CONTENT_TYPE,
        };
        let mut access = MutationAccess::new(&state, &context);
        let item = state
            .repositories
            .l2vpns
            .update_with_secret_intents(
                id,
                &changes,
                payload.custom_fields.map(serde_json::Value::Object),
                &merge,
                &mut access,
            )
            .await?
            .ok_or_else(|| AppError::NotFound("L2VPN not found".into()))?;
        mask(&state, item).await
    }
    .await;
    match result {
        Ok(item) => Json(item).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(delete, path="/api/v1/inventory/l2vpns/{id}", tag="inventory", params(("id"=Uuid, Path)), responses((status=204, description="Deleted"), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn delete_l2vpn(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let id = parse_uuid(&id, "l2vpn_id")?;
        let mut access = MutationAccess::new(&state, &context);
        state.repositories.l2vpns.delete(id, &mut access).await
    }
    .await;
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &context, error).await)
        }
    }
}
