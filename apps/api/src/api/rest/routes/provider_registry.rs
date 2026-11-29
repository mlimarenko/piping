use std::collections::{BTreeMap, BTreeSet};

use axum::{
    Extension, Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::Serialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::permission_helpers::ensure_access;
use crate::api::rest::envelope_extractors::Path;
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::validation::parse_uuid;
use crate::api::sync_helpers::{
    build_registry_for_provider, invalidate_netbox_registry_cache_for_provider,
    local_inventory_catalog, refresh_netbox_registry_for_provider,
};
use crate::app::AppState;
use crate::contexts::sync::domain::{
    AccessGrant, CapabilityGrant, InventoryEntity, Provider, ProviderType, ScalarType,
    SourceCatalogue, SourceCoverage, SourceEntity, SourceFieldSchema, SourceOperation,
    SourceResourceSchema, SourceValueSchema, credential_grant_for, piping_policy_grant,
};
use crate::contexts::sync::infrastructure::providers::catalogue_from_registry;
use crate::integrations::netbox::NetboxResourceRegistry;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::AppError;

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SourceResourceCapability {
    pub entity: crate::contexts::sync::domain::SourceEntity,
    pub operations: Vec<crate::contexts::sync::domain::SourceOperation>,
    pub fields: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SourceCatalogueResponse {
    pub catalogue: crate::contexts::sync::domain::SourceCatalogue,
    /// Effective support for the requested direction after intersecting the
    /// adapter, this connection's credential and Piping policy. The engine
    /// re-evaluates the same intersection with the active rule's field set.
    pub capabilities: Vec<SourceResourceCapability>,
    pub rule_applied: bool,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SourceCatalogueResourceResponse {
    pub resource: crate::contexts::sync::domain::SourceResourceSchema,
}

#[derive(Debug, Default, serde::Deserialize, utoipa::IntoParams)]
pub struct SourceCatalogueQuery {
    /// One of `pull`, `push`, `bidirectional`. Defaults to `pull`.
    pub direction: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RegistryRefreshResponse {
    pub refreshed: bool,
    pub resource_count: usize,
}

/// List the provider's neutral source catalogue.
#[utoipa::path(
    get,
    path = "/api/v1/providers/{id}/source-catalogue",
    tag = "provider-registry",
    params(
        ("id" = String, Path, description = "Provider id"),
        SourceCatalogueQuery,
    ),
    responses(
        (status = 200, description = "Neutral source catalogue", body = SourceCatalogueResponse),
        (status = "4XX", description = "Source catalogue request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Source catalogue request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_source_catalogue(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(provider_id): Path<String>,
    Query(query): Query<SourceCatalogueQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Read,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }
    let provider_id = match parse_uuid(&provider_id, "provider_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let provider = match load_provider(&state, provider_id).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let catalogue = match build_source_catalogue(&state, &provider).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let remote_writes = match parse_catalogue_direction(query.direction.as_deref()) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let capabilities = match effective_capabilities(&provider, &catalogue, remote_writes) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    (
        StatusCode::OK,
        Json(SourceCatalogueResponse {
            catalogue,
            capabilities,
            rule_applied: false,
        }),
    )
        .into_response()
}

/// Get one resource declaration from the provider's neutral source catalogue.
#[utoipa::path(
    get,
    path = "/api/v1/providers/{id}/source-catalogue/{entity}",
    tag = "provider-registry",
    params(
        ("id" = String, Path, description = "Provider id"),
        ("entity" = String, Path, description = "Canonical source entity, e.g. dcim.sites"),
    ),
    responses(
        (status = 200, description = "Neutral source resource declaration", body = SourceCatalogueResourceResponse),
        (status = 404, description = "Source resource not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Source catalogue request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Source catalogue request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_source_catalogue_resource(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path((provider_id, entity)): Path<(String, String)>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Read,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }
    let provider_id = match parse_uuid(&provider_id, "provider_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let provider = match load_provider(&state, provider_id).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let entity = match crate::contexts::sync::domain::SourceEntity::new(&entity) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let catalogue = match build_source_catalogue(&state, &provider).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match catalogue.resource(&entity) {
        Some(resource) => (
            StatusCode::OK,
            Json(SourceCatalogueResourceResponse {
                resource: resource.clone(),
            }),
        )
            .into_response(),
        None => handle_app_error(AppError::NotFound("Source resource not found".to_string())),
    }
}

/// Refresh the provider registry.
#[utoipa::path(
    post,
    path = "/api/v1/providers/{id}/registry/refresh",
    tag = "provider-registry",
    params(
        ("id" = String, Path, description = "Provider id"),
    ),
    responses(
        (status = 200, description = "Registry refreshed", body = RegistryRefreshResponse),
        (status = "4XX", description = "Registry refresh request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Registry refresh failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn refresh_registry(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(provider_id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Execute,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }
    let provider_id = match parse_uuid(&provider_id, "provider_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let provider = match load_provider(&state, provider_id).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    // Custom providers have no remote schema to refresh.
    if provider.provider_type == ProviderType::Custom {
        return (
            StatusCode::OK,
            Json(RegistryRefreshResponse {
                refreshed: false,
                resource_count: 0,
            }),
        )
            .into_response();
    }
    let registry = match refresh_netbox_registry_for_provider(&state, &provider).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let count = registry.list_resources().len();
    (
        StatusCode::OK,
        Json(RegistryRefreshResponse {
            refreshed: true,
            resource_count: count,
        }),
    )
        .into_response()
}

/// Invalidate the provider-registry cache.
#[utoipa::path(
    post,
    path = "/api/v1/providers/{id}/registry/invalidate",
    tag = "provider-registry",
    params(
        ("id" = String, Path, description = "Provider id"),
    ),
    responses(
        (status = 204, description = "Registry cache invalidated"),
        (status = "4XX", description = "Registry invalidation request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Registry invalidation failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn invalidate_registry(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(provider_id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Execute,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }
    let provider_id = match parse_uuid(&provider_id, "provider_id") {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let provider = match load_provider(&state, provider_id).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    // Custom providers have no cached schema to invalidate.
    if provider.provider_type == ProviderType::Custom {
        return StatusCode::NO_CONTENT.into_response();
    }
    if let Err(error) = invalidate_netbox_registry_cache_for_provider(&state, &provider).await {
        return handle_app_error(error);
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn load_provider(state: &AppState, provider_id: Uuid) -> Result<Provider, AppError> {
    let service = state.services.sync_queries.clone();
    service
        .get_provider(provider_id)
        .await?
        .ok_or_else(|| AppError::NotFound("Provider not found".to_string()))
}

/// Build the neutral catalogue for one connection.
///
/// A custom provider exposes no discoverable schema, so its catalogue is empty
/// with `unknown` coverage instead of inventing resources.
async fn build_source_catalogue(
    state: &AppState,
    provider: &Provider,
) -> Result<SourceCatalogue, AppError> {
    if provider.provider_type == ProviderType::Custom {
        return Ok(SourceCatalogue {
            resources: Vec::new(),
            coverage: SourceCoverage::Unknown,
        });
    }
    let registry = build_registry_for_provider(state, provider).await?;
    let catalog = local_inventory_catalog(state)?;
    let approved: Vec<SourceEntity> = catalog
        .resources()
        .into_iter()
        .map(|resource| resource.source_entity)
        .collect();
    catalogue_from_registry(&registry, &approved)
}

fn parse_catalogue_direction(direction: Option<&str>) -> Result<bool, AppError> {
    match direction.unwrap_or("pull") {
        "pull" => Ok(false),
        "push" | "bidirectional" => Ok(true),
        other => Err(AppError::Validation(format!(
            "unknown catalogue direction '{other}'"
        ))),
    }
}

/// Effective support for the requested direction, before a rule narrows it.
fn effective_capabilities(
    provider: &Provider,
    catalogue: &SourceCatalogue,
    remote_writes: bool,
) -> Result<Vec<SourceResourceCapability>, AppError> {
    let credential = credential_grant_for(
        &catalogue.resources,
        remote_writes && provider.allows_remote_writes(),
    );
    let policy = piping_policy_grant(&catalogue.resources);
    let mut capabilities = Vec::with_capacity(catalogue.resources.len());
    for resource in &catalogue.resources {
        let mut operations = vec![SourceOperation::ReadOne, SourceOperation::ReadPage];
        if remote_writes {
            operations.extend([
                SourceOperation::Create,
                SourceOperation::Update,
                SourceOperation::Delete,
            ]);
        }
        let fields: Vec<String> = resource
            .fields
            .iter()
            .map(|field| field.name.clone())
            .collect();
        let rule = CapabilityGrant::new(AccessGrant::known(operations), AccessGrant::known(fields));
        let capability = resource.effective_capability(&credential, &rule, &policy)?;
        capabilities.push(SourceResourceCapability {
            entity: resource.entity.clone(),
            operations: capability.operations().iter().copied().collect(),
            fields: capability.fields().iter().cloned().collect(),
        });
    }
    Ok(capabilities)
}

pub(super) fn ensure_sample_model_approved(
    state: &AppState,
    entity: &SourceEntity,
) -> Result<(), AppError> {
    if entity.as_str() == InventoryEntity::PortTemplateMapping.source_key() {
        return Err(AppError::Validation(
            "model is a derived entity, not a direct NetBox collection".into(),
        ));
    }
    if local_inventory_catalog(state)?
        .resources()
        .iter()
        .any(|resource| resource.source_entity == *entity)
    {
        Ok(())
    } else {
        Err(AppError::Validation(
            "model is not in the approved inventory catalogue".into(),
        ))
    }
}

const SAMPLE_SHAPE_NODE_LIMIT: usize = 4096;
const SAMPLE_ASSERTION_BYTE_LIMIT: usize = 256 * 1024;

struct SampleProofBudget {
    nodes: usize,
    assertion_bytes: usize,
}

#[derive(Debug)]
enum SampleKind<'a> {
    Scalar(ScalarType),
    Object(BTreeMap<&'a str, SampleField<'a>>),
    Array(Box<SampleField<'a>>),
}

#[derive(Debug)]
struct SampleField<'a> {
    nullable: bool,
    kind: SampleKind<'a>,
    assertions: Option<jsonschema::Validator>,
}

impl SampleField<'_> {
    fn source_value(&self) -> SourceValueSchema {
        match &self.kind {
            SampleKind::Scalar(scalar) => SourceValueSchema::Scalar { scalar: *scalar },
            SampleKind::Object(_) => SourceValueSchema::Object,
            SampleKind::Array(item) => SourceValueSchema::Array {
                items: Some(Box::new(item.source_value())),
            },
        }
    }
}

/// A projection built from a single collection's declared LIST response.
#[derive(Debug)]
pub(super) struct SampleProjection<'a> {
    record: SampleField<'a>,
}

impl SampleProjection<'_> {
    pub(super) fn project(&self, record: Value) -> Result<Value, AppError> {
        match project_sample_value(&record, &self.record) {
            Some(Value::Object(output)) if !output.is_empty() => Ok(Value::Object(output)),
            _ => Err(AppError::Validation(
                "sample record has no proved readable values".into(),
            )),
        }
    }
}

fn project_sample_object(
    input: &Map<String, Value>,
    fields: &BTreeMap<&str, SampleField<'_>>,
) -> Map<String, Value> {
    fields
        .iter()
        .filter_map(|(&name, field)| {
            let value = input.get(name)?;
            project_sample_value(value, field).map(|value| (name.to_owned(), value))
        })
        .collect()
}

fn project_sample_value(value: &Value, field: &SampleField<'_>) -> Option<Value> {
    if field
        .assertions
        .as_ref()
        .is_some_and(|guard| !guard.is_valid(value))
    {
        return None;
    }
    if value.is_null() {
        return field.nullable.then_some(Value::Null);
    }
    match &field.kind {
        SampleKind::Scalar(scalar) => {
            let matches = match scalar {
                ScalarType::Text => value.is_string(),
                ScalarType::Integer => value.as_i64().is_some() || value.as_u64().is_some(),
                ScalarType::Number => value.is_number(),
                ScalarType::Boolean => value.is_boolean(),
            };
            matches.then(|| value.clone())
        }
        SampleKind::Object(fields) => {
            let input = value.as_object()?;
            let output = project_sample_object(input, fields);
            (input.is_empty() || !output.is_empty()).then_some(Value::Object(output))
        }
        SampleKind::Array(item) => {
            let values = value.as_array()?;
            values
                .iter()
                .map(|value| project_sample_value(value, item))
                .collect::<Option<Vec<_>>>()
                .map(Value::Array)
        }
    }
}

fn sample_field<'a>(
    registry: &'a NetboxResourceRegistry,
    schema: &'a Value,
    depth: usize,
    budget: &mut SampleProofBudget,
) -> Option<SampleField<'a>> {
    if depth >= 32 || budget.nodes == 0 {
        return None;
    }
    budget.nodes -= 1;
    let (object, nullable) = registry.sample_read_schema(schema)?;
    let assertions = registry.sample_value_guard(object, &mut budget.assertion_bytes)?;
    let kind = match object.get("type")?.as_str()? {
        "string" => SampleKind::Scalar(ScalarType::Text),
        "integer" => SampleKind::Scalar(ScalarType::Integer),
        "number" => SampleKind::Scalar(ScalarType::Number),
        "boolean" => SampleKind::Scalar(ScalarType::Boolean),
        "object" => {
            let properties = object.get("properties").and_then(Value::as_object);
            let mut fields = BTreeMap::new();
            for (name, schema) in properties.into_iter().flatten() {
                if budget.nodes == 0 {
                    break;
                }
                if let Some(field) = sample_field(registry, schema, depth + 1, budget) {
                    fields.insert(name.as_str(), field);
                }
            }
            SampleKind::Object(fields)
        }
        "array" => SampleKind::Array(Box::new(sample_field(
            registry,
            object.get("items")?,
            depth + 1,
            budget,
        )?)),
        _ => return None,
    };
    Some(SampleField {
        nullable,
        kind,
        assertions,
    })
}

pub(super) fn sample_projection<'a>(
    provider: &Provider,
    entity: &SourceEntity,
    registry: &'a NetboxResourceRegistry,
) -> Result<SampleProjection<'a>, AppError> {
    let schema = registry
        .sample_list_items_schema(entity.as_str())
        .ok_or_else(|| {
            AppError::Validation("model has no proved paginated list response".into())
        })?;
    // Repeated component references can expand much faster than the schema document.
    let mut budget = SampleProofBudget {
        nodes: SAMPLE_SHAPE_NODE_LIMIT,
        assertion_bytes: SAMPLE_ASSERTION_BYTE_LIMIT,
    };
    let mut root = sample_field(registry, schema, 0, &mut budget)
        .ok_or_else(|| AppError::Validation("model has no proved readable list record".into()))?;
    let SampleKind::Object(fields) = &mut root.kind else {
        return Err(AppError::Validation("list record is not an object".into()));
    };
    // Keep the same grant intersection, for only the operation and fields
    // proved by this LIST. The general catalogue describes authoring, not this reply.
    let catalogue = SourceCatalogue {
        coverage: SourceCoverage::Partial,
        resources: vec![SourceResourceSchema {
            entity: entity.clone(),
            operations: BTreeSet::from([SourceOperation::ReadPage]),
            unmapped_operations: BTreeSet::new(),
            fields: fields
                .iter()
                .map(|(&name, field)| SourceFieldSchema {
                    name: name.to_owned(),
                    value: field.source_value(),
                    required: false,
                    nullable: field.nullable,
                    read_only: true,
                    constraints: Default::default(),
                    unit: None,
                    description: String::new(),
                })
                .collect(),
            event_model: None,
        }],
    };
    let capability = effective_capabilities(provider, &catalogue, false)?
        .into_iter()
        .find(|capability| &capability.entity == entity)
        .ok_or_else(|| AppError::NotFound("source entity not declared".into()))?;
    if !capability.operations.contains(&SourceOperation::ReadPage) {
        return Err(AppError::Forbidden(
            "source entity does not admit read-page".into(),
        ));
    }
    let allowed: BTreeSet<_> = capability.fields.iter().map(String::as_str).collect();
    fields.retain(|name, _| allowed.contains(name));
    if fields.is_empty() {
        return Err(AppError::Forbidden(
            "source entity exposes no proved readable field".into(),
        ));
    }
    Ok(SampleProjection { record: root })
}

#[cfg(test)]
mod sample_tests {
    use super::*;
    use serde_json::json;

    fn provider() -> Provider {
        Provider {
            id: Uuid::nil(),
            domain_id: Uuid::nil(),
            name: "test".into(),
            provider_type: ProviderType::Netbox,
            config: json!({}),
            is_enabled: true,
        }
    }

    fn schema() -> Value {
        json!({
            "paths": {
                "/api/dcim/sites/": {
                    "get": {"responses": {"200": {"content": {"application/json": {
                        "schema": {"$ref": "#/components/schemas/Page"}
                    }}}}}
                },
                "/api/dcim/sites/{id}/": {
                    "get": {"responses": {"200": {"content": {"application/json": {
                        "schema": {"$ref": "#/components/schemas/Detail"}
                    }}}}}
                }
            },
            "components": {"schemas": {
                "Page": {"type": "object", "properties": {
                    "count": {"type": "integer"},
                    "next": {"type": "string", "nullable": true},
                    "previous": {"type": "string", "nullable": true},
                    "results": {"type": "array", "items": {"$ref": "#/components/schemas/Item"}}
                }},
                "Item": {"type": "object", "properties": {
                    "name": {"type": "string"},
                    "status": {"type": "string", "nullable": true},
                    "region": {"allOf": [{"$ref": "#/components/schemas/Brief"}]},
                    "secret": {"allOf": [{"type": "string", "writeOnly": true}]},
                    "unknown": {},
                    "unresolved": {"$ref": "#/components/schemas/Missing"},
                    "number": {"type": "integer"}
                }},
                "Brief": {"type": "object", "properties": {
                    "id": {"type": "integer"},
                    "name": {"type": "string"},
                    "secret": {"type": "string", "writeOnly": true}
                }},
                "Detail": {"type": "object", "properties": {
                    "name": {"type": "string"},
                    "status": {"type": "string"},
                    "region": {"type": "object"},
                    "secret": {"type": "string"},
                    "unknown": {"type": "string"},
                    "number": {"type": "integer"},
                    "detail_only": {"type": "string"}
                }}
            }}
        })
    }

    fn registry(schema: Value) -> NetboxResourceRegistry {
        NetboxResourceRegistry::from_schema(schema).expect("schema with paths")
    }

    fn projection(registry: &NetboxResourceRegistry) -> Result<SampleProjection<'_>, AppError> {
        sample_projection(&provider(), &SourceEntity::new("dcim.sites")?, registry)
    }

    #[test]
    fn list_projection_keeps_only_proved_values() {
        let registry = registry(schema());
        let projection = projection(&registry).expect("list projection");
        let actual = projection
            .project(json!({
                "name": "site",
                "status": null,
                "region": {"id": 7, "name": "north", "secret": "hidden", "extra": 1},
                "secret": "hidden",
                "unknown": "hidden",
                "unresolved": "hidden",
                "number": "wrong type",
                "detail_only": "hidden"
            }))
            .expect("readable values");
        assert!(
            actual == json!({"name": "site", "status": null, "region": {"id": 7, "name": "north"}})
        );
        assert!(
            projection
                .project(json!({"detail_only": "hidden"}))
                .is_err()
        );
        assert!(projection.project(json!([])).is_err());
    }

    #[test]
    fn list_projection_enforces_enums_and_supported_value_constraints() {
        let mut doc = schema();
        let fields = &mut doc["components"]["schemas"]["Item"]["properties"];
        fields["status"] = json!({"type": "string", "nullable": true, "enum": ["active", null]});
        fields["name"] = json!({"type": "string", "maxLength": 8, "pattern": "^[a-z-]+$"});
        fields["number"] = json!({"type": "integer", "minimum": 0, "exclusiveMinimum": true});
        fields["unsupported"] = json!({"type": "string", "pattern": "(?<=!)site"});
        let registry = registry(doc);
        let projection = projection(&registry).expect("readable list record");

        for (input, expected) in [
            (
                json!({"name": "site-a", "status": "active", "number": 1}),
                json!({"name": "site-a", "status": "active", "number": 1}),
            ),
            (
                json!({"name": "site-a", "status": "out-of-enum", "number": 0, "unsupported": "!site"}),
                json!({"name": "site-a"}),
            ),
            (
                json!({"name": "SITE", "status": null}),
                json!({"status": null}),
            ),
            (
                json!({"name": "too-long-a", "status": "active"}),
                json!({"status": "active"}),
            ),
        ] {
            assert!(projection.project(input).expect("readable values") == expected);
        }
    }

    #[test]
    fn list_projection_distinguishes_empty_objects_from_filtered_or_incomplete_objects() {
        let optional = registry(schema());
        let optional = projection(&optional).expect("optional nested properties");
        assert!(
            optional
                .project(json!({"region": {}}))
                .expect("genuinely empty relation")
                == json!({"region": {}})
        );
        assert!(
            optional
                .project(json!({"name": "site", "region": {"secret": "hidden"}}))
                .expect("readable sibling")
                == json!({"name": "site"})
        );
        assert!(
            optional
                .project(json!({"region": {"secret": "hidden"}}))
                .is_err()
        );

        let mut doc = schema();
        let schemas = &mut doc["components"]["schemas"];
        schemas["WriteOnlyText"] = json!({"type": "string", "writeOnly": true});
        schemas["Brief"]["required"] = json!(["id", "secret"]);
        schemas["Brief"]["additionalProperties"] = json!(false);
        schemas["Item"]["properties"]["private_note"] =
            json!({"$ref": "#/components/schemas/WriteOnlyText"});
        schemas["Item"]["required"] = json!(["name", "secret", "private_note"]);
        schemas["Item"]["additionalProperties"] = json!(false);
        let required = registry(doc);
        let required = projection(&required).expect("required members are declared");
        for region in [
            json!({}),
            json!({"name": "north"}),
            json!({"id": 7, "unknown": 1}),
        ] {
            assert!(
                required
                    .project(json!({"name": "site", "region": region}))
                    .expect("readable sibling")
                    == json!({"name": "site"})
            );
        }
        assert!(required.project(json!({"region": {"id": 7}})).is_err());
        for input in [
            json!({"name": "site", "region": {"id": 7}}),
            json!({
                "name": "site",
                "region": {"id": 7, "secret": "hidden"},
                "secret": "hidden",
                "private_note": "hidden"
            }),
        ] {
            assert!(
                required
                    .project(input)
                    .expect("required readable members are present")
                    == json!({"name": "site", "region": {"id": 7}})
            );
        }

        let mut doc = schema();
        let item = &mut doc["components"]["schemas"]["Item"];
        item["required"] = json!(["unresolved", "ambiguous"]);
        item["properties"]["unresolved"] =
            json!({"allOf": [{"$ref": "#/components/schemas/Missing"}], "writeOnly": true});
        item["properties"]["ambiguous"] =
            json!({"allOf": [{"type": "string"}, {"type": "number"}], "writeOnly": true});
        let unproved = registry(doc);
        let unproved = projection(&unproved).expect("other readable members");
        assert!(
            unproved
                .project(json!({"name": "site", "unresolved": "ignored"}))
                .is_err()
        );
        assert!(
            unproved
                .project(json!({"name": "site", "ambiguous": "ignored"}))
                .is_err()
        );
        assert!(
            unproved
                .project(json!({"name": "site", "unresolved": "ignored", "ambiguous": "ignored"}))
                .expect("only the proved sibling is retained")
                == json!({"name": "site"})
        );
    }

    #[test]
    fn rejects_unproved_list_responses_and_action_paths() {
        for response in [
            json!({"type": "array", "items": {"$ref": "#/components/schemas/Item"}}),
            json!({"type": "object", "properties": {"results": {"type": "array"}}}),
            json!({"$ref": "#/components/schemas/Missing"}),
        ] {
            let mut doc = schema();
            doc["paths"]["/api/dcim/sites/"]["get"]["responses"]["200"]["content"]["application/json"]
                ["schema"] = response;
            assert!(projection(&registry(doc)).is_err());
        }
        let mut doc = schema();
        let paths = doc["paths"].as_object_mut().expect("paths");
        let list = paths.remove("/api/dcim/sites/").expect("list");
        paths.insert("/api/dcim/sites/actions/".into(), list);
        assert!(projection(&registry(doc)).is_err());
    }

    #[test]
    fn rejects_non_200_or_non_json_and_ambiguous_composition() {
        let mut doc = schema();
        let responses = doc["paths"]["/api/dcim/sites/"]["get"]["responses"]
            .as_object_mut()
            .expect("responses");
        let response = responses.remove("200").expect("response");
        responses.insert("201".into(), response);
        assert!(projection(&registry(doc)).is_err());

        let mut doc = schema();
        let content = doc["paths"]["/api/dcim/sites/"]["get"]["responses"]["200"]["content"]
            .as_object_mut()
            .expect("content");
        let response = content.remove("application/json").expect("json");
        content.insert("text/json".into(), response);
        assert!(projection(&registry(doc)).is_err());

        let mut doc = schema();
        doc["components"]["schemas"]["Item"]["properties"]["name"] =
            json!({"allOf": [{"type": "string"}, {"type": "string", "writeOnly": true}]});
        let registry = registry(doc);
        let projection = projection(&registry).expect("other readable fields");
        assert!(projection.project(json!({"name": "hidden"})).is_err());
    }
}
