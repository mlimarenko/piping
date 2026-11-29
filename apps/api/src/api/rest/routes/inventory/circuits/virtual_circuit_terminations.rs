use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use uuid::Uuid;

use crate::api::connection_target_visibility::{
    InventoryReadVisibility, resolve_inventory_read_context, resolve_typed_inventory_read_decision,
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
use piping_inventory_domain::custom_fields::application::CustomFieldWriteContext;
use piping_inventory_domain::inventory::domain::circuits::virtual_circuit_termination::{CONTENT_TYPE, VirtualCircuitTermination};
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::circuits::virtual_circuit_termination_repository::{
    INTERFACE_CONTENT_TYPE, INTERFACE_HOST_CONTENT_TYPE, MergedVirtualCircuitTerminationCustomFields,
    VIRTUAL_CIRCUIT_PARENT_CONTENT_TYPE, VIRTUAL_CIRCUIT_TERMINATION_COLUMNS,
    VirtualCircuitTerminationChanges, VirtualCircuitTerminationCustomFieldMerge,
    VirtualCircuitTerminationListParams, VirtualCircuitTerminationReadScope,
};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_strings, parse_csv_uuids, search_pattern};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;
use super::super::{InventoryListEnvelope, masked_custom_fields, masked_custom_fields_page, parse_uuid, validate_and_split_custom_fields, validate_subject_custom_fields};

fn default_role() -> String {
    "peer".into()
}

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VirtualCircuitTerminationCreatePayload {
    pub virtual_circuit_id: Uuid,
    pub interface_id: Uuid,
    #[serde(default = "default_role")]
    #[schema(schema_with = piping_inventory_domain::inventory::domain::circuits::virtual_circuit_termination::role_schema)]
    pub role: String,
    #[serde(default)]
    #[schema(max_length = 200)]
    pub description: String,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(schema_with = piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub tags: Option<Vec<String>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false)]
    pub custom_fields: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Default, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VirtualCircuitTerminationPatchPayload {
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false)]
    pub virtual_circuit_id: Option<Uuid>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false)]
    pub interface_id: Option<Uuid>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(schema_with = piping_inventory_domain::inventory::domain::circuits::virtual_circuit_termination::role_schema)]
    pub role: Option<String>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false, max_length = 200)]
    pub description: Option<String>,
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
pub struct VirtualCircuitTerminationListQuery {
    pub search: Option<String>,
    pub virtual_circuit_id: Option<String>,
    pub interface_id: Option<String>,
    pub role: Option<String>,
    /// Exact keys: virtual_circuit_id, interface_id, role, description, created, last_updated.
    pub sort: Option<String>,
    pub order: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

/// The merge of one update payload into the locked stored document is the
/// custom-field owner's job; the writer only lends it the capability inside the
/// write transaction, after the locked preimage and the `Update` decision. The
/// route therefore reads no stored state and takes no preflight decision, so the
/// required-field, default, clear and unknown-key checks can never answer an
/// unauthorized caller with an error that reflects stored state.
struct RouteCustomFieldMerge<'a> {
    state: &'a AppState,
}

impl VirtualCircuitTerminationCustomFieldMerge for RouteCustomFieldMerge<'_> {
    fn merge<'a>(
        &'a self,
        id: Uuid,
        stored: &'a serde_json::Value,
        incoming: serde_json::Value,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<MergedVirtualCircuitTerminationCustomFields, AppError>,
    > {
        Box::pin(async move {
            let outcome = validate_subject_custom_fields(
                self.state,
                CONTENT_TYPE,
                Some(incoming),
                CustomFieldWriteContext {
                    existing_values: stored.clone(),
                    entity_id: Some(id),
                    require_complete: false,
                    ..Default::default()
                },
            )
            .await?;
            let secret_intents = self
                .state
                .services
                .custom_field_values
                .prepare_secret_intents(id, outcome.secret_intents)?;
            Ok(MergedVirtualCircuitTerminationCustomFields {
                custom_fields: outcome.custom_field_data,
                secret_intents,
            })
        })
    }
}

async fn mask(
    state: &AppState,
    mut item: VirtualCircuitTermination,
) -> Result<VirtualCircuitTermination, AppError> {
    item.custom_fields =
        masked_custom_fields(state, CONTENT_TYPE, item.id, &item.custom_fields).await?;
    Ok(item)
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here. `circuits.virtualcircuittermination`
/// derives a coarse public policy row and declares no attribute keys today;
/// deriving keeps a future typed key from being silently dropped from the read
/// predicate.
fn declared_facets(token: &str) -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(token)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// The typed Inventory row scope of one termination read. No applicable read
/// grant is refused like the native collections; a hidden row reads as missing.
async fn termination_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    let facets = declared_facets(CONTENT_TYPE);
    match resolve_typed_inventory_read_decision(state, context, CONTENT_TYPE, &facets).await? {
        InventoryReadVisibility::NoGrant => Err(AppError::Forbidden("Access denied".to_string())),
        InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// The label scopes of one termination read: the parent virtual circuit, the
/// interface class, and the interface's Device host ceiling. All three are
/// resolved from one policy context and one shared host resolution per request,
/// never per row.
///
/// The interface's Device is a connection target, so the canonical association
/// helper compiles its combined `Read × Inventory` predicate plus the
/// `Read × CONNECTION_TARGET` ceiling. A caller with no Device read keeps the
/// constant `Never` here, which withholds the label of a device-attached
/// interface while leaving the interface identity and the termination row intact.
#[derive(Default)]
struct VirtualCircuitTerminationLabelScopes {
    virtual_circuit: Option<VisibilityPredicate>,
    interface: Option<VisibilityPredicate>,
    interface_host: Option<VisibilityPredicate>,
}

impl VirtualCircuitTerminationLabelScopes {
    fn read_scope<'a>(
        &'a self,
        visibility: Option<&'a VisibilityPredicate>,
    ) -> VirtualCircuitTerminationReadScope<'a> {
        VirtualCircuitTerminationReadScope {
            visibility,
            virtual_circuit: self.virtual_circuit.as_ref(),
            interface: self.interface.as_ref(),
            interface_host: self.interface_host.as_ref(),
        }
    }
}

async fn termination_label_scopes(
    state: &AppState,
    context: &RequestContext,
) -> Result<VirtualCircuitTerminationLabelScopes, AppError> {
    let policy_context = resolve_inventory_read_context(state, context).await?;
    let mut host_visibility = HostVisibility::default();
    let virtual_circuit = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        VIRTUAL_CIRCUIT_PARENT_CONTENT_TYPE,
    )
    .await?;
    let interface = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        INTERFACE_CONTENT_TYPE,
    )
    .await?;
    let interface_host = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        INTERFACE_HOST_CONTENT_TYPE,
    )
    .await?;
    Ok(VirtualCircuitTerminationLabelScopes {
        virtual_circuit: (!virtual_circuit.is_always()).then_some(virtual_circuit),
        interface: (!interface.is_always()).then_some(interface),
        interface_host: (!interface_host.is_always()).then_some(interface_host),
    })
}

#[utoipa::path(get, path="/api/v1/inventory/virtual-circuit-terminations", tag="inventory", params(VirtualCircuitTerminationListQuery), responses((status=200, description="Virtual circuit terminations", body=InventoryListEnvelope<VirtualCircuitTermination>), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn list_virtual_circuit_terminations(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    auth: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<VirtualCircuitTerminationListQuery>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, auth, &headers);
    let result = async {
        let visibility = termination_read_visibility(&state, &context).await?;
        let labels = termination_label_scopes(&state, &context).await?;
        let params = VirtualCircuitTerminationListParams {
            limit: query.limit,
            offset: query.offset,
            virtual_circuit_id: parse_csv_uuids(
                query.virtual_circuit_id.as_deref(),
                "virtual_circuit_id",
            )?,
            interface_id: parse_csv_uuids(query.interface_id.as_deref(), "interface_id")?,
            role: parse_csv_strings(query.role.as_deref()),
            search: search_pattern(query.search.as_deref()),
            sort: SortSpec::parse_columns(
                query.sort.as_deref(),
                query.order.as_deref(),
                VIRTUAL_CIRCUIT_TERMINATION_COLUMNS,
            )?,
            scope: labels.read_scope(visibility.as_ref()),
        };
        let (mut items, total) = state
            .repositories
            .virtual_circuit_terminations
            .list_page(params)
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

#[utoipa::path(get, path="/api/v1/inventory/virtual-circuit-terminations/{id}", tag="inventory", params(("id"=Uuid, Path)), responses((status=200, description="Virtual circuit termination", body=VirtualCircuitTermination), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn get_virtual_circuit_termination(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    auth: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, auth, &headers);
    let result = async {
        let id = parse_uuid(&id, "virtual_circuit_termination_id")?;
        let visibility = termination_read_visibility(&state, &context).await?;
        let labels = termination_label_scopes(&state, &context).await?;
        let scope = labels.read_scope(visibility.as_ref());
        let item = state
            .repositories
            .virtual_circuit_terminations
            .get_by_id(id, &scope)
            .await?
            .ok_or_else(|| AppError::NotFound("Virtual circuit termination not found".into()))?;
        mask(&state, item).await
    }
    .await;
    match result {
        Ok(item) => Json(item).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(post, path="/api/v1/inventory/virtual-circuit-terminations", tag="inventory", request_body=VirtualCircuitTerminationCreatePayload, responses((status=201, description="Created", body=VirtualCircuitTermination), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn create_virtual_circuit_termination(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<VirtualCircuitTerminationCreatePayload>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let mut item = VirtualCircuitTermination {
            id: Uuid::now_v7(),
            virtual_circuit_id: payload.virtual_circuit_id,
            interface_id: payload.interface_id,
            role: payload.role,
            description: payload.description,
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
        // The create decision and the response labels are both taken on the
        // writer's own connection: the echo never renders a preflight decision.
        let mut access = MutationAccess::new(&state, &context);
        let item = state
            .repositories
            .virtual_circuit_terminations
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

#[utoipa::path(patch, path="/api/v1/inventory/virtual-circuit-terminations/{id}", tag="inventory", params(("id"=Uuid, Path)), request_body=VirtualCircuitTerminationPatchPayload, responses((status=200, description="Updated", body=VirtualCircuitTermination), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn patch_virtual_circuit_termination(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<VirtualCircuitTerminationPatchPayload>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let id = parse_uuid(&id, "virtual_circuit_termination_id")?;
        // The custom-field payload is merged against the stored document inside
        // the write transaction: the repository takes the owner advisory, the
        // row lock and the `Update` decision first, then borrows the custom-field
        // service for the merge. The route reads no stored state.
        let changes = VirtualCircuitTerminationChanges {
            virtual_circuit_id: payload.virtual_circuit_id,
            interface_id: payload.interface_id,
            role: payload.role,
            description: payload.description,
            tags: payload.tags,
        };
        let merge = RouteCustomFieldMerge { state: &state };
        // The echo's labels are decided on the writer's connection at commit.
        let mut access = MutationAccess::new(&state, &context);
        let item = state
            .repositories
            .virtual_circuit_terminations
            .update_with_secret_intents(
                id,
                &changes,
                payload.custom_fields.map(serde_json::Value::Object),
                &merge,
                &mut access,
            )
            .await?
            .ok_or_else(|| AppError::NotFound("Virtual circuit termination not found".into()))?;
        mask(&state, item).await
    }
    .await;
    match result {
        Ok(item) => Json(item).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[utoipa::path(delete, path="/api/v1/inventory/virtual-circuit-terminations/{id}", tag="inventory", params(("id"=Uuid, Path)), responses((status=204, description="Deleted"), (status="4XX", description="Rejected", body=crate::api::rest::error_mapping::ApiErrorResponse), (status="5XX", description="Failed", body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn delete_virtual_circuit_termination(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let context = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let id = parse_uuid(&id, "virtual_circuit_termination_id")?;
        // Delete authority is decided inside the write transaction, on the
        // requested identity, before the shared guard and its replay. A missing
        // row keeps this endpoint's existing 404.
        let mut access = MutationAccess::new(&state, &context);
        state
            .repositories
            .virtual_circuit_terminations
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
