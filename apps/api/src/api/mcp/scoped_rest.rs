//! Scoped REST tool calls, RBAC prechecks and endpoint projection, split out of `mcp.rs`.
//!
//! Moved verbatim; behaviour is unchanged.

use super::*;

use crate::api::rest::routes::secret_fields::{
    MCP_DENIED_SECRET_FIELD_CONSUMER_TYPES, SecretFieldCall, secret_field_authority_catalog_json,
};

pub(super) fn method_from_str(method: &str) -> Result<Method, String> {
    match method.trim().to_ascii_uppercase().as_str() {
        "GET" => Ok(Method::GET),
        "POST" => Ok(Method::POST),
        "PUT" => Ok(Method::PUT),
        "PATCH" => Ok(Method::PATCH),
        "DELETE" => Ok(Method::DELETE),
        _ => Err(format!("Unsupported REST method '{method}'")),
    }
}

pub(super) fn action_key(action: &Action) -> &'static str {
    action.as_str()
}

/// One resource-id reading for both tool and endpoint catalogs.
fn resource_id_from_source(
    source: ResourceIdSource,
    arguments: &Value,
) -> Result<Option<String>, String> {
    match source {
        ResourceIdSource::None => Ok(None),
        ResourceIdSource::PathParam { key, prefix } => {
            let raw = path_param(arguments, key)
                .ok_or_else(|| format!("Missing required path parameter '{key}'"))?;
            Ok(Some(format!("{prefix}{raw}")))
        }
        ResourceIdSource::PathParamUuid { key, prefix } => {
            let raw = path_param(arguments, key)
                .ok_or_else(|| format!("Missing required path parameter '{key}'"))?;
            let uuid = Uuid::parse_str(raw)
                .map_err(|_| format!("Path parameter '{key}' is not a UUID"))?;
            Ok(Some(format!("{prefix}{uuid}")))
        }
        ResourceIdSource::QueryParam { key, prefix } => {
            let raw = query_param(arguments, key)
                .ok_or_else(|| format!("Missing required query parameter '{key}'"))?;
            Ok(Some(format!("{prefix}{raw}")))
        }
        ResourceIdSource::BodyPointer { pointer, prefix } => {
            let raw = arguments
                .pointer(pointer)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("Missing required body field '{pointer}'"))?;
            Ok(Some(format!("{prefix}{raw}")))
        }
    }
}

pub(super) fn resource_id_for_scope(
    tool: &McpRestTool,
    arguments: &Value,
) -> Result<Option<String>, String> {
    resource_id_from_source(tool.resource_id_source, arguments)
}

pub(super) async fn handle_scoped_rest_list_endpoints_tool_call(
    state: AppState,
    audit_auth_context: Option<AuthContext>,
    request_context: RequestContext,
    id: Option<Value>,
    arguments: Value,
) -> Response {
    let full = arguments
        .get("full")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let summary = arguments
        .get("summary")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_schema = arguments
        .get("include_schema")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let limit = match optional_mcp_usize_param(&arguments, "limit", 50, 1, 1000) {
        Ok(value) => value,
        Err(error) => {
            return jsonrpc_result(
                id,
                tool_error(json!({
                    "code": "INVALID_ARGUMENTS",
                    "message": error
                })),
            );
        }
    };
    let offset = match optional_mcp_usize_param(&arguments, "offset", 0, 0, usize::MAX) {
        Ok(value) => value,
        Err(error) => {
            return jsonrpc_result(
                id,
                tool_error(json!({
                    "code": "INVALID_ARGUMENTS",
                    "message": error
                })),
            );
        }
    };
    let fields = endpoint_projection_fields(&arguments);
    let scope_visible = visible_scoped_rest_endpoints(&request_context)
        .into_iter()
        .filter(|endpoint| scoped_rest_endpoint_matches_filter(endpoint, &arguments))
        .collect::<Vec<_>>();
    let scope_visible_total = scope_visible.len();
    let mut rbac_filtered = Vec::new();
    let mut rbac_denied_count = 0usize;
    let mut rbac_deferred_count = 0usize;
    for endpoint in scope_visible {
        let rbac = scoped_rest_endpoint_rbac_status(&state, &request_context, &endpoint).await;
        match rbac {
            ScopedRestEndpointRbacStatus::Denied => {
                rbac_denied_count += 1;
            }
            ScopedRestEndpointRbacStatus::Deferred => {
                rbac_deferred_count += 1;
                rbac_filtered.push((endpoint, rbac));
            }
            ScopedRestEndpointRbacStatus::Allowed => {
                rbac_filtered.push((endpoint, rbac));
            }
        }
    }
    let total = rbac_filtered.len();
    let page_limit = if full { usize::MAX } else { limit };
    let endpoints = rbac_filtered
        .into_iter()
        .skip(if full { 0 } else { offset })
        .take(page_limit)
        .map(|(endpoint, rbac)| {
            let value = if summary {
                scoped_rest_endpoint_summary_json(endpoint, rbac, include_schema)
            } else {
                scoped_rest_endpoint_json(endpoint, rbac, include_schema)
            };
            project_endpoint_fields(value, fields.as_ref())
        })
        .collect::<Vec<_>>();
    require_mcp_tool_audit!(
        id,
        record_mcp_tool_audit(
            &state,
            audit_auth_context.as_ref(),
            &request_context,
            McpToolAudit {
                tool_name: SCOPED_REST_LIST_ENDPOINTS_TOOL_NAME,
                action: "read",
                resource_type: "rest",
                resource_id: None,
                decision: "success",
                rest_status: None,
                error_code: None
            }
        )
    );
    jsonrpc_result(
        id,
        tool_success(json!({
            "count": endpoints.len(),
            "total": total,
            "limit": if full { Value::Null } else { Value::from(limit) },
            "offset": if full { Value::from(0) } else { Value::from(offset) },
            "full": full,
            "summary": summary,
            "include_schema": include_schema,
            "authorization": {
                "token_scope": "checked",
                "rbac": "prechecked_for_broad_or_static_resource_operations",
                "deferred": "operations that require a path/query/body resource id are RBAC-checked at call time",
                "scope_visible_total": scope_visible_total,
                "rbac_denied_count": rbac_denied_count,
                "rbac_deferred_count": rbac_deferred_count
            },
            "endpoints": endpoints
        })),
    )
}

/// One rejected scoped-REST tool call: what to audit, and what to answer with.
pub(super) struct ScopedRestRejection<'a> {
    /// Audited action; `call` before the endpoint is known.
    pub(super) action: &'a str,
    /// Audited resource type; `rest` before the endpoint is known.
    pub(super) resource_type: &'a str,
    pub(super) resource_id: Option<&'a str>,
    /// Audit outcome label, e.g. `scope_denied`.
    pub(super) outcome: &'a str,
    /// Wire error code. Recorded on the audit row from this same field, so the
    /// two can never disagree.
    pub(super) code: &'a str,
    pub(super) message: String,
}

/// Audit a rejected catalog-backed REST tool call and build its JSON-RPC error.
///
/// Every rejection in the catalog-backed handlers funnels through here, so the
/// audit call and the error literal are written once and the error code cannot
/// drift between the audit row and the wire. `tool_name` is the tool the caller
/// invoked: `piping.rest.call_endpoint` or the domain tool it named.
pub(super) async fn reject_scoped_rest_call(
    state: &AppState,
    audit_auth_context: Option<&AuthContext>,
    request_context: &RequestContext,
    id: Option<Value>,
    tool_name: &str,
    rejection: ScopedRestRejection<'_>,
) -> Response {
    require_mcp_tool_audit!(
        id,
        record_mcp_tool_audit(
            state,
            audit_auth_context,
            request_context,
            McpToolAudit {
                tool_name,
                action: rejection.action,
                resource_type: rejection.resource_type,
                resource_id: rejection.resource_id,
                decision: rejection.outcome,
                rest_status: None,
                error_code: Some(rejection.code)
            }
        )
    );
    jsonrpc_result(
        id,
        tool_error(json!({
            "code": rejection.code,
            "message": rejection.message,
        })),
    )
}

pub(super) fn scoped_rest_endpoint_matches_filter(
    endpoint: &McpRestEndpoint,
    arguments: &Value,
) -> bool {
    optional_string_filter(arguments, "operation_id")
        .is_none_or(|filter| endpoint.operation_id == filter)
        && optional_string_filter(arguments, "action")
            .is_none_or(|filter| endpoint.action == filter)
        && optional_string_filter(arguments, "resource_type")
            .is_none_or(|filter| endpoint.resource_type == filter)
        && optional_string_filter(arguments, "method")
            .is_none_or(|filter| endpoint.method.as_str().eq_ignore_ascii_case(filter))
        && optional_string_filter(arguments, "path_contains")
            .is_none_or(|filter| endpoint.path_template.contains(filter))
}

pub(super) fn optional_string_filter<'a>(arguments: &'a Value, key: &str) -> Option<&'a str> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScopedRestEndpointRbacStatus {
    Allowed,
    Deferred,
    Denied,
}

impl ScopedRestEndpointRbacStatus {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Deferred => "deferred",
            Self::Denied => "denied",
        }
    }

    pub(super) fn note(self) -> &'static str {
        match self {
            Self::Allowed => "Token scope and RBAC both allow this operation.",
            Self::Deferred => {
                "Authorization depends on call arguments, concrete resources or REST ownership/attribute rules and is checked at call time."
            }
            Self::Denied => {
                "Token scope exposes this operation, but RBAC denies the token principal."
            }
        }
    }
}

pub(super) async fn scoped_rest_endpoint_rbac_status(
    state: &AppState,
    request_context: &RequestContext,
    endpoint: &McpRestEndpoint,
) -> ScopedRestEndpointRbacStatus {
    if !scoped_rest_endpoint_has_precheckable_resource(endpoint) {
        return ScopedRestEndpointRbacStatus::Deferred;
    }
    if mcp_endpoint_rbac_denied(
        state,
        request_context,
        endpoint,
        endpoint.static_resource_id.as_deref(),
    )
    .await
    {
        ScopedRestEndpointRbacStatus::Denied
    } else {
        ScopedRestEndpointRbacStatus::Allowed
    }
}

pub(super) fn scoped_rest_endpoint_has_precheckable_resource(endpoint: &McpRestEndpoint) -> bool {
    if endpoint.rbac_precheck == McpRestRbacPrecheck::RestOwner
        || endpoint.authority == McpEndpointAuthority::DataflowBulkAction
    {
        return false;
    }
    matches!(endpoint.resource_id_source, ResourceIdSource::None)
        || endpoint.static_resource_id.is_some()
}

pub(super) async fn mcp_endpoint_rbac_denied(
    state: &AppState,
    request_context: &RequestContext,
    endpoint: &McpRestEndpoint,
    resource_id: Option<&str>,
) -> bool {
    // Attribute-dependent and ownership rules are evaluated by their REST owner.
    if endpoint.rbac_precheck == McpRestRbacPrecheck::RestOwner {
        return false;
    }
    // These writes allow either the actual preset owner or an administrator
    // authorized on "public". A generic RBAC check cannot represent the owner
    // branch; the redispatched REST handler enforces the canonical rule.
    if endpoint.resource_type == "connection_filter_preset"
        && endpoint.path_template == "/api/v1/connections/filter-presets/{id}"
    {
        return false;
    }
    if endpoint.operation_id == CCTV_CAPABILITIES_OPERATION_ID {
        for action in CCTV_SCOPE_ACTIONS {
            if !mcp_rest_rbac_denied(state, request_context, action, "cctv", resource_id).await {
                return false;
            }
        }
        return true;
    }
    if mcp_rest_rbac_denied(
        state,
        request_context,
        endpoint.action,
        endpoint.resource_type,
        resource_id,
    )
    .await
    {
        return true;
    }
    if let Some((action, resource_type)) = endpoint.additional_scope {
        return mcp_rest_rbac_denied(state, request_context, action, resource_type, resource_id)
            .await;
    }
    false
}

pub(super) async fn mcp_rest_rbac_denied(
    state: &AppState,
    request_context: &RequestContext,
    action: &str,
    resource_type: &str,
    resource_id: Option<&str>,
) -> bool {
    let Some(action) = mcp_action_from_key(action) else {
        return false;
    };
    let Some(resource_type) = ResourceType::parse(resource_type) else {
        return false;
    };
    let resource_type_name = resource_type.as_str();
    match state
        .services
        .access_control
        .check_access(request_context, action, resource_type, resource_id)
        .await
    {
        Ok(PolicyDecision::Allow) => false,
        Ok(PolicyDecision::Deny) => true,
        Err(error) => {
            log_error_event(
                "mcp.rest.rbac_precheck.failed",
                "mcp_rbac_precheck_error",
                error.to_string(),
                EventFields::default()
                    .with_operation("mcp.rest.rbac_precheck")
                    .with_resource("rest", resource_type_name)
                    .with_message("MCP REST RBAC precheck failed"),
            );
            true
        }
    }
}

pub(super) fn mcp_action_from_key(action: &str) -> Option<Action> {
    match action {
        "create" => Some(Action::Create),
        "read" => Some(Action::Read),
        "update" => Some(Action::Update),
        "delete" => Some(Action::Delete),
        "connect" => Some(Action::Connect),
        "observe" => Some(Action::Observe),
        "execute" => Some(Action::Execute),
        "manage_roles" => Some(Action::ManageRoles),
        "manage_policies" => Some(Action::ManagePolicies),
        "view_audit" => Some(Action::ViewAudit),
        "secret" => Some(Action::Secret),
        "view" => Some(Action::CctvView),
        "recordings" => Some(Action::CctvRecordings),
        "export" => Some(Action::CctvExport),
        "device_users" => Some(Action::DeviceUsers),
        "settings" => Some(Action::CctvSettings),
        "ptz" => Some(Action::CctvPtz),
        _ => None,
    }
}

pub(super) fn scoped_rest_endpoint_json(
    endpoint: McpRestEndpoint,
    rbac: ScopedRestEndpointRbacStatus,
    include_schema: bool,
) -> Value {
    let input_schema = endpoint.input_schema.clone();
    let authority = endpoint_authority_json(&endpoint);
    let token_scope = endpoint_token_scope_status(&endpoint);
    let mut value = json!({
        "operation_id": endpoint.operation_id,
        "title": endpoint.title,
        "description": endpoint.description,
        "method": endpoint.method.as_str(),
        "path_template": endpoint.path_template,
        "action": endpoint.action,
        "resource_type": endpoint.resource_type,
        "static_resource_id": endpoint.static_resource_id,
        "resource_id_source": resource_id_source_json(endpoint.resource_id_source),
        "authority": authority,
        "authorization": {
            "token_scope": token_scope,
            "rbac": rbac.as_str(),
            "note": rbac.note()
        }
    });
    attach_input_schema(&mut value, input_schema.as_deref(), include_schema);
    value
}

pub(super) fn scoped_rest_endpoint_summary_json(
    endpoint: McpRestEndpoint,
    rbac: ScopedRestEndpointRbacStatus,
    include_schema: bool,
) -> Value {
    let input_schema = endpoint.input_schema.clone();
    let authority = endpoint_authority_json(&endpoint);
    let token_scope = endpoint_token_scope_status(&endpoint);
    let mut value = json!({
        "operation_id": endpoint.operation_id,
        "method": endpoint.method.as_str(),
        "path_template": endpoint.path_template,
        "action": endpoint.action,
        "resource_type": endpoint.resource_type,
        "authority": authority,
        "authorization": {
            "token_scope": token_scope,
            "rbac": rbac.as_str()
        }
    });
    attach_input_schema(&mut value, input_schema.as_deref(), include_schema);
    value
}

fn endpoint_token_scope_status(endpoint: &McpRestEndpoint) -> &'static str {
    match endpoint.authority {
        McpEndpointAuthority::TokenScope => "allowed",
        McpEndpointAuthority::AuthenticatedOwner => "not_required",
        McpEndpointAuthority::InventoryListFields
        | McpEndpointAuthority::DelegatedSearch
        | McpEndpointAuthority::DataflowBulkAction
        | McpEndpointAuthority::SecretFieldArguments => "argument_dependent",
    }
}

fn endpoint_authority_json(endpoint: &McpRestEndpoint) -> Value {
    match endpoint.authority {
        McpEndpointAuthority::TokenScope => {
            let mut required = vec![json!({
                "action": endpoint.action,
                "resource_type": endpoint.resource_type,
            })];
            if let Some((action, resource_type)) = endpoint.additional_scope {
                required.push(json!({ "action": action, "resource_type": resource_type }));
            }
            json!({ "kind": "token_scopes", "required": required })
        }
        McpEndpointAuthority::AuthenticatedOwner => {
            json!({ "kind": "authenticated_owner" })
        }
        McpEndpointAuthority::InventoryListFields => json!({
            "kind": "query_dependent",
            "parameter": "context",
            "connections": { "action": "read", "resource_type": "connection_target" },
            "otherwise": { "action": "read", "resource_type": "inventory" },
        }),
        McpEndpointAuthority::DataflowBulkAction => json!({
            "kind": "body_dependent",
            "parameter": "action",
            "resource_type": "inventory",
            "actions": ["update", "delete"],
        }),
        McpEndpointAuthority::DelegatedSearch => {
            // The category → resource table is the search domain's; this only
            // renders it, so the advertised authority cannot drift from the
            // listing and call gates.
            let mut categories = serde_json::Map::new();
            for entry in piping_inventory_domain::search::domain::categories::CATEGORY_READ_SCOPES {
                let resource_types = entry
                    .read_resource_types
                    .iter()
                    .map(|resource_type| json!(resource_type))
                    .collect::<Vec<_>>();
                categories.insert(entry.category.token().to_owned(), json!(resource_types));
            }
            json!({
                "kind": "delegated_categories",
                "parameter": "categories",
                "action": "read",
                "categories": categories,
                "note": "Every category is authorized by its own provider from this caller's principal and token scope; a category the caller cannot read is omitted, never reported as an empty authorized group, and the REST owner re-checks each category.",
            })
        }
        McpEndpointAuthority::SecretFieldArguments => secret_field_authority_json(endpoint),
    }
}

/// Advertised authority of the generic secret-field operations.
///
/// The consumer and intent arguments select the owning domain's requirements;
/// the rows come from the same resolver the handlers enforce. A non-empty
/// `secret_id` adds a per-secret requirement that the REST owner re-checks, so
/// the catalog names it separately instead of implying the consumer rows are the
/// whole authority.
fn secret_field_authority_json(endpoint: &McpRestEndpoint) -> Value {
    let Some(call) = secret_field_call(endpoint) else {
        return json!({
            "kind": "argument_dependent",
            "consumer_parameter": "consumer_type",
        });
    };
    let requirements = secret_field_authority_catalog_json(call);
    let denied = json!(MCP_DENIED_SECRET_FIELD_CONSUMER_TYPES);
    match call {
        SecretFieldCall::ListStates => json!({
            "kind": "argument_dependent",
            "consumer_parameter": "consumer_type",
            "requirements": requirements,
            "denied_consumer_types": denied,
        }),
        SecretFieldCall::ApplyIntent => json!({
            "kind": "argument_dependent",
            "consumer_parameter": "consumer_type",
            "intent_parameter": "intent",
            "requirements": requirements,
            "named_secret_parameter": "secret_id",
            "named_secret_requirement": {
                "action": "secret",
                "resource_type": "secret_variable",
                "resource_id_prefix": "secret_variable:",
                "note": "Applies to a non-empty secret_id; a value-only call needs no added secret grant and the REST owner re-checks this per-secret requirement."
            },
            "denied_consumer_types": denied,
        }),
    }
}

/// Which generic secret-field surface a catalog operation bridges.
pub(super) fn secret_field_call(endpoint: &McpRestEndpoint) -> Option<SecretFieldCall> {
    if endpoint.authority != McpEndpointAuthority::SecretFieldArguments {
        return None;
    }
    match endpoint.method {
        Method::GET => Some(SecretFieldCall::ListStates),
        Method::PUT => Some(SecretFieldCall::ApplyIntent),
        _ => None,
    }
}

fn attach_input_schema(value: &mut Value, input_schema: Option<&Value>, include: bool) {
    if !include {
        return;
    }
    let (Some(input_schema), Some(object)) = (input_schema, value.as_object_mut()) else {
        return;
    };
    object.insert("input_schema".to_string(), input_schema.clone());
}

pub(super) fn endpoint_projection_fields(arguments: &Value) -> Option<HashSet<String>> {
    let fields = arguments.get("fields")?.as_array()?;
    let set = fields
        .iter()
        .filter_map(Value::as_str)
        .map(ToString::to_string)
        .collect::<HashSet<_>>();
    if set.is_empty() { None } else { Some(set) }
}

pub(super) fn project_endpoint_fields(
    mut endpoint: Value,
    fields: Option<&HashSet<String>>,
) -> Value {
    let Some(fields) = fields else {
        return endpoint;
    };
    let Some(object) = endpoint.as_object_mut() else {
        return endpoint;
    };
    object.retain(|key, _| fields.contains(key));
    endpoint
}

pub(super) fn resource_id_source_json(source: ResourceIdSource) -> Value {
    match source {
        ResourceIdSource::None => json!({ "kind": "none" }),
        ResourceIdSource::PathParam { key, prefix } => {
            json!({ "kind": "path_param", "key": key, "prefix": prefix })
        }
        ResourceIdSource::PathParamUuid { key, prefix } => {
            json!({ "kind": "path_param", "key": key, "prefix": prefix })
        }
        ResourceIdSource::QueryParam { key, prefix } => {
            json!({ "kind": "query_param", "key": key, "prefix": prefix })
        }
        ResourceIdSource::BodyPointer { pointer, prefix } => {
            json!({ "kind": "body_pointer", "pointer": pointer, "prefix": prefix })
        }
    }
}

pub(super) fn required_endpoint_operation_id(arguments: &Value) -> Result<&str, String> {
    arguments
        .get("operation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Missing required operation_id".to_string())
}

pub(super) fn resource_id_for_endpoint(
    endpoint: &McpRestEndpoint,
    arguments: &Value,
) -> Result<Option<String>, String> {
    if let Some(resource_id) = endpoint.static_resource_id.as_ref() {
        return Ok(Some(resource_id.clone()));
    }
    resource_id_from_source(endpoint.resource_id_source, arguments)
}

pub(super) fn build_rest_endpoint_uri(
    endpoint: &McpRestEndpoint,
    arguments: &Value,
) -> Result<String, String> {
    let path = fill_path_template(endpoint.path_template.as_str(), arguments)?;
    append_query(path, arguments.get("query"))
}

pub(super) fn rest_endpoint_dispatch_auth_context(
    auth_context: AuthContext,
    endpoint: &McpRestEndpoint,
    resource_id: Option<&str>,
) -> AuthContext {
    if let Some(resource_id) = resource_id {
        return auth_context_with_resource_override(
            auth_context,
            endpoint.action,
            endpoint.resource_type,
            resource_id.to_string(),
        );
    }
    auth_context
}

#[cfg(test)]
mod tests {
    use super::{
        ScopedRestEndpointRbacStatus, project_endpoint_fields, scoped_rest_endpoint_json,
        scoped_rest_endpoint_summary_json,
    };
    use crate::api::mcp::test_support::*;

    #[test]
    fn endpoint_projection_includes_the_input_schema_only_when_requested() {
        let endpoint = mcp_rest_endpoint_for_operation_id("playbooks.projects.get")
            .expect("project get endpoint");

        let plain = scoped_rest_endpoint_json(
            endpoint.clone(),
            ScopedRestEndpointRbacStatus::Deferred,
            false,
        );
        assert!(plain.get("input_schema").is_none());

        let with_schema = scoped_rest_endpoint_json(
            endpoint.clone(),
            ScopedRestEndpointRbacStatus::Deferred,
            true,
        );
        assert_eq!(
            with_schema.pointer("/input_schema/properties/path_params/required"),
            Some(&json!(["id"]))
        );

        let summary = scoped_rest_endpoint_summary_json(
            endpoint,
            ScopedRestEndpointRbacStatus::Deferred,
            true,
        );
        assert!(summary.get("input_schema").is_some());
    }

    #[test]
    fn endpoint_field_projection_can_select_the_input_schema() {
        let endpoint = mcp_rest_endpoint_for_operation_id("playbooks.projects.get")
            .expect("project get endpoint");
        let value =
            scoped_rest_endpoint_json(endpoint, ScopedRestEndpointRbacStatus::Deferred, true);
        let projected = project_endpoint_fields(
            value,
            Some(&HashSet::from([
                "operation_id".to_string(),
                "input_schema".to_string(),
            ])),
        );

        assert_eq!(
            projected
                .as_object()
                .map(|object| object.keys().cloned().collect::<HashSet<_>>()),
            Some(HashSet::from([
                "operation_id".to_string(),
                "input_schema".to_string()
            ]))
        );
    }
}
