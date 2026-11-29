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
use piping_inventory_domain::inventory::domain::object_ref::ObjectRefInput;
use piping_inventory_domain::inventory::domain::vpn::l2vpn_termination::{CONTENT_TYPE, L2VpnTermination, validate_endpoint};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::vpn::l2vpn_repository::{L2VPN_TERMINATION_COLUMNS, L2VPN_TERMINATION_INTERFACE_CONTENT_TYPE, L2VPN_TERMINATION_INTERFACE_HOST_CONTENT_TYPE, L2VPN_TERMINATION_PARENT_CONTENT_TYPE, L2VPN_TERMINATION_VLAN_CONTENT_TYPE, L2VPN_TERMINATION_VMINTERFACE_CONTENT_TYPE, L2VPN_TERMINATION_VMINTERFACE_HOST_CONTENT_TYPE, L2VpnTerminationChanges, L2VpnTerminationFilter, L2VpnTerminationReadScope, NewL2VpnTermination};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_strings, parse_csv_uuids, search_pattern};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

use super::super::{
    InventoryListEnvelope, StoredCustomFieldMerge, masked_custom_fields, masked_custom_fields_page,
    parse_uuid, validate_and_split_custom_fields,
};

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry. `vpn.l2vpntermination` derives a coarse public policy
/// row and declares no attribute keys today; deriving keeps a future typed key
/// from being silently dropped from the read predicate.
fn declared_facets() -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(CONTENT_TYPE)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// One termination request's read scope, resolved once per request: the child row
/// predicate plus the parent and three endpoint label scopes (and the two host
/// ceilings). No scope is inherited from another class, and no label is decided
/// by the child's grant.
struct TerminationRequestScope {
    visibility: VisibilityPredicate,
    l2vpn: Option<VisibilityPredicate>,
    interface: Option<VisibilityPredicate>,
    interface_host: Option<VisibilityPredicate>,
    vminterface: Option<VisibilityPredicate>,
    vminterface_host: Option<VisibilityPredicate>,
    vlan: Option<VisibilityPredicate>,
}

impl TerminationRequestScope {
    fn borrow(&self) -> L2VpnTerminationReadScope<'_> {
        L2VpnTerminationReadScope {
            visibility: (!self.visibility.is_always()).then_some(&self.visibility),
            l2vpn: self.l2vpn.as_ref(),
            interface: self.interface.as_ref(),
            interface_host: self.interface_host.as_ref(),
            vminterface: self.vminterface.as_ref(),
            vminterface_host: self.vminterface_host.as_ref(),
            vlan: self.vlan.as_ref(),
        }
    }
}

/// The one typed `Read × Inventory` decision of a termination request: no
/// applicable grant is refused, a grant matching no row is an empty page, and a
/// hidden row reads as missing. Each label scope is that referenced class's own
/// predicate; a Device or VirtualMachine host additionally carries the
/// `Read × CONNECTION_TARGET` ceiling the host lists apply, through the canonical
/// association helper.
async fn termination_read_scope(
    state: &AppState,
    context: &RequestContext,
) -> Result<TerminationRequestScope, AppError> {
    let policy_context = resolve_inventory_read_context(state, context).await?;
    let facets = declared_facets();
    let visibility = match policy_context.compile(CONTENT_TYPE, &facets)? {
        InventoryReadVisibility::NoGrant => {
            return Err(AppError::Forbidden("Access denied".to_string()));
        }
        InventoryReadVisibility::Filtered(predicate) => predicate,
    };
    let mut host_visibility = HostVisibility::default();
    Ok(TerminationRequestScope {
        visibility,
        l2vpn: label_scope(
            state,
            context,
            &policy_context,
            &mut host_visibility,
            L2VPN_TERMINATION_PARENT_CONTENT_TYPE,
        )
        .await?,
        interface: label_scope(
            state,
            context,
            &policy_context,
            &mut host_visibility,
            L2VPN_TERMINATION_INTERFACE_CONTENT_TYPE,
        )
        .await?,
        interface_host: label_scope(
            state,
            context,
            &policy_context,
            &mut host_visibility,
            L2VPN_TERMINATION_INTERFACE_HOST_CONTENT_TYPE,
        )
        .await?,
        vminterface: label_scope(
            state,
            context,
            &policy_context,
            &mut host_visibility,
            L2VPN_TERMINATION_VMINTERFACE_CONTENT_TYPE,
        )
        .await?,
        vminterface_host: label_scope(
            state,
            context,
            &policy_context,
            &mut host_visibility,
            L2VPN_TERMINATION_VMINTERFACE_HOST_CONTENT_TYPE,
        )
        .await?,
        vlan: label_scope(
            state,
            context,
            &policy_context,
            &mut host_visibility,
            L2VPN_TERMINATION_VLAN_CONTENT_TYPE,
        )
        .await?,
    })
}

/// One label scope: the referenced class's own predicate, or `None` when it
/// admits every row of that class. A missing grant is the constant `Never`, which
/// withholds the label.
async fn label_scope(
    state: &AppState,
    context: &RequestContext,
    policy_context: &InventoryReadPolicyContext,
    host_visibility: &mut HostVisibility,
    token: &'static str,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let predicate = resolve_inventory_type_read_predicate(
        state,
        context,
        policy_context,
        host_visibility,
        token,
    )
    .await?;
    Ok((!predicate.is_always()).then_some(predicate))
}

/// The masked custom-field view of one termination row, projected through the
/// canonical service so a managed secret stays masked and nothing is rewritten.
async fn mask(state: &AppState, mut item: L2VpnTermination) -> Result<L2VpnTermination, AppError> {
    item.custom_fields =
        masked_custom_fields(state, CONTENT_TYPE, item.id, &item.custom_fields).await?;
    Ok(item)
}

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct L2VpnTerminationCreatePayload {
    pub l2vpn_id: Uuid,
    #[schema(schema_with=piping_inventory_domain::inventory::domain::vpn::l2vpn_termination::endpoint_schema)]
    pub assigned_object: ObjectRefInput,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(schema_with=piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub tags: Option<Vec<String>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false)]
    pub custom_fields: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Default, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct L2VpnTerminationPatchPayload {
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false)]
    pub l2vpn_id: Option<Uuid>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(schema_with=piping_inventory_domain::inventory::domain::vpn::l2vpn_termination::endpoint_schema)]
    pub assigned_object: Option<ObjectRefInput>,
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
pub struct L2VpnTerminationListQuery {
    pub search: Option<String>,
    pub l2vpn_id: Option<String>,
    pub assigned_object_type: Option<String>,
    pub assigned_object_id: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

#[utoipa::path(get, path="/api/v1/inventory/l2vpn-terminations", tag="inventory", params(L2VpnTerminationListQuery), responses((status=200, description="L2VPN terminations", body=InventoryListEnvelope<L2VpnTermination>), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn list_l2vpn_terminations(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    auth: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<L2VpnTerminationListQuery>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, auth, &headers);
    let result = async {
        // The typed row decision replaces the coarse collection preflight: an
        // object-scoped grant renders exactly its own rows, a grant matching no row
        // is an empty page, and no grant at all is refused.
        let scope = termination_read_scope(&state, &context).await?;
        let filter = L2VpnTerminationFilter {
            search: search_pattern(query.search.as_deref()),
            l2vpn_id: parse_csv_uuids(query.l2vpn_id.as_deref(), "l2vpn_id")?,
            assigned_object_type: parse_csv_strings(query.assigned_object_type.as_deref()),
            assigned_object_id: parse_csv_uuids(
                query.assigned_object_id.as_deref(),
                "assigned_object_id",
            )?,
            sort: SortSpec::parse_columns(
                query.sort.as_deref(),
                query.order.as_deref(),
                L2VPN_TERMINATION_COLUMNS,
            )?,
        };
        let read_scope = scope.borrow();
        let (mut items, total) = state
            .repositories
            .l2vpn_terminations
            .list_paginated(query.limit, query.offset, filter, &read_scope)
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

#[utoipa::path(get, path="/api/v1/inventory/l2vpn-terminations/{id}", tag="inventory", params(("id"=Uuid, Path)), responses((status=200, description="L2VPN termination", body=L2VpnTermination), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn get_l2vpn_termination(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    auth: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, auth, &headers);
    let result = async {
        let id = parse_uuid(&id, "l2vpn_termination_id")?;
        let scope = termination_read_scope(&state, &context).await?;
        let read_scope = scope.borrow();
        let item = state
            .repositories
            .l2vpn_terminations
            .get_by_id(id, &read_scope)
            .await?
            .ok_or_else(|| AppError::NotFound("L2VPN termination not found".into()))?;
        mask(&state, item).await
    }
    .await;
    match result {
        Ok(item) => Json(item).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(post, path="/api/v1/inventory/l2vpn-terminations", tag="inventory", request_body=L2VpnTerminationCreatePayload, responses((status=201, description="Created", body=L2VpnTermination), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn create_l2vpn_termination(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<L2VpnTerminationCreatePayload>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        validate_endpoint(&payload.assigned_object)?;
        let id = Uuid::now_v7();
        let outcome = validate_and_split_custom_fields(
            &state,
            CONTENT_TYPE,
            payload.custom_fields.map(serde_json::Value::Object),
            true,
        )
        .await?;
        let (fields, intents) = if let Some(outcome) = outcome {
            (outcome.custom_field_data, outcome.secret_intents)
        } else {
            (serde_json::json!({}), Vec::new())
        };
        let inputs = state
            .services
            .custom_field_values
            .prepare_secret_intents(id, intents)?;
        let item = NewL2VpnTermination {
            id,
            l2vpn_id: payload.l2vpn_id,
            assigned_object: payload.assigned_object,
            tags: payload.tags.unwrap_or_default(),
            custom_fields: fields,
        };
        let mut access = MutationAccess::new(&state, &context);
        let item = state
            .repositories
            .l2vpn_terminations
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

#[utoipa::path(patch, path="/api/v1/inventory/l2vpn-terminations/{id}", tag="inventory", params(("id"=Uuid, Path)), request_body=L2VpnTerminationPatchPayload, responses((status=200, description="Updated", body=L2VpnTermination), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn patch_l2vpn_termination(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<L2VpnTerminationPatchPayload>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let id = parse_uuid(&id, "l2vpn_termination_id")?;
        if let Some(endpoint) = &payload.assigned_object {
            validate_endpoint(endpoint)?;
        }
        let changes = L2VpnTerminationChanges {
            l2vpn_id: payload.l2vpn_id,
            assigned_object: payload.assigned_object,
            tags: payload.tags,
        };
        // The custom fields reach the writer as data only: the merge against the
        // locked stored document happens inside the write transaction, after the
        // `Update` decision.
        let merge = StoredCustomFieldMerge {
            state: &state,
            content_type: CONTENT_TYPE,
        };
        let mut access = MutationAccess::new(&state, &context);
        let item = state
            .repositories
            .l2vpn_terminations
            .update_with_secret_intents(
                id,
                &changes,
                payload.custom_fields.map(serde_json::Value::Object),
                &merge,
                &mut access,
            )
            .await?
            .ok_or_else(|| AppError::NotFound("L2VPN termination not found".into()))?;
        mask(&state, item).await
    }
    .await;
    match result {
        Ok(item) => Json(item).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(delete, path="/api/v1/inventory/l2vpn-terminations/{id}", tag="inventory", params(("id"=Uuid, Path)), responses((status=204, description="Deleted"), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn delete_l2vpn_termination(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let id = parse_uuid(&id, "l2vpn_termination_id")?;
        let mut access = MutationAccess::new(&state, &context);
        state
            .repositories
            .l2vpn_terminations
            .delete(id, &mut access)
            .await
    }
    .await;
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            handle_app_error(project_inventory_delete_error(&state, &context, error).await)
        }
    }
}
