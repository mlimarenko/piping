use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use uuid::Uuid;

use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::inventory::mutation_access::MutationAccess;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::VisibilityPredicate;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::VirtualMachineType;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    VIRTUAL_MACHINE_TYPE_COLUMNS, VirtualMachineTypeChanges, VirtualMachineTypeFilter,
    VirtualMachineTypeRepository,
};
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_uuids};
use piping_inventory_domain::shared::request_context::RequestContext;

use super::super::{
    BulkCreateRequest, BulkCreateResponse, InventoryListEnvelope,
    bump_host_config_cache_generation, masked_custom_fields, masked_custom_fields_page,
    parse_optional_uuid, parse_required_string, parse_uuid, push_bulk_error, require_bulk_items,
    validate_and_split_custom_fields,
};
use piping_inventory_domain::shared::pagination::{clamp_limit, clamp_offset};

use crate::api::rest::routes::custom_fields::CONTENT_TYPE_VIRTUAL_MACHINE_TYPE as CONTENT_TYPE;

#[derive(Debug, serde::Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct VirtualMachineTypeListQuery {
    /// Case-insensitive free-text search over the entity display fields.
    pub search: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub sort: Option<String>,
    pub order: Option<String>,
    /// Comma-separated default platform UUIDs; matches any (`IN`).
    pub default_platform_id: Option<String>,
    /// Comma-separated owner UUIDs; matches any (`IN`).
    pub owner_id: Option<String>,
}

/// PATCH retains omitted fields and clears explicitly null nullable defaults.
#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VirtualMachineTypePatchPayload {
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
        deserialize_with = "piping_contracts::nullable_patch::deserialize_nullable_patch"
    )]
    pub default_platform_id: Option<Option<Uuid>>,
    #[serde(
        default,
        deserialize_with = "piping_contracts::nullable_patch::deserialize_nullable_patch"
    )]
    #[schema(minimum = 0.01, maximum = 9999.99, multiple_of = 0.01)]
    pub default_vcpus: Option<Option<f64>>,
    #[serde(
        default,
        deserialize_with = "piping_contracts::nullable_patch::deserialize_nullable_patch"
    )]
    #[schema(minimum = 0)]
    pub default_memory: Option<Option<i32>>,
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
    #[schema(nullable = false)]
    pub custom_fields: Option<serde_json::Map<String, serde_json::Value>>,
}

impl From<VirtualMachineTypePatchPayload> for VirtualMachineTypeChanges {
    fn from(p: VirtualMachineTypePatchPayload) -> Self {
        Self {
            name: p.name,
            slug: p.slug,
            default_platform_id: p.default_platform_id,
            default_vcpus: p.default_vcpus,
            default_memory: p.default_memory,
            owner_id: p.owner_id,
            description: p.description,
            comments: p.comments,
            custom_fields: p.custom_fields.map(serde_json::Value::Object),
        }
    }
}

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VirtualMachineTypePayload {
    #[schema(min_length = 1, max_length = 100)]
    pub name: String,
    #[schema(min_length = 1, max_length = 100, pattern = "^[A-Za-z0-9_-]+$")]
    pub slug: String,
    pub default_platform_id: Option<String>,
    #[schema(minimum = 0.01, maximum = 9999.99, multiple_of = 0.01)]
    pub default_vcpus: Option<f64>,
    #[schema(minimum = 0)]
    pub default_memory: Option<i32>,
    pub owner_id: Option<Uuid>,
    #[schema(max_length = 200)]
    pub description: Option<String>,
    pub comments: Option<String>,
    pub custom_fields: Option<serde_json::Value>,
}

struct ParsedVirtualMachineType {
    name: String,
    slug: String,
    default_platform_id: Option<Uuid>,
    default_vcpus: Option<f64>,
    default_memory: Option<i32>,
}

/// Validate the create payload: required text, compute defaults, the optional
/// description limit and the `default_platform_id` identity. The platform and
/// owner references themselves are resolved and authorised on the writer's
/// transaction, not by a stale pre-read.
fn parse_virtual_machine_type_payload(
    payload: &VirtualMachineTypePayload,
) -> Result<ParsedVirtualMachineType, AppError> {
    let name = parse_required_string(&payload.name, "name")?;
    let slug = parse_required_string(&payload.slug, "slug")?;
    validate_type_scalars(&name, &slug, payload.default_vcpus, payload.default_memory)?;
    validate_description(payload.description.as_deref())?;
    let default_platform_id =
        parse_optional_uuid(payload.default_platform_id.clone(), "default_platform_id")?;
    Ok(ParsedVirtualMachineType {
        name,
        slug,
        default_platform_id,
        default_vcpus: payload.default_vcpus,
        default_memory: payload.default_memory,
    })
}

fn validate_description(description: Option<&str>) -> Result<(), AppError> {
    if description.is_some_and(|value| value.chars().count() > 200) {
        return Err(AppError::Validation(
            "description must be at most 200 characters".into(),
        ));
    }
    Ok(())
}

/// Validate and normalise only the fields this request supplies. An omitted
/// field keeps the stored value (and its earlier validation); an explicitly null
/// nullable default clears it.
fn normalize_type_changes(
    mut changes: VirtualMachineTypeChanges,
) -> Result<VirtualMachineTypeChanges, AppError> {
    if let Some(name) = changes.name.take() {
        let name = parse_required_string(&name, "name")?;
        validate_type_scalars(&name, "", None, None)?;
        changes.name = Some(name);
    }
    if let Some(slug) = changes.slug.take() {
        let slug = parse_required_string(&slug, "slug")?;
        validate_type_scalars("", &slug, None, None)?;
        changes.slug = Some(slug);
    }
    validate_compute_defaults(
        changes.default_vcpus.flatten(),
        changes.default_memory.flatten(),
    )?;
    validate_description(changes.description.as_deref())?;
    Ok(changes)
}

fn validate_type_scalars(
    name: &str,
    slug: &str,
    vcpus: Option<f64>,
    memory: Option<i32>,
) -> Result<(), AppError> {
    if name.chars().count() > 100
        || slug.len() > 100
        || !slug
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return Err(AppError::Validation("name and slug must be at most 100 characters; slug must contain only ASCII letters, digits, underscore or hyphen".into()));
    }
    validate_compute_defaults(vcpus, memory)
}

pub(super) fn validate_compute_defaults(
    vcpus: Option<f64>,
    memory: Option<i32>,
) -> Result<(), AppError> {
    if let Some(cpu) = vcpus {
        let scaled = cpu * 100.0;
        if !cpu.is_finite()
            || !(0.01..=9999.99).contains(&cpu)
            || cpu.to_bits() != (scaled.round() / 100.0).to_bits()
        {
            return Err(AppError::Validation(
                "vcpus must be between 0.01 and 9999.99 with at most two decimal places".into(),
            ));
        }
    }
    if memory.is_some_and(|value| value < 0) {
        return Err(AppError::Validation(
            "memory must be zero or greater".into(),
        ));
    }
    Ok(())
}

fn build_virtual_machine_type(
    id: Uuid,
    parsed: ParsedVirtualMachineType,
    payload: VirtualMachineTypePayload,
) -> VirtualMachineType {
    VirtualMachineType {
        id,
        name: parsed.name,
        slug: parsed.slug,
        default_platform_id: parsed.default_platform_id,
        default_vcpus: parsed.default_vcpus,
        default_memory: parsed.default_memory,
        owner_id: payload.owner_id,
        virtual_machine_count: 0,
        description: payload.description.unwrap_or_default(),
        comments: payload.comments.unwrap_or_default(),
        custom_fields: payload.custom_fields,
    }
}

async fn create_type_record(
    state: &AppState,
    payload: VirtualMachineTypePayload,
    virtual_machine_visibility: Option<VisibilityPredicate>,
    authorize: &mut MutationAccess<'_>,
) -> Result<VirtualMachineType, AppError> {
    let parsed = parse_virtual_machine_type_payload(&payload)?;
    let outcome =
        validate_and_split_custom_fields(state, CONTENT_TYPE, payload.custom_fields.clone(), true)
            .await?;
    let mut item = build_virtual_machine_type(Uuid::now_v7(), parsed, payload);
    let intents = if let Some(outcome) = outcome {
        item.custom_fields = Some(outcome.custom_field_data);
        outcome.secret_intents
    } else {
        Vec::new()
    };
    let inputs = state
        .services
        .custom_field_values
        .prepare_secret_intents(item.id, intents)?;
    let stored = state
        .repositories
        .virtual_machine_types
        .create(&item, inputs, virtual_machine_visibility, authorize)
        .await?;
    mask_type_record(state, stored).await
}

async fn mask_type_record(
    state: &AppState,
    mut item: VirtualMachineType,
) -> Result<VirtualMachineType, AppError> {
    item.custom_fields = Some(
        masked_custom_fields(
            state,
            CONTENT_TYPE,
            item.id,
            &item
                .custom_fields
                .clone()
                .unwrap_or(serde_json::Value::Null),
        )
        .await?,
    );
    Ok(item)
}

/// The typed Inventory row scope of one VM-type read. The type projection is the
/// closed `object_type` only (the registry declares no extra keys).
async fn vm_type_read_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    match crate::api::connection_target_visibility::resolve_typed_inventory_read_decision(
        state,
        context,
        "virtualization.virtualmachinetype",
        &[],
    )
    .await?
    {
        crate::api::connection_target_visibility::InventoryReadVisibility::NoGrant => {
            Err(AppError::Forbidden("Access denied".to_string()))
        }
        crate::api::connection_target_visibility::InventoryReadVisibility::Filtered(predicate) => {
            Ok((!predicate.is_always()).then_some(predicate))
        }
    }
}

/// Scope of the ATTACHED virtual machines the derived count may include. Uses the
/// shared Inventory + connection-target VM compiler; a caller with no VM read
/// grant counts zero children, while an unrestricted scope counts all.
async fn vm_type_child_visibility(
    state: &AppState,
    context: &RequestContext,
) -> Result<Option<VisibilityPredicate>, AppError> {
    use crate::api::connection_target_visibility::resolve_inventory_read_context;
    use crate::api::rest::routes::inventory::association_access::{
        HostVisibility, resolve_inventory_type_read_predicate,
    };
    let policy_context = resolve_inventory_read_context(state, context).await?;
    let mut host = HostVisibility::default();
    let predicate = resolve_inventory_type_read_predicate(
        state,
        context,
        &policy_context,
        &mut host,
        "virtualization.virtualmachine",
    )
    .await?;
    Ok((!predicate.is_always()).then_some(predicate))
}

/// List virtual machine types.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/virtual-machine-types",
    operation_id = "list_inventory_virtual_machine_types",
    tag = "inventory",
    params(VirtualMachineTypeListQuery),
    responses(
        (status = 200, description = "Virtual machine types", body = InventoryListEnvelope<VirtualMachineType>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_virtual_machine_types(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<VirtualMachineTypeListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        VIRTUAL_MACHINE_TYPE_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let resolved_limit = clamp_limit(query.limit);
    let default_platform_id =
        match parse_csv_uuids(query.default_platform_id.as_deref(), "default_platform_id") {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
    let owner_id = match parse_csv_uuids(query.owner_id.as_deref(), "owner_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let resolved_offset = clamp_offset(query.offset);
    let visibility = match vm_type_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let virtual_machine_visibility = match vm_type_child_visibility(&state, &request_context).await
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .virtual_machine_types
        .list_paginated(
            query.limit,
            query.offset,
            VirtualMachineTypeFilter {
                search: piping_inventory_domain::shared::list_query::search_pattern(
                    query.search.as_deref(),
                ),
                sort,
                default_platform_id,
                owner_id,
                visibility,
                virtual_machine_visibility,
            },
        )
        .await
    {
        Ok((mut items, total)) => {
            let inputs = items
                .iter()
                .map(|item| {
                    (
                        item.id,
                        item.custom_fields
                            .clone()
                            .unwrap_or(serde_json::Value::Null),
                    )
                })
                .collect();
            let masked = match masked_custom_fields_page(&state, CONTENT_TYPE, inputs).await {
                Ok(values) => values,
                Err(error) => return handle_app_error(error),
            };
            for (item, fields) in items.iter_mut().zip(masked) {
                item.custom_fields = Some(fields);
            }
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

/// Get a virtual machine type.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/virtual-machine-types/{id}",
    operation_id = "get_inventory_virtual_machine_type",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Virtual machine type ID"),
    ),
    responses(
        (status = 200, description = "Virtual machine type", body = VirtualMachineType),
        (status = 404, description = "Virtual machine type not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_virtual_machine_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let entity_id = match parse_uuid(&id, "virtual_machine_type_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let visibility = match vm_type_read_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let virtual_machine_visibility = match vm_type_child_visibility(&state, &request_context).await
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .repositories
        .virtual_machine_types
        .get_by_id(entity_id, visibility, virtual_machine_visibility)
        .await
    {
        Ok(Some(item)) => match mask_type_record(&state, item).await {
            Ok(item) => (StatusCode::OK, Json(item)).into_response(),
            Err(error) => handle_app_error(error),
        },
        Ok(None) => handle_app_error(AppError::NotFound(
            "Virtual machine type not found".to_string(),
        )),
        Err(error) => handle_app_error(error),
    }
}

/// Create a virtual machine type.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/virtual-machine-types",
    operation_id = "create_inventory_virtual_machine_type",
    tag = "inventory",
    request_body = VirtualMachineTypePayload,
    responses(
        (status = 201, description = "Virtual machine type created", body = VirtualMachineType),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_virtual_machine_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<VirtualMachineTypePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let virtual_machine_visibility = match vm_type_child_visibility(&state, &request_context).await
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut access = MutationAccess::new(&state, &request_context);
    match create_type_record(&state, payload, virtual_machine_visibility, &mut access).await {
        Ok(item) => {
            bump_host_config_cache_generation(&state).await;
            (StatusCode::CREATED, Json(item)).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Bulk-create virtual machine types.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/virtual-machine-types/bulk",
    operation_id = "bulk_create_inventory_virtual_machine_types",
    tag = "inventory",
    request_body = BulkCreateRequest<VirtualMachineTypePayload>,
    responses(
        (status = 200, description = "Bulk virtual machine type create result", body = BulkCreateResponse<VirtualMachineType>),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn bulk_create_virtual_machine_types(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(request): EnvelopeJson<BulkCreateRequest<VirtualMachineTypePayload>>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);

    let items = match require_bulk_items(request.items) {
        Ok(items) => items,
        Err(error) => return handle_app_error(error),
    };
    let virtual_machine_visibility = match vm_type_child_visibility(&state, &request_context).await
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let mut access = MutationAccess::new(&state, &request_context);
    let mut created = Vec::new();
    let mut errors = Vec::new();

    for (index, payload) in items.into_iter().enumerate() {
        match create_type_record(
            &state,
            payload,
            virtual_machine_visibility.clone(),
            &mut access,
        )
        .await
        {
            Ok(item) => created.push(item),
            Err(error) => push_bulk_error(&mut errors, index, error),
        }
    }

    if !created.is_empty() {
        bump_host_config_cache_generation(&state).await;
    }

    (StatusCode::OK, Json(BulkCreateResponse { created, errors })).into_response()
}

/// Update a virtual machine type.
#[utoipa::path(
    put,
    path = "/api/v1/inventory/virtual-machine-types/{id}",
    operation_id = "update_inventory_virtual_machine_type",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Virtual machine type ID"),
    ),
    request_body = VirtualMachineTypePayload,
    responses(
        (status = 200, description = "Virtual machine type updated", body = VirtualMachineType),
        (status = 404, description = "Virtual machine type not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 400, description = "Bad request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_virtual_machine_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    EnvelopeJson(payload): EnvelopeJson<VirtualMachineTypePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let entity_id = match parse_uuid(&id, "virtual_machine_type_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let default_platform_id =
        match parse_optional_uuid(payload.default_platform_id, "default_platform_id") {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
    let changes = VirtualMachineTypeChanges {
        name: Some(payload.name),
        slug: Some(payload.slug),
        default_platform_id: Some(default_platform_id),
        default_vcpus: Some(payload.default_vcpus),
        default_memory: Some(payload.default_memory),
        owner_id: Some(payload.owner_id),
        description: Some(payload.description.unwrap_or_default()),
        comments: Some(payload.comments.unwrap_or_default()),
        custom_fields: payload.custom_fields,
    };
    let changes = match normalize_type_changes(changes) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let virtual_machine_visibility = match vm_type_child_visibility(&state, &request_context).await
    {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut access = MutationAccess::new(&state, &request_context);
    match patch_type_record(
        &state,
        entity_id,
        changes,
        virtual_machine_visibility,
        &mut access,
    )
    .await
    {
        Ok(item) => {
            bump_host_config_cache_generation(&state).await;
            (StatusCode::OK, Json(item)).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Update a virtual machine type's fields.
#[utoipa::path(
    patch, path = "/api/v1/inventory/virtual-machine-types/{id}",
    operation_id = "patch_inventory_virtual_machine_type", tag = "inventory",
    params(("id" = Uuid, Path, description = "Virtual machine type ID")),
    request_body = VirtualMachineTypePatchPayload,
    responses(
        (status = 200, description = "Virtual machine type updated", body = VirtualMachineType),
        (status = "4XX", description = "Rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Failed", body = crate::api::rest::error_mapping::ApiErrorResponse)
    )
)]
pub async fn patch_virtual_machine_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<VirtualMachineTypePatchPayload>,
) -> impl IntoResponse {
    let ctx = build_request_context(&request_id, Some(auth_context), &headers);
    let changes: VirtualMachineTypeChanges = payload.into();
    let changes = match normalize_type_changes(changes) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let virtual_machine_visibility = match vm_type_child_visibility(&state, &ctx).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut access = MutationAccess::new(&state, &ctx);
    match patch_type_record(&state, id, changes, virtual_machine_visibility, &mut access).await {
        Ok(item) => {
            bump_host_config_cache_generation(&state).await;
            (StatusCode::OK, Json(item)).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Persist one partial type update. The writer locks the stored row, applies the
/// supplied changes to it and authorizes the stored original and the effective
/// row on the write transaction; the returned row is what was persisted, with its
/// derived child count scoped by the same VM visibility a read would apply.
async fn patch_type_record(
    state: &AppState,
    id: Uuid,
    changes: VirtualMachineTypeChanges,
    virtual_machine_visibility: Option<VisibilityPredicate>,
    authorize: &mut MutationAccess<'_>,
) -> Result<VirtualMachineType, AppError> {
    let outcome =
        validate_and_split_custom_fields(state, CONTENT_TYPE, changes.custom_fields.clone(), false)
            .await?;
    let mut changes = changes;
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
    let stored = state
        .repositories
        .virtual_machine_types
        .update(id, &changes, inputs, virtual_machine_visibility, authorize)
        .await?;
    mask_type_record(state, stored).await
}

/// Delete a virtual machine type.
#[utoipa::path(
    delete,
    path = "/api/v1/inventory/virtual-machine-types/{id}",
    operation_id = "delete_inventory_virtual_machine_type",
    tag = "inventory",
    params(
        ("id" = String, Path, description = "Virtual machine type ID"),
    ),
    responses(
        (status = 204, description = "Virtual machine type deleted"),
        (status = 404, description = "Not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 409, description = "Virtual machine type is in use", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_virtual_machine_type(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let entity_id = match parse_uuid(&id, "virtual_machine_type_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let mut access = MutationAccess::new(&state, &request_context);
    match state
        .repositories
        .virtual_machine_types
        .delete(entity_id, &mut access)
        .await
    {
        Ok(()) => {
            bump_host_config_cache_generation(&state).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => handle_app_error(
            crate::api::rest::request_context::project_inventory_delete_error(
                &state,
                &request_context,
                error,
            )
            .await,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_reject_numeric_loss_and_invalid_slugs() {
        for value in [
            0.0,
            -1.0,
            0.015,
            1.2300000001,
            10000.0,
            f64::INFINITY,
            f64::NAN,
        ] {
            assert!(validate_type_scalars("Type", "type", Some(value), None).is_err());
        }
        for value in [0.01, 0.25, 0.29, 1.23, 9999.99] {
            assert!(validate_type_scalars("Type", "type", Some(value), Some(0)).is_ok());
        }
        assert!(validate_type_scalars("Type", "bad slug", None, None).is_err());
        assert!(validate_type_scalars("Type", "type", None, Some(-1)).is_err());
        assert!(
            serde_json::from_value::<VirtualMachineTypePayload>(
                serde_json::json!({"name":"Type","slug":"type","unknown":1})
            )
            .is_err()
        );
    }

    #[test]
    fn patches_distinguish_omitted_nullable_fields_and_reject_null_text()
    -> Result<(), serde_json::Error> {
        let omitted: VirtualMachineTypePatchPayload =
            serde_json::from_value(serde_json::json!({}))?;
        assert_eq!(omitted.default_vcpus, None);
        let clear: VirtualMachineTypePatchPayload =
            serde_json::from_value(serde_json::json!({"default_vcpus":null,"owner_id":null}))?;
        assert_eq!(clear.default_vcpus, Some(None));
        assert_eq!(clear.owner_id, Some(None));
        let value: VirtualMachineTypePatchPayload =
            serde_json::from_value(serde_json::json!({"default_vcpus":0.25}))?;
        assert_eq!(value.default_vcpus, Some(Some(0.25)));
        for field in ["name", "slug", "description", "comments", "custom_fields"] {
            assert!(
                serde_json::from_value::<VirtualMachineTypePatchPayload>(
                    serde_json::json!({field:null})
                )
                .is_err()
            );
        }
        assert!(
            serde_json::from_value::<VirtualMachineTypePatchPayload>(
                serde_json::json!({"unknown":true})
            )
            .is_err()
        );
        Ok(())
    }
}
