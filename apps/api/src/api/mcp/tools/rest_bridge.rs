use super::super::*;

use crate::api::rest::routes::secret_fields::{
    SecretFieldAuthority, SecretFieldCall, is_mcp_denied_secret_field_consumer,
    resolve_secret_field_authority,
};

/// One catalog-backed call: the endpoint a tool names, and the arguments the
/// caller supplied for it.
struct CatalogCall<'a> {
    tool_name: &'a str,
    endpoint: &'a McpRestEndpoint,
    arguments: &'a Value,
}

/// Enforce the endpoint gates every catalog-backed REST call shares: token
/// scope visibility, the resource id and the RBAC prechecks.
///
/// `call.tool_name` is the tool the caller invoked, so one denial path audits
/// under the name the caller saw, whether it came from
/// `piping.rest.call_endpoint` or from a domain tool. Returns the resolved
/// resource id on success, or the JSON-RPC response that already audited the
/// denial.
async fn authorize_catalog_call(
    state: &AppState,
    audit_auth_context: Option<&AuthContext>,
    request_context: &RequestContext,
    id: Option<Value>,
    call: CatalogCall<'_>,
) -> Result<Option<String>, Box<Response>> {
    let tool_name = call.tool_name;
    let endpoint = call.endpoint;
    let arguments = call.arguments;
    if !scoped_rest_endpoint_visible(request_context, &endpoint) {
        return Err(Box::new(
            reject_scoped_rest_call(
                state,
                audit_auth_context,
                request_context,
                id,
                tool_name,
                ScopedRestRejection {
                    action: endpoint.action,
                    resource_type: endpoint.resource_type,
                    resource_id: None,
                    outcome: "scope_denied",
                    code: "TOKEN_SCOPE_DENIED",
                    message: "API token scope does not expose this REST operation".to_owned(),
                },
            )
            .await,
        ));
    }

    let resource_id = match catalog_resource_id(state, endpoint, arguments).await {
        Ok(value) => value,
        Err(error) => {
            return Err(Box::new(
                reject_scoped_rest_call(
                    state,
                    audit_auth_context,
                    request_context,
                    id,
                    tool_name,
                    ScopedRestRejection {
                        action: endpoint.action,
                        resource_type: endpoint.resource_type,
                        resource_id: None,
                        outcome: "invalid_arguments",
                        code: "INVALID_ARGUMENTS",
                        message: error,
                    },
                )
                .await,
            ));
        }
    };

    if let Some(consumer_type) = secret_field_restricted_consumer(endpoint, arguments) {
        return Err(Box::new(
            reject_scoped_rest_call(
                state,
                audit_auth_context,
                request_context,
                id,
                tool_name,
                ScopedRestRejection {
                    action: endpoint.action,
                    resource_type: endpoint.resource_type,
                    resource_id: resource_id.as_deref(),
                    outcome: "consumer_denied",
                    code: "CONSUMER_DENIED",
                    message: format!("MCP does not bridge the consumer type '{consumer_type}'"),
                },
            )
            .await,
        ));
    }

    let endpoint_scope_allows =
        endpoint_token_scope_allows(request_context, endpoint, resource_id.as_deref());
    if !endpoint_scope_allows {
        return Err(Box::new(
            reject_scoped_rest_call(
                state,
                audit_auth_context,
                request_context,
                id,
                tool_name,
                ScopedRestRejection {
                    action: endpoint.action,
                    resource_type: endpoint.resource_type,
                    resource_id: resource_id.as_deref(),
                    outcome: "resource_denied",
                    code: "TOKEN_SCOPE_DENIED",
                    message: "API token scope does not permit this REST operation resource"
                        .to_owned(),
                },
            )
            .await,
        ));
    }

    Ok(resource_id)
}

pub(in crate::api::mcp) async fn handle_scoped_rest_endpoint_tool_call(
    context: McpToolCallContext,
    arguments: Value,
) -> Response {
    handle_catalog_endpoint_tool_call(context, None, arguments).await
}

pub(in crate::api::mcp) async fn handle_domain_tool_call(
    context: McpToolCallContext,
    tool_name: String,
    arguments: Value,
) -> Response {
    handle_catalog_endpoint_tool_call(context, Some(tool_name), arguments).await
}

/// Authorize, dispatch and audit one call against one catalog endpoint.
///
/// The caller either names a domain tool, whose endpoint is already resolved, or
/// `piping.rest.call_endpoint`, which names an operation id in its arguments.
async fn handle_catalog_endpoint_tool_call(
    context: McpToolCallContext,
    domain_tool_name: Option<String>,
    arguments: Value,
) -> Response {
    let McpToolCallContext {
        state,
        request_id,
        auth_context,
        audit_auth_context,
        headers,
        request_context,
        id,
    } = context;
    let endpoint = match domain_tool_name.as_deref() {
        Some(name) => match domain_tool(name) {
            Some(tool) => tool.endpoint.clone(),
            None => {
                return jsonrpc_error(id, -32602, "Unknown tool", Some(json!({ "name": name })));
            }
        },
        None => {
            let operation_id = match required_endpoint_operation_id(&arguments) {
                Ok(value) => value.to_string(),
                Err(error) => {
                    return reject_scoped_rest_call(
                        &state,
                        audit_auth_context.as_ref(),
                        &request_context,
                        id,
                        SCOPED_REST_CALL_ENDPOINT_TOOL_NAME,
                        ScopedRestRejection {
                            action: "call",
                            resource_type: "rest",
                            resource_id: None,
                            outcome: "invalid_arguments",
                            code: "INVALID_ARGUMENTS",
                            message: error,
                        },
                    )
                    .await;
                }
            };
            match mcp_rest_endpoint_for_operation_id(operation_id.as_str()) {
                Some(endpoint) => endpoint,
                None => {
                    return reject_scoped_rest_call(
                        &state,
                        audit_auth_context.as_ref(),
                        &request_context,
                        id,
                        SCOPED_REST_CALL_ENDPOINT_TOOL_NAME,
                        ScopedRestRejection {
                            action: "call",
                            resource_type: "rest",
                            resource_id: None,
                            outcome: "unknown_operation",
                            code: "UNKNOWN_OPERATION",
                            message: format!(
                                "REST operation '{operation_id}' is not exposed through MCP"
                            ),
                        },
                    )
                    .await;
                }
            }
        }
    };
    let tool_name = domain_tool_name
        .as_deref()
        .unwrap_or(SCOPED_REST_CALL_ENDPOINT_TOOL_NAME);
    let endpoint_action = endpoint.action;
    let endpoint_resource_type = endpoint.resource_type;
    let endpoint = match endpoint_for_arguments(endpoint, &arguments) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            return reject_scoped_rest_call(
                &state,
                audit_auth_context.as_ref(),
                &request_context,
                id,
                tool_name,
                ScopedRestRejection {
                    action: endpoint_action,
                    resource_type: endpoint_resource_type,
                    resource_id: None,
                    outcome: "invalid_arguments",
                    code: "INVALID_ARGUMENTS",
                    message: error,
                },
            )
            .await;
        }
    };

    let resource_id = match authorize_catalog_call(
        &state,
        audit_auth_context.as_ref(),
        &request_context,
        id.clone(),
        CatalogCall {
            tool_name,
            endpoint: &endpoint,
            arguments: &arguments,
        },
    )
    .await
    {
        Ok(value) => value,
        Err(response) => return *response,
    };

    if is_connection_session_interactive_endpoint(&endpoint)
        && !allows_host_interactive_session_for_resource(&request_context, resource_id.as_deref())
    {
        return reject_scoped_rest_call(
            &state,
            audit_auth_context.as_ref(),
            &request_context,
            id,
            tool_name,
            ScopedRestRejection {
                action: "secret",
                resource_type: "connection_target",
                resource_id: resource_id.as_deref(),
                outcome: "resource_denied",
                code: "TOKEN_SCOPE_DENIED",
                message: "MCP connection session creation requires connect:connection_target and secret:connection_target for the target because it mints an interactive proxy token".to_owned(),
            },
        )
        .await;
    }

    if mcp_endpoint_rbac_denied(&state, &request_context, &endpoint, resource_id.as_deref()).await {
        return reject_scoped_rest_call(
            &state,
            audit_auth_context.as_ref(),
            &request_context,
            id,
            tool_name,
            ScopedRestRejection {
                action: endpoint.action,
                resource_type: endpoint.resource_type,
                resource_id: resource_id.as_deref(),
                outcome: "rbac_denied",
                code: "RBAC_DENIED",
                message: "API token scope permits this REST operation, but RBAC denies the token principal. Assign a direct role or policy to the API token user/service principal.".to_owned(),
            },
        )
        .await;
    }

    let invalid_arguments = |error: String| ScopedRestRejection {
        action: endpoint.action,
        resource_type: endpoint.resource_type,
        resource_id: resource_id.as_deref(),
        outcome: "invalid_arguments",
        code: "INVALID_ARGUMENTS",
        message: error,
    };
    let (uri, body) = match prepare_scoped_rest_request(&endpoint, &arguments) {
        Ok(value) => value,
        Err(error) => {
            return reject_scoped_rest_call(
                &state,
                audit_auth_context.as_ref(),
                &request_context,
                id,
                tool_name,
                invalid_arguments(error),
            )
            .await;
        }
    };

    let dispatch_auth_context = auth_context.map(|context| {
        rest_endpoint_dispatch_auth_context(context, &endpoint, resource_id.as_deref())
    });
    match dispatch_rest_request(
        RestDispatchContext {
            state: state.clone(),
            request_id,
            auth_context: dispatch_auth_context,
            headers,
        },
        endpoint.method.clone(),
        uri,
        body,
        None,
    )
    .await
    {
        Ok(value) => {
            let status = rest_status(&value);
            require_mcp_tool_audit!(
                id,
                record_mcp_tool_audit(
                    &state,
                    audit_auth_context.as_ref(),
                    &request_context,
                    McpToolAudit {
                        tool_name,
                        action: endpoint.action,
                        resource_type: endpoint.resource_type,
                        resource_id: resource_id.as_deref(),
                        decision: rest_decision(status),
                        rest_status: status,
                        error_code: None
                    }
                )
            );
            jsonrpc_result(id, tool_success(value))
        }
        Err(error) => {
            reject_scoped_rest_call(
                &state,
                audit_auth_context.as_ref(),
                &request_context,
                id,
                tool_name,
                ScopedRestRejection {
                    action: endpoint.action,
                    resource_type: endpoint.resource_type,
                    resource_id: resource_id.as_deref(),
                    outcome: "dispatch_failed",
                    code: "REST_DISPATCH_FAILED",
                    message: error,
                },
            )
            .await
        }
    }
}

/// The consumer type a secret-field call carries on the surface REST receives:
/// the `consumer_type` query parameter for the state list, the `consumer_type`
/// body field for an applied intent.
fn secret_field_consumer_type<'a>(call: SecretFieldCall, arguments: &'a Value) -> Option<&'a str> {
    let pointer = match call {
        SecretFieldCall::ListStates => "/query/consumer_type",
        SecretFieldCall::ApplyIntent => "/body/consumer_type",
    };
    arguments
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The consumer UUID a secret-field call names, on the same surface.
fn secret_field_consumer_id(call: SecretFieldCall, arguments: &Value) -> Result<Uuid, String> {
    let pointer = match call {
        SecretFieldCall::ListStates => "/query/consumer_id",
        SecretFieldCall::ApplyIntent => "/body/consumer_id",
    };
    let raw = arguments
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Missing required field 'consumer_id'".to_string())?;
    Uuid::parse_str(raw).map_err(|_| "Invalid consumer_id".to_string())
}

/// Resolve one secret-field call to the authority its REST owner enforces.
fn secret_field_authority(
    call: SecretFieldCall,
    arguments: &Value,
) -> Result<SecretFieldAuthority, String> {
    let consumer_type = secret_field_consumer_type(call, arguments)
        .ok_or_else(|| "Missing required field 'consumer_type'".to_string())?;
    let intent = match call {
        SecretFieldCall::ListStates => None,
        SecretFieldCall::ApplyIntent => Some(
            arguments
                .pointer("/body/intent")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "Missing required field 'intent'".to_string())?,
        ),
    };
    resolve_secret_field_authority(call, consumer_type, intent)
        .map_err(|error| error.message().to_string())
}

/// The account-credential consumer a secret-field call names, when the MCP
/// bridge must refuse it instead of dispatching the call.
fn secret_field_restricted_consumer<'a>(
    endpoint: &McpRestEndpoint,
    arguments: &'a Value,
) -> Option<&'a str> {
    let call = secret_field_call(endpoint)?;
    secret_field_consumer_type(call, arguments)
        .filter(|consumer_type| is_mcp_denied_secret_field_consumer(consumer_type))
}

fn endpoint_for_arguments(
    mut endpoint: McpRestEndpoint,
    arguments: &Value,
) -> Result<McpRestEndpoint, String> {
    if is_inventory_list_fields_endpoint(&endpoint)
        && arguments.pointer("/query/context").and_then(Value::as_str) == Some("connections")
    {
        endpoint.resource_type = "connection_target";
    }
    if endpoint.authority == McpEndpointAuthority::DataflowBulkAction {
        let body = arguments.get("body").ok_or("Missing request body")?;
        let payload = serde_json::from_value::<
            crate::api::rest::routes::inventory::native::dataflows::DataflowBulkActionPayload,
        >(body.clone())
        .map_err(|_| "Invalid dataflow bulk action arguments".to_owned())?;
        let resolved = payload
            .resolve()
            .map_err(|_| "Invalid dataflow bulk action arguments".to_owned())?;
        endpoint.action = action_key(&resolved.permission);
    }
    if let Some(call) = secret_field_call(&endpoint)
        && secret_field_restricted_consumer(&endpoint, arguments).is_none()
    {
        let authority = secret_field_authority(call, arguments)?;
        let consumer_id = secret_field_consumer_id(call, arguments)?;
        let projection = authority
            .mcp_projection(consumer_id)
            .map_err(|error| error.message().to_string())?;
        endpoint.action = projection.primary.0;
        endpoint.resource_type = projection.primary.1;
        endpoint.additional_scope = projection.additional;
    }
    Ok(endpoint)
}

async fn catalog_resource_id(
    state: &AppState,
    endpoint: &McpRestEndpoint,
    arguments: &Value,
) -> Result<Option<String>, String> {
    if let Some(call) = secret_field_call(endpoint) {
        // Refused consumers are rejected before their authority is resolved, so
        // the call reports CONSUMER_DENIED rather than an argument error.
        if secret_field_restricted_consumer(endpoint, arguments).is_some() {
            return Ok(None);
        }
        let authority = secret_field_authority(call, arguments)?;
        let consumer_id = secret_field_consumer_id(call, arguments)?;
        return Ok(authority.resource_id(consumer_id));
    }
    if endpoint.resource_type == "connection_filter_preset"
        && endpoint.path_template == "/api/v1/connections/filter-presets/{id}"
    {
        path_param(arguments, "id").ok_or("Missing preset id")?;
        return Ok(Some("public".to_owned()));
    }
    if endpoint.resource_type == "connection_target"
        && endpoint
            .path_template
            .starts_with("/api/v1/connections/sessions/{id}/")
    {
        let id = path_param(arguments, "id").ok_or("Missing session id")?;
        let id = Uuid::parse_str(&id).map_err(|_| "Invalid session id".to_owned())?;
        let session = state
            .services
            .connection
            .require_session(id)
            .await
            .map_err(|_| "Connection session is unavailable".to_owned())?;
        return Ok(Some(format!("connection_target:{}", session.target_id)));
    }
    resource_id_for_endpoint(endpoint, arguments)
}

/// Validate the arguments of one scoped-REST call and build its dispatch URI
/// and body.
fn prepare_scoped_rest_request(
    endpoint: &McpRestEndpoint,
    arguments: &Value,
) -> Result<(String, Body), String> {
    validate_endpoint_arguments_against_contract(endpoint, arguments)?;
    Ok((
        build_rest_endpoint_uri(endpoint, arguments)?,
        request_body(arguments)?,
    ))
}

/// Validate the caller's path parameters and supplied body against the
/// operation's contract-derived input schema.
///
/// `query` is deliberately not type-checked: the REST layer accepts string query
/// values and applies its own coercion and defaults, so rejecting them here
/// would break working calls. A missing `body` is likewise left to the REST
/// layer, which owns the contract's optionality.
fn validate_endpoint_arguments_against_contract(
    endpoint: &McpRestEndpoint,
    arguments: &Value,
) -> Result<(), String> {
    let Some(schema) = endpoint.input_schema.as_deref() else {
        return Ok(());
    };
    validate_endpoint_path_params(endpoint, arguments, schema)?;
    validate_endpoint_body(arguments, schema)
}

fn validate_endpoint_path_params(
    endpoint: &McpRestEndpoint,
    arguments: &Value,
    schema: &Value,
) -> Result<(), String> {
    let keys = path_template_keys(&endpoint.path_template);
    if keys.is_empty() {
        return Ok(());
    }
    let Some(path_params_schema) = schema.pointer("/properties/path_params") else {
        return Ok(());
    };
    let properties = path_params_schema.get("properties");
    let mut supplied = Map::new();
    for key in keys {
        if let Some(value) = path_param(arguments, key) {
            let property_schema = properties.and_then(|properties| properties.get(key));
            supplied.insert(key.to_string(), path_param_value(property_schema, value));
        }
    }
    validate_mcp_value_against_schema(
        path_params_schema,
        &Value::Object(supplied),
        "$.path_params",
    )
}

/// Path parameters travel as strings; the REST layer parses them into the
/// declared primitive type, so validation converts them the same way.
fn path_param_value(property_schema: Option<&Value>, raw: &str) -> Value {
    match property_schema
        .and_then(|schema| schema.get("type"))
        .and_then(Value::as_str)
    {
        Some("integer") => raw
            .parse::<i64>()
            .map_or_else(|_| Value::String(raw.to_string()), Value::from),
        Some("number") => raw
            .parse::<f64>()
            .map_or_else(|_| Value::String(raw.to_string()), Value::from),
        Some("boolean") => raw
            .parse::<bool>()
            .map_or_else(|_| Value::String(raw.to_string()), Value::from),
        _ => Value::String(raw.to_string()),
    }
}

fn validate_endpoint_body(arguments: &Value, schema: &Value) -> Result<(), String> {
    let Some(body) = arguments.get("body").filter(|value| !value.is_null()) else {
        return Ok(());
    };
    let Some(body_schema) = schema.pointer("/properties/body") else {
        return Ok(());
    };
    validate_mcp_value_against_schema(body_schema, body, "$.body")
}

#[cfg(test)]
mod tests {
    use super::{
        endpoint_for_arguments, secret_field_authority, secret_field_call,
        secret_field_restricted_consumer, validate_endpoint_arguments_against_contract,
    };
    use crate::api::mcp::test_support::*;
    use crate::api::mcp::{
        endpoint_token_scope_allows, scoped_rest_endpoint_has_precheckable_resource,
        scoped_rest_endpoint_visible,
    };
    use crate::api::rest::routes::secret_fields::SecretFieldCall;
    use piping_inventory_domain::secrets::application::consumer_type::INVENTORY_FHRP_GROUP_CONSUMER_TYPE;

    #[test]
    fn list_fields_visibility_requires_an_unscoped_read_variant() {
        let endpoint = mcp_rest_endpoint_for_operation_id("inventory.list_fields")
            .expect("list-fields catalog endpoint");
        for (resource, pattern, visible) in [
            ("inventory", "*", true),
            ("connection_target", "*", true),
            ("inventory", "inventory_entity:devices", false),
            (
                "connection_target",
                "connection_target:00000000-0000-0000-0000-000000000001",
                false,
            ),
            ("settings", "*", false),
        ] {
            assert_eq!(
                scoped_rest_endpoint_visible(&context("read", resource, pattern), &endpoint),
                visible,
                "{resource}:{pattern}"
            );
        }
        assert!(!scoped_rest_endpoint_has_precheckable_resource(&endpoint));
    }

    #[test]
    fn list_fields_call_scope_is_selected_by_the_actual_context() {
        let endpoint = mcp_rest_endpoint_for_operation_id("inventory.list_fields")
            .expect("list-fields catalog endpoint");
        for (query, expected_resource) in [
            (json!({"context": "connections"}), "connection_target"),
            (json!({"context": "dcim.device"}), "inventory"),
        ] {
            let resolved = endpoint_for_arguments(endpoint.clone(), &json!({"query": query}))
                .expect("valid list-fields arguments");
            assert_eq!(resolved.resource_type, expected_resource);
            for resource in ["inventory", "connection_target"] {
                assert_eq!(
                    context("read", resource, "*").allows_api_token_scope_for_resource(
                        resolved.action,
                        resolved.resource_type,
                        None,
                    ),
                    resource == expected_resource,
                    "{resource} must match {expected_resource}"
                );
            }
        }
    }

    #[test]
    fn compound_secret_scope_checks_both_grants_on_the_same_object() {
        let endpoint = mcp_rest_endpoints()
            .iter()
            .find(|endpoint| {
                endpoint.path_template == "/api/v1/inventory/fhrp-groups/{id}/auth-key/reveal"
            })
            .expect("FHRP secret reveal endpoint");
        let id = uuid::Uuid::nil();
        let other_id = uuid::Uuid::now_v7();
        let resource = format!("inventory:{id}");
        assert!(!scoped_rest_endpoint_visible(
            &context("read", "inventory", "*"),
            endpoint
        ));
        assert!(!scoped_rest_endpoint_visible(
            &context("secret", "inventory", "*"),
            endpoint
        ));
        for (read_id, expected) in [(id, true), (other_id, false)] {
            let request = context_with_scopes(vec![
                ApiTokenScopeContext {
                    action: "secret".into(),
                    resource_type: "inventory".into(),
                    resource_pattern: resource.clone(),
                },
                ApiTokenScopeContext {
                    action: "read".into(),
                    resource_type: "inventory".into(),
                    resource_pattern: format!("inventory:{read_id}"),
                },
            ]);
            assert_eq!(
                endpoint_token_scope_allows(&request, endpoint, Some(&resource)),
                expected
            );
        }
    }

    #[test]
    fn dataflow_bulk_scope_uses_the_native_payload_action() {
        let endpoint = mcp_rest_endpoints()
            .iter()
            .find(|endpoint| endpoint.path_template == "/api/v1/inventory/dataflows/bulk-action")
            .expect("dataflow bulk endpoint");
        let id = uuid::Uuid::nil().to_string();
        for (body, action) in [
            (json!({"ids": [id], "action": "delete"}), "delete"),
            (
                json!({"ids": [id], "action": "move", "group_id": id}),
                "update",
            ),
        ] {
            let resolved = endpoint_for_arguments(endpoint.clone(), &json!({"body": body}))
                .expect("valid native bulk action");
            assert_eq!(resolved.action, action);
            for granted in ["read", "update", "delete"] {
                assert_eq!(
                    endpoint_token_scope_allows(
                        &context(granted, "inventory", "*"),
                        &resolved,
                        None
                    ),
                    granted == action
                );
            }
        }
        assert!(
            endpoint_for_arguments(
                endpoint.clone(),
                &json!({"body": {"ids": [id], "action": "delete", "group_id": id}}),
            )
            .is_err()
        );
    }

    #[test]
    fn scoped_rest_endpoint_tools_are_visible_for_entity_scoped_tokens() {
        let request_context = context("read", "inventory", "inventory_entity:devices");
        let tool_names = visible_tool_names(&request_context);

        assert!(tool_names.contains(&SCOPED_REST_LIST_ENDPOINTS_TOOL_NAME.to_string()));
        assert!(tool_names.contains(&SCOPED_REST_CALL_ENDPOINT_TOOL_NAME.to_string()));

        let call_tool = visible_tools(&request_context)
            .into_iter()
            .find(|tool| {
                tool.get("name").and_then(serde_json::Value::as_str)
                    == Some(SCOPED_REST_CALL_ENDPOINT_TOOL_NAME)
            })
            .expect("scoped REST call tool");
        let operations = call_tool
            .pointer("/inputSchema/properties/operation_id/enum")
            .and_then(serde_json::Value::as_array)
            .expect("operation enum");
        let operation_ids = operations
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>();

        assert!(operation_ids.contains(&"inventory.devices.list"));
        assert!(operation_ids.contains(&"inventory.devices.get"));
        assert!(!operation_ids.contains(&"inventory.sites.list"));
    }

    #[test]
    fn scoped_rest_endpoint_catalog_filters_by_token_scope() {
        let request_context = context("read", "inventory", "inventory_entity:devices");
        let operations = visible_scoped_rest_endpoints(&request_context)
            .into_iter()
            .map(|endpoint| endpoint.operation_id)
            .collect::<Vec<_>>();

        assert!(operations.contains(&"inventory.devices.list".to_string()));
        assert!(operations.contains(&"inventory.devices.get".to_string()));
        assert!(!operations.contains(&"inventory.devices.create".to_string()));
        assert!(!operations.contains(&"inventory.sites.list".to_string()));
    }

    #[test]
    fn scoped_rest_bulk_mutate_catalog_respects_resolved_action_scope() {
        let update_context = context("update", "inventory", "inventory_entity:devices");
        let update_operations = visible_scoped_rest_endpoints(&update_context)
            .into_iter()
            .map(|endpoint| endpoint.operation_id)
            .collect::<Vec<_>>();

        assert!(update_operations.contains(&"inventory.devices.bulk_mutate_update".to_string()));
        assert!(!update_operations.contains(&"inventory.devices.bulk_mutate_delete".to_string()));
        assert!(visible_tools(&update_context).iter().any(|tool| {
            tool.get("name").and_then(|value| value.as_str())
                == Some(INVENTORY_BULK_MUTATE_TOOL_NAME)
        }));

        let delete_context = context("delete", "inventory", "inventory_entity:clusters");
        let delete_operations = visible_scoped_rest_endpoints(&delete_context)
            .into_iter()
            .map(|endpoint| endpoint.operation_id)
            .collect::<Vec<_>>();

        assert!(delete_operations.contains(&"inventory.clusters.bulk_mutate_delete".to_string()));
        assert!(!delete_operations.contains(&"inventory.clusters.bulk_mutate_update".to_string()));
        assert!(visible_tools(&delete_context).iter().any(|tool| {
            tool.get("name").and_then(|value| value.as_str())
                == Some(INVENTORY_BULK_MUTATE_TOOL_NAME)
        }));

        let endpoint = mcp_rest_endpoint_for_operation_id("inventory.devices.bulk_mutate_update")
            .expect("devices bulk mutate update endpoint");
        assert_eq!(endpoint.method, Method::POST);
        assert_eq!(
            endpoint.path_template,
            "/api/v1/inventory/resources/devices/bulk"
        );
        assert_eq!(endpoint.action, "update");
        assert_eq!(
            endpoint.static_resource_id.as_deref(),
            Some("inventory_entity:devices")
        );
    }

    #[test]
    fn scoped_rest_endpoint_dispatch_uses_static_resource_override() {
        let endpoint = mcp_rest_endpoint_for_operation_id("inventory.devices.list")
            .expect("inventory devices list endpoint");
        assert_eq!(
            resource_id_for_endpoint(&endpoint, &json!({})),
            Ok(Some("inventory_entity:devices".to_string()))
        );

        let auth_context = AuthContext {
            user_id: Some(uuid::Uuid::nil()),
            auth_method: "api_token".to_string(),
            api_token_id: Some("token".to_string()),
            api_token_scopes: vec![ApiTokenScopeContext {
                action: "read".to_string(),
                resource_type: "inventory".to_string(),
                resource_pattern: "inventory_entity:devices".to_string(),
            }],
            ..AuthContext::anonymous()
        };
        let dispatched = rest_endpoint_dispatch_auth_context(
            auth_context,
            &endpoint,
            Some("inventory_entity:devices"),
        );

        assert!(dispatched.api_token_scopes.iter().all(|scope| {
            !(scope.action == "read"
                && scope.resource_type == "inventory"
                && scope.resource_pattern == "*")
        }));
        assert_eq!(
            dispatched
                .api_token_scope_resource_override
                .as_ref()
                .map(|value| value.resource_id.as_str()),
            Some("inventory_entity:devices")
        );
    }

    #[test]
    fn owned_run_status_keeps_token_scopes_and_pins_template() {
        let endpoint = mcp_rest_endpoint_for_operation_id("playbooks.job_templates.run_status")
            .expect("owned run status endpoint");
        // A differently cased UUID reaches the same REST template, so its scope
        // must be read in the canonical form the token carries.
        let resource = resource_id_for_endpoint(
            &endpoint,
            &json!({
                "path_params": {
                    "id": "0F8FAD5B-D9CB-469F-A165-70867728950E",
                    "group_id": "0f8fad5b-d9cb-469f-a165-70867728950e"
                }
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            resource,
            "playbook_job_template:0f8fad5b-d9cb-469f-a165-70867728950e"
        );
        let auth = AuthContext {
            user_id: Some(uuid::Uuid::nil()),
            auth_method: "api_token".into(),
            api_token_id: Some("token-1".into()),
            api_token_scopes: vec![ApiTokenScopeContext {
                action: "read".into(),
                resource_type: "playbook_job_template".into(),
                resource_pattern: resource.clone(),
            }],
            ..AuthContext::anonymous()
        };
        let bridged = rest_endpoint_dispatch_auth_context(auth, &endpoint, Some(&resource));
        assert_eq!(bridged.api_token_id.as_deref(), Some("token-1"));
        assert_eq!(bridged.api_token_scopes.len(), 1);
        assert_eq!(bridged.api_token_scopes[0].resource_pattern, resource);
    }

    #[test]
    fn scoped_rest_endpoint_requires_path_param_for_targeted_resources() {
        let endpoint = mcp_rest_endpoint_for_operation_id("access_control.users.get")
            .expect("access-control user get endpoint");

        assert_eq!(
            resource_id_for_endpoint(
                &endpoint,
                &json!({
                    "path_params": {
                        "id": "user-1"
                    }
                })
            ),
            Ok(Some("user:user-1".to_string()))
        );
        assert!(resource_id_for_endpoint(&endpoint, &json!({})).is_err());
    }

    #[test]
    fn scoped_rest_call_rejects_body_properties_the_contract_forbids() {
        let endpoint = mcp_rest_endpoint_for_operation_id("inventory.address-groups.create")
            .expect("address group create endpoint");
        let arguments = json!({
            "operation_id": "inventory.address-groups.create",
            "body": {
                "name": "office",
                "members": [],
                "unexpected": true
            }
        });

        let error = validate_endpoint_arguments_against_contract(&endpoint, &arguments)
            .expect_err("an unknown body property must be rejected");
        assert!(error.contains("unexpected"), "{error}");
    }

    #[test]
    fn scoped_rest_call_accepts_extra_body_properties_the_contract_allows() {
        let endpoint = mcp_rest_endpoint_for_operation_id("playbooks.projects.create")
            .expect("project create endpoint");
        let arguments = json!({
            "operation_id": "playbooks.projects.create",
            "body": {
                "name": "project",
                "source": { "kind": "editable" },
                "extra": true
            }
        });

        assert!(
            validate_endpoint_arguments_against_contract(&endpoint, &arguments).is_ok(),
            "CreateProjectRequest does not close the object"
        );
    }

    #[test]
    fn scoped_rest_call_does_not_type_check_query_parameters() {
        let endpoint = mcp_rest_endpoint_for_operation_id("playbooks.projects.list")
            .expect("project list endpoint");
        let query_schema = endpoint
            .input_schema
            .as_deref()
            .and_then(|schema| schema.pointer("/properties/query"))
            .expect("contract query schema");

        assert!(
            validate_mcp_tool_arguments(query_schema, &json!({ "limit": "10" })).is_err(),
            "the contract declares limit as an integer"
        );
        assert!(
            validate_endpoint_arguments_against_contract(
                &endpoint,
                &json!({
                    "operation_id": "playbooks.projects.list",
                    "query": { "limit": "10" }
                })
            )
            .is_ok(),
            "string query values reach the REST layer unchanged"
        );
    }

    #[test]
    fn scoped_rest_call_requires_declared_path_parameters() {
        let endpoint = mcp_rest_endpoint_for_operation_id("playbooks.projects.get")
            .expect("project get endpoint");

        assert!(
            validate_endpoint_arguments_against_contract(
                &endpoint,
                &json!({ "path_params": { "id": "project-id" } })
            )
            .is_ok()
        );
        assert!(
            validate_endpoint_arguments_against_contract(
                &endpoint,
                &json!({ "operation_id": "playbooks.projects.get" })
            )
            .expect_err("a missing path parameter must be rejected")
            .contains("path_params.id")
        );
        assert!(
            validate_endpoint_arguments_against_contract(&endpoint, &json!({ "id": "project-id" }))
                .is_ok(),
            "the top-level id alias still satisfies the path parameter"
        );
    }

    #[test]
    fn secret_field_scopes_follow_the_consumer_and_intent() {
        let list = mcp_rest_endpoint_for_operation_id("secrets.list_secret_field_states")
            .expect("secret-field state list endpoint");
        let write = mcp_rest_endpoint_for_operation_id("secrets.apply_secret_field_intent")
            .expect("secret-field intent endpoint");
        let consumer_id = uuid::Uuid::nil();

        // A sync-provider write needs its owning inventory update AND the
        // secret mutation the provider update route also requires. A token
        // holding either grant alone must be refused.
        for (intent, secret_action) in
            [("set", "update"), ("rotate", "update"), ("clear", "update")]
        {
            let arguments = json!({
                "body": {
                    "consumer_type": "sync_provider",
                    "consumer_id": consumer_id,
                    "owner_scope_type": "provider",
                    "owner_scope_id": consumer_id,
                    "field_key": "api_token",
                    "intent": intent,
                }
            });
            let resolved =
                endpoint_for_arguments(write.clone(), &arguments).expect("valid write arguments");
            assert_eq!(resolved.action, "update", "intent {intent}");
            assert_eq!(resolved.resource_type, "inventory");
            assert_eq!(
                resolved.additional_scope,
                Some((secret_action, "secret_variable")),
                "intent {intent}"
            );

            let both = context_with_scopes(vec![
                ApiTokenScopeContext {
                    action: "update".into(),
                    resource_type: "inventory".into(),
                    resource_pattern: "*".into(),
                },
                ApiTokenScopeContext {
                    action: secret_action.into(),
                    resource_type: "secret_variable".into(),
                    resource_pattern: "*".into(),
                },
            ]);
            let owner_only = context("update", "inventory", "*");
            let secret_only = context(secret_action, "secret_variable", "*");
            assert!(
                scoped_rest_endpoint_visible(&owner_only, &resolved)
                    && scoped_rest_endpoint_visible(&secret_only, &resolved),
                "intent {intent}: either possible grant lists the operation"
            );
            assert!(
                endpoint_token_scope_allows(&both, &resolved, None),
                "intent {intent}: both grants must allow the call"
            );
            assert!(
                !endpoint_token_scope_allows(&owner_only, &resolved, None),
                "intent {intent}: inventory update alone must not allow the call"
            );
            assert!(
                !endpoint_token_scope_allows(&secret_only, &resolved, None),
                "intent {intent}: secret mutation alone must not allow the call"
            );
        }

        // Presence reads need the provider owner read, not a secret grant.
        let list_arguments = json!({
            "query": {
                "consumer_type": "sync_provider",
                "consumer_id": consumer_id,
            }
        });
        let resolved =
            endpoint_for_arguments(list.clone(), &list_arguments).expect("valid list arguments");
        assert_eq!(resolved.action, "read");
        assert_eq!(resolved.resource_type, "inventory");
        assert_eq!(resolved.additional_scope, None);
        assert!(endpoint_token_scope_allows(
            &context("read", "inventory", "*"),
            &resolved,
            None
        ));
        assert!(!endpoint_token_scope_allows(
            &context("update", "secret_variable", "*"),
            &resolved,
            None
        ));
        assert!(!scoped_rest_endpoint_visible(
            &context("update", "secret_variable", "*"),
            &list
        ));

        // An unknown intent cannot be authorized and reaches no handler.
        assert!(
            endpoint_for_arguments(
                write.clone(),
                &json!({
                    "body": {
                        "consumer_type": "sync_provider",
                        "consumer_id": consumer_id,
                        "owner_scope_type": "provider",
                        "owner_scope_id": consumer_id,
                        "field_key": "api_token",
                        "intent": "delete",
                    }
                })
            )
            .is_err()
        );

        // The FHRP consumer is the group object: `read` for the state list,
        // `update` for a write, both scoped to that group.
        let group = uuid::Uuid::now_v7();
        let other_group = uuid::Uuid::now_v7();
        let group_resource = format!("inventory:{group}");
        let other_resource = format!("inventory:{other_group}");
        for (endpoint, arguments, action) in [
            (
                list,
                json!({
                    "query": {
                        "consumer_type": INVENTORY_FHRP_GROUP_CONSUMER_TYPE,
                        "consumer_id": group,
                    }
                }),
                "read",
            ),
            (
                write,
                json!({
                    "body": {
                        "consumer_type": INVENTORY_FHRP_GROUP_CONSUMER_TYPE,
                        "consumer_id": group,
                        "owner_scope_type": INVENTORY_FHRP_GROUP_CONSUMER_TYPE,
                        "owner_scope_id": group,
                        "field_key": "auth_key",
                        "intent": "set",
                    }
                }),
                "update",
            ),
        ] {
            let resolved = endpoint_for_arguments(endpoint, &arguments).expect("valid FHRP call");
            assert_eq!(resolved.action, action);
            assert_eq!(resolved.resource_type, "inventory");
            assert_eq!(
                secret_field_authority(
                    secret_field_call(&resolved).expect("secret-field call"),
                    &arguments
                )
                .expect("resolved FHRP authority")
                .resource_id(group),
                Some(group_resource.clone())
            );
            assert!(
                endpoint_token_scope_allows(
                    &context(action, "inventory", &group_resource),
                    &resolved,
                    Some(&group_resource)
                ),
                "{action} on the addressed group must be allowed"
            );
            assert!(
                !endpoint_token_scope_allows(
                    &context(action, "inventory", &other_resource),
                    &resolved,
                    Some(&group_resource)
                ),
                "{action} on another group must not address this one"
            );
            assert!(
                !endpoint_token_scope_allows(
                    &context("update", "secret_variable", "*"),
                    &resolved,
                    Some(&group_resource)
                ),
                "the method-wide secret_variable action is not the FHRP rule"
            );
        }
    }

    #[test]
    fn refused_consumers_are_not_bridged_by_mcp() {
        let list = mcp_rest_endpoint_for_operation_id("secrets.list_secret_field_states")
            .expect("secret-field state list endpoint");
        let write = mcp_rest_endpoint_for_operation_id("secrets.apply_secret_field_intent")
            .expect("secret-field intent endpoint");
        let consumer_id = uuid::Uuid::nil();

        for consumer_type in [
            "user_connection_credential_set",
            "user_auth_password",
            "assistant_instance",
        ] {
            assert_eq!(
                secret_field_restricted_consumer(
                    &list,
                    &json!({ "query": {
                        "consumer_type": consumer_type,
                        "consumer_id": consumer_id,
                    }})
                ),
                Some(consumer_type),
                "GET {consumer_type}"
            );
            assert_eq!(
                secret_field_restricted_consumer(
                    &write,
                    &json!({ "body": {
                        "consumer_type": consumer_type,
                        "consumer_id": consumer_id,
                        "owner_scope_type": consumer_type,
                        "owner_scope_id": consumer_id,
                        "field_key": "password",
                        "intent": "set",
                    }})
                ),
                Some(consumer_type),
                "PUT {consumer_type}"
            );
        }

        // A refused consumer keeps the catalog defaults and is rejected by the
        // consumer check before token scopes are evaluated.
        let refused = endpoint_for_arguments(
            write.clone(),
            &json!({ "body": {
                "consumer_type": "assistant_instance",
                "consumer_id": consumer_id,
                "owner_scope_type": "instance",
                "owner_scope_id": consumer_id,
                "field_key": "api_key",
                "intent": "set",
            }}),
        )
        .expect("refused consumers stay representable until the denial");
        assert_eq!(refused.action, "update");
        assert_eq!(refused.resource_type, "secret_variable");

        for consumer_type in [
            "connection_config:record",
            INVENTORY_FHRP_GROUP_CONSUMER_TYPE,
            "oidc_settings",
            "proxy_node:credential",
            "sync_provider",
        ] {
            assert_eq!(
                secret_field_restricted_consumer(
                    &list,
                    &json!({ "query": {
                        "consumer_type": consumer_type,
                        "consumer_id": consumer_id,
                    }})
                ),
                None,
                "{consumer_type} stays bridged"
            );
        }
    }

    #[test]
    fn domain_consumers_project_their_owning_authority() {
        let write = mcp_rest_endpoint_for_operation_id("secrets.apply_secret_field_intent")
            .expect("secret-field intent endpoint");
        let consumer_id = uuid::Uuid::nil();
        for (consumer_type, owner_scope_type, action, resource_type, resource_id) in [
            (
                "connection_config:record",
                "connection_config",
                "update",
                "config_context",
                None,
            ),
            (
                "proxy_node:credential",
                "proxy_node",
                "update",
                "proxy_node",
                None,
            ),
            (
                "oidc_settings",
                "system",
                "update",
                "keycloak",
                Some("settings"),
            ),
            (
                "connection_scope:connection_target",
                "connection_target",
                "update",
                "connection_target",
                Some("connection_target:00000000-0000-0000-0000-000000000000"),
            ),
        ] {
            let arguments = json!({
                "body": {
                    "consumer_type": consumer_type,
                    "consumer_id": consumer_id,
                    "owner_scope_type": owner_scope_type,
                    "owner_scope_id": consumer_id,
                    "field_key": "password",
                    "intent": "set",
                }
            });
            let resolved =
                endpoint_for_arguments(write.clone(), &arguments).expect("valid write arguments");
            assert_eq!(resolved.action, action, "{consumer_type}");
            assert_eq!(resolved.resource_type, resource_type, "{consumer_type}");
            assert_eq!(
                secret_field_authority(SecretFieldCall::ApplyIntent, &arguments)
                    .expect("resolved write authority")
                    .resource_id(consumer_id),
                resource_id.map(str::to_string),
                "{consumer_type} resource id"
            );
            assert!(
                !endpoint_token_scope_allows(
                    &context("update", "secret_variable", "*"),
                    &resolved,
                    resource_id
                ),
                "{consumer_type} must not be carried by a secret_variable grant"
            );
        }
    }
}
