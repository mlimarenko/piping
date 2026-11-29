//! Circuit group assignment REST routes — collection, detail, create, patch and
//! delete.
//!
//! Reads are scoped by the caller's typed Inventory row predicate and each
//! hydrated label — the owning circuit-group name and the physical or virtual
//! circuit member name — by the referenced class's own predicate, so a hidden
//! reference keeps its structural id and the assignment row while contributing
//! no label. The free-text search and the ordering read only the projected
//! aliases, so neither can match or disclose a label the caller may not read.
//!
//! Every mutation is decided by the canonical `InventoryMutationAuthorizer` on
//! the writer's own transaction: the child `Create`/`Update`/`Delete` decision
//! precedes the reference, uniqueness and stored-document guards, a newly
//! attached or changed reference needs its own `Read` and a `FOR SHARE` lock,
//! and the decision is replayed after the SQL and the secret intents before
//! commit. The custom-field document of an update is merged against the locked
//! stored document by the custom-field owner inside that transaction. The
//! response echo is read from the stored row in the same transaction. Each
//! reference label uses the current `Read` authority on that locked transaction;
//! custom fields use the canonical masked view.

use super::super::{
    InventoryListEnvelope, masked_custom_fields, masked_custom_fields_page, parse_uuid,
    validate_and_split_custom_fields, validate_subject_custom_fields,
};
use crate::api::connection_target_visibility::{
    InventoryReadPolicyContext, InventoryReadVisibility, resolve_inventory_read_context,
    resolve_typed_inventory_read_decision,
};
use crate::api::middleware::{auth::AuthContext, error::handle_app_error, request_id::RequestId};
use crate::api::rest::routes::inventory::association_access::{
    HostVisibility, resolve_inventory_type_read_predicate,
};
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::api::rest::{
    envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated},
    request_context::{build_request_context, project_inventory_delete_error},
};
use crate::app::AppState;
use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use piping_inventory_domain::access_control::domain::{Facet, VisibilityPredicate};
use piping_inventory_domain::custom_fields::application::CustomFieldWriteContext;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::{
    circuits::circuit_group_assignment::{
        CONTENT_TYPE, CircuitGroupAssignment, normalize_priority, validate_member_type,
    },
    content_type,
    object_ref::ObjectRefInput,
};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::circuits::{
    circuit_group_assignment_repository::{
        CIRCUIT_GROUP_ASSIGNMENT_COLUMNS, CircuitGroupAssignmentChanges,
        CircuitGroupAssignmentCustomFieldMerge, CircuitGroupAssignmentFilter,
        CircuitGroupAssignmentListParams, CircuitGroupAssignmentReadScope,
        MergedCircuitGroupAssignmentCustomFields,
    },
    circuit_group_repository::CIRCUIT_GROUP_CONTENT_TYPE,
    circuit_repository::CIRCUIT_CONTENT_TYPE,
    virtual_circuit_repository::VIRTUAL_CIRCUIT_CONTENT_TYPE,
};
use piping_inventory_domain::shared::{
    list_query::{SortSpec, parse_csv_strings, parse_csv_uuids, search_pattern},
    pagination::{clamp_limit, clamp_offset},
    request_context::RequestContext,
};
use uuid::Uuid;

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CircuitGroupAssignmentCreatePayload {
    pub group_id: Uuid,
    #[schema(schema_with=piping_inventory_domain::inventory::domain::circuits::circuit_group_assignment::member_input_schema)]
    pub member: ObjectRefInput,
    #[schema(schema_with=piping_inventory_domain::inventory::domain::circuits::circuit_group_assignment::priority_input_schema)]
    pub priority: Option<String>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(schema_with=piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub tags: Option<Vec<String>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false)]
    pub custom_fields: Option<serde_json::Map<String, serde_json::Value>>,
}
#[derive(Debug, Default, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CircuitGroupAssignmentPatchPayload {
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false)]
    pub group_id: Option<Uuid>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(schema_with=piping_inventory_domain::inventory::domain::circuits::circuit_group_assignment::member_input_schema)]
    pub member: Option<ObjectRefInput>,
    #[serde(
        default,
        deserialize_with = "piping_contracts::nullable_patch::deserialize_nullable_patch"
    )]
    #[schema(schema_with=piping_inventory_domain::inventory::domain::circuits::circuit_group_assignment::priority_input_schema)]
    pub priority: Option<Option<String>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(schema_with=piping_inventory_domain::inventory::domain::extras::tag::membership_schema)]
    pub tags: Option<Vec<String>>,
    #[serde(default, deserialize_with = "super::super::native::owners::present")]
    #[schema(nullable = false)]
    pub custom_fields: Option<serde_json::Map<String, serde_json::Value>>,
}
#[derive(Debug, serde::Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in=Query)]
pub struct CircuitGroupAssignmentListQuery {
    pub group_id: Option<String>,
    pub member_id: Option<String>,
    pub member_type: Option<String>,
    pub priority: Option<String>,
    pub search: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type registry rather than restated here.
/// `circuits.circuitgroupassignment` derives a coarse public policy row and
/// declares no attribute keys today; deriving keeps a future typed key from
/// being silently dropped from the read predicate.
fn declared_facets(token: &str) -> Vec<Facet> {
    content_type::inventory_type_attribute_keys(token)
        .unwrap_or_default()
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

/// The typed Inventory row scope of one assignment read. No applicable read
/// grant is refused like the native collections; a hidden row reads as missing.
async fn assignment_read_visibility(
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

/// The label scopes of one assignment read. Every reference class is decided on
/// its own through the canonical association helper, so a grant for assignments
/// never renders a group or member name the caller cannot read. No grant for a
/// class stays the constant `Never` (label withheld).
#[derive(Default)]
struct AssignmentLabelScopes {
    group: Option<VisibilityPredicate>,
    circuit: Option<VisibilityPredicate>,
    virtual_circuit: Option<VisibilityPredicate>,
}

impl AssignmentLabelScopes {
    fn scope<'a>(
        &'a self,
        visibility: &'a Option<VisibilityPredicate>,
    ) -> CircuitGroupAssignmentReadScope<'a> {
        CircuitGroupAssignmentReadScope {
            visibility: visibility.as_ref(),
            group: self.group.as_ref(),
            circuit: self.circuit.as_ref(),
            virtual_circuit: self.virtual_circuit.as_ref(),
        }
    }
}

async fn assignment_label_scopes(
    state: &AppState,
    context: &RequestContext,
) -> Result<AssignmentLabelScopes, AppError> {
    let policy_context: InventoryReadPolicyContext =
        resolve_inventory_read_context(state, context).await?;
    let mut host_visibility = HostVisibility::default();
    let group = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        CIRCUIT_GROUP_CONTENT_TYPE,
    )
    .await?;
    let circuit = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        CIRCUIT_CONTENT_TYPE,
    )
    .await?;
    let virtual_circuit = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host_visibility,
        VIRTUAL_CIRCUIT_CONTENT_TYPE,
    )
    .await?;
    Ok(AssignmentLabelScopes {
        group: (!group.is_always()).then_some(group),
        circuit: (!circuit.is_always()).then_some(circuit),
        virtual_circuit: (!virtual_circuit.is_always()).then_some(virtual_circuit),
    })
}

/// The merge of one update payload into the locked stored document is the
/// custom-field owner's job; the writer only lends it the capability inside the
/// write transaction, after the locked preimage and the `Update` decision. The
/// route therefore reads no stored state and takes no preflight decision, so the
/// required-field, default, clear, unknown-key and secret-routing checks can
/// never answer an unauthorized caller with an error that reflects stored state.
struct RouteCustomFieldMerge<'a> {
    state: &'a AppState,
}

impl CircuitGroupAssignmentCustomFieldMerge for RouteCustomFieldMerge<'_> {
    fn merge<'a>(
        &'a self,
        id: Uuid,
        stored: &'a serde_json::Value,
        incoming: serde_json::Value,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<MergedCircuitGroupAssignmentCustomFields, AppError>,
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
            Ok(MergedCircuitGroupAssignmentCustomFields {
                custom_fields: outcome.custom_field_data,
                secret_intents,
            })
        })
    }
}

/// Replace the returned custom-field document with the canonical masked view; the
/// persisted column is never rewritten and there is no raw fallback.
async fn mask(
    state: &AppState,
    mut item: CircuitGroupAssignment,
) -> Result<CircuitGroupAssignment, AppError> {
    item.custom_fields =
        masked_custom_fields(state, CONTENT_TYPE, item.id, &item.custom_fields).await?;
    Ok(item)
}

async fn load_masked(
    state: &AppState,
    id: Uuid,
    read: &CircuitGroupAssignmentReadScope<'_>,
) -> Result<CircuitGroupAssignment, AppError> {
    let item = state
        .repositories
        .circuit_group_assignments
        .get_by_id(id, read)
        .await?
        .ok_or_else(|| AppError::NotFound("Circuit group assignment not found".into()))?;
    mask(state, item).await
}

/// List circuit group memberships with typed member and group filters.
#[utoipa::path(get,path="/api/v1/inventory/circuit-group-assignments",tag="inventory",params(CircuitGroupAssignmentListQuery),responses((status=200,description="Circuit group assignments",body=InventoryListEnvelope<CircuitGroupAssignment>),(status="4XX",description="Rejected",body=crate::api::rest::error_mapping::ApiErrorResponse),(status="5XX",description="Failed",body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn list_circuit_group_assignments(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    auth: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(q): Query<CircuitGroupAssignmentListQuery>,
) -> Response {
    let ctx = build_request_context(&rid, auth, &headers);
    let result = async {
        let visibility = assignment_read_visibility(&state, &ctx).await?;
        let labels = assignment_label_scopes(&state, &ctx).await?;
        let member_type = parse_csv_strings(q.member_type.as_deref());
        for token in &member_type {
            validate_member_type(token)?;
        }
        let priority = parse_csv_strings(q.priority.as_deref());
        for value in &priority {
            normalize_priority(Some(value.clone()))?;
        }
        let filter = CircuitGroupAssignmentFilter {
            group_id: parse_csv_uuids(q.group_id.as_deref(), "group_id")?,
            member_id: parse_csv_uuids(q.member_id.as_deref(), "member_id")?,
            member_type,
            priority,
            search: search_pattern(q.search.as_deref()),
            sort: SortSpec::parse_columns(
                q.sort.as_deref(),
                q.order.as_deref(),
                CIRCUIT_GROUP_ASSIGNMENT_COLUMNS,
            )?,
        };
        let (mut items, total) = state
            .repositories
            .circuit_group_assignments
            .list(CircuitGroupAssignmentListParams {
                limit: q.limit,
                offset: q.offset,
                filter,
                read: labels.scope(&visibility),
            })
            .await?;
        let inputs = items
            .iter()
            .map(|item| (item.id, item.custom_fields.clone()))
            .collect();
        let masked = masked_custom_fields_page(&state, CONTENT_TYPE, inputs).await?;
        for (item, fields) in items.iter_mut().zip(masked) {
            item.custom_fields = fields;
        }
        Ok::<_, AppError>(InventoryListEnvelope {
            items,
            total,
            limit: clamp_limit(q.limit),
            offset: clamp_offset(q.offset),
        })
    }
    .await;
    match result {
        Ok(page) => Json(page).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Get one circuit group membership.
#[utoipa::path(get,path="/api/v1/inventory/circuit-group-assignments/{id}",tag="inventory",params(("id"=Uuid,Path)),responses((status=200,description="Circuit group assignment",body=CircuitGroupAssignment),(status="4XX",description="Rejected",body=crate::api::rest::error_mapping::ApiErrorResponse),(status="5XX",description="Failed",body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn get_circuit_group_assignment(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    auth: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let ctx = build_request_context(&rid, auth, &headers);
    let result = async {
        let id = parse_uuid(&id, "circuit_group_assignment_id")?;
        let visibility = assignment_read_visibility(&state, &ctx).await?;
        let labels = assignment_label_scopes(&state, &ctx).await?;
        load_masked(&state, id, &labels.scope(&visibility)).await
    }
    .await;
    match result {
        Ok(item) => Json(item).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Create a circuit group membership.
#[utoipa::path(post,path="/api/v1/inventory/circuit-group-assignments",tag="inventory",request_body=CircuitGroupAssignmentCreatePayload,responses((status=201,description="Created",body=CircuitGroupAssignment),(status="4XX",description="Rejected",body=crate::api::rest::error_mapping::ApiErrorResponse),(status="5XX",description="Failed",body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn create_circuit_group_assignment(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CircuitGroupAssignmentCreatePayload>,
) -> Response {
    let ctx = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let id = Uuid::now_v7();
        let CircuitGroupAssignmentCreatePayload {
            group_id,
            member,
            priority,
            tags,
            custom_fields,
        } = payload;
        // The create payload's custom-field document depends only on published
        // definitions, not on a stored row, so it is validated before the
        // transaction; the object and reference decisions are the canonical
        // authorizer's on the writer connection.
        let outcome = validate_and_split_custom_fields(
            &state,
            CONTENT_TYPE,
            custom_fields.map(serde_json::Value::Object),
            true,
        )
        .await?;
        let (custom_fields, intents) = match outcome {
            Some(outcome) => (Some(outcome.custom_field_data), outcome.secret_intents),
            None => (None, Vec::new()),
        };
        let inputs = state
            .services
            .custom_field_values
            .prepare_secret_intents(id, intents)?;
        let changes = CircuitGroupAssignmentChanges {
            group_id: Some(group_id),
            member: Some(member),
            priority: Some(priority),
            tags,
        };
        let mut access = MutationAccess::new(&state, &ctx);
        let item = state
            .repositories
            .circuit_group_assignments
            .create(id, &changes, custom_fields, inputs, &mut access)
            .await?;
        mask(&state, item).await
    }
    .await;
    match result {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Partially update membership references or metadata; null clears priority only.
#[utoipa::path(patch,path="/api/v1/inventory/circuit-group-assignments/{id}",tag="inventory",params(("id"=Uuid,Path)),request_body=CircuitGroupAssignmentPatchPayload,responses((status=200,description="Updated",body=CircuitGroupAssignment),(status="4XX",description="Rejected",body=crate::api::rest::error_mapping::ApiErrorResponse),(status="5XX",description="Failed",body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn patch_circuit_group_assignment(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<CircuitGroupAssignmentPatchPayload>,
) -> Response {
    let ctx = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let id = parse_uuid(&id, "circuit_group_assignment_id")?;
        // The custom-field payload is merged against the stored document inside
        // the write transaction: the repository takes the owner advisory, the row
        // lock and the `Update` decision first, then borrows the custom-field
        // service for the merge. The route reads no stored state.
        let changes = CircuitGroupAssignmentChanges {
            group_id: payload.group_id,
            member: payload.member,
            priority: payload.priority,
            tags: payload.tags,
        };
        let merge = RouteCustomFieldMerge { state: &state };
        let mut access = MutationAccess::new(&state, &ctx);
        let item = state
            .repositories
            .circuit_group_assignments
            .update(
                id,
                &changes,
                payload.custom_fields.map(serde_json::Value::Object),
                &merge,
                &mut access,
            )
            .await?
            .ok_or_else(|| AppError::NotFound("Circuit group assignment not found".into()))?;
        mask(&state, item).await
    }
    .await;
    match result {
        Ok(item) => Json(item).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a circuit group membership through the shared secret/reference lifecycle.
#[utoipa::path(delete,path="/api/v1/inventory/circuit-group-assignments/{id}",tag="inventory",params(("id"=Uuid,Path)),responses((status=204,description="Deleted"),(status="4XX",description="Rejected",body=crate::api::rest::error_mapping::ApiErrorResponse),(status="5XX",description="Failed",body=crate::api::rest::error_mapping::ApiErrorResponse)))]
pub async fn delete_circuit_group_assignment(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let ctx = build_request_context(&rid, Some(auth), &headers);
    let result = async {
        let id = parse_uuid(&id, "circuit_group_assignment_id")?;
        // Delete authority is decided inside the write transaction, on the
        // requested identity, before the shared guard and its replay. A missing
        // row keeps this endpoint's existing 404.
        let mut access = MutationAccess::new(&state, &ctx);
        state
            .repositories
            .circuit_group_assignments
            .delete(id, &mut access)
            .await
    }
    .await;
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => handle_app_error(project_inventory_delete_error(&state, &ctx, error).await),
    }
}
