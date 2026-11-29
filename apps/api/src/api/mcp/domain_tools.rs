//! First-class MCP tools for the operational REST domains.
//!
//! Every operation of a domain gets its own MCP tool: the tool name maps to one
//! catalog endpoint, so a caller never chooses an HTTP method or a path. This
//! module is only the naming, schema and visibility projection over the catalog:
//! [`super::routes_table`] owns every permission row, and a route the catalog
//! does not list is not callable. Routes an MCP tool already owns stay that
//! tool's only name.

use super::*;

/// One REST surface exposed as a set of MCP tools.
pub(super) struct DomainSpec {
    /// Tool group, audit group and the middle segment of
    /// `piping.<name>.<operation>`.
    pub(super) name: &'static str,
    /// Path prefixes the domain owns.
    pub(super) path_prefixes: &'static [&'static str],
}

impl DomainSpec {
    fn owns_path(&self, path_template: &str) -> bool {
        self.path_prefixes.iter().any(|prefix| {
            path_template == *prefix
                || path_template
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    }
}

pub(super) const DOMAIN_SPECS: &[DomainSpec] = &[
    DomainSpec {
        name: "playbooks",
        path_prefixes: &["/api/v1/playbooks"],
    },
    DomainSpec {
        name: "monitoring",
        path_prefixes: &["/api/v1/monitoring"],
    },
    DomainSpec {
        name: "settings",
        path_prefixes: &["/api/v1/settings", "/api/v1/admin/settings"],
    },
    DomainSpec {
        name: "license",
        path_prefixes: &["/api/v1/license"],
    },
    DomainSpec {
        name: "secrets",
        path_prefixes: &[
            "/api/v1/secrets",
            "/api/v1/secret-fields",
            "/api/v1/automation-secrets",
        ],
    },
    DomainSpec {
        name: "backup",
        path_prefixes: &["/api/v1/admin/backup"],
    },
    DomainSpec {
        name: "connections",
        path_prefixes: &["/api/v1/connections"],
    },
    DomainSpec {
        name: "audit",
        path_prefixes: &["/api/v1/audit"],
    },
    DomainSpec {
        name: "webhooks",
        path_prefixes: &["/api/v1/webhooks"],
    },
    DomainSpec {
        name: "providers",
        path_prefixes: &["/api/v1/providers"],
    },
    DomainSpec {
        name: "sync",
        path_prefixes: &["/api/v1/sync"],
    },
];

/// One MCP tool of a domain and the catalog endpoint it calls.
pub(super) struct DomainTool {
    pub(super) name: String,
    pub(super) endpoint: &'static McpRestEndpoint,
}

static DOMAIN_TOOLS: Lazy<Vec<DomainTool>> = Lazy::new(build_domain_tools);

pub(super) fn domain_tools() -> &'static [DomainTool] {
    DOMAIN_TOOLS.as_slice()
}

pub(super) fn domain_tool(name: &str) -> Option<&'static DomainTool> {
    domain_tools().iter().find(|tool| tool.name == name)
}

/// The domain a tool name belongs to, by name shape. Cheap enough for the
/// per-audit metadata lookup the generic prefix scan would otherwise cost.
pub(super) fn domain_tool_group(name: &str) -> Option<&'static str> {
    let mut segments = name.split('.');
    if segments.next() != Some("piping") {
        return None;
    }
    let domain = segments.next()?;
    DOMAIN_SPECS
        .iter()
        .find(|spec| spec.name == domain)
        .map(|spec| spec.name)
}

pub(super) fn domain_tool_descriptor(tool: &DomainTool) -> Value {
    json!({
        "name": tool.name,
        "title": tool.endpoint.title,
        "description": tool.endpoint.description,
        "inputSchema": domain_tool_input_schema(tool).as_ref().clone()
    })
}

/// The contract envelope of the endpoint a domain tool calls.
pub(super) fn domain_tool_input_schema(tool: &DomainTool) -> Arc<Value> {
    tool.endpoint
        .input_schema
        .clone()
        .unwrap_or_else(|| Arc::new(json!({ "type": "object" })))
}

pub(super) fn visible_domain_tools(request_context: &RequestContext) -> Vec<&'static DomainTool> {
    domain_tools()
        .iter()
        .filter(|tool| scoped_rest_endpoint_visible(request_context, tool.endpoint))
        .collect()
}

fn build_domain_tools() -> Vec<DomainTool> {
    let tool_owned_paths = mcp_tools()
        .into_iter()
        .map(|tool| (tool.method, tool.path_template.to_string()))
        .collect::<HashSet<_>>();
    let mut tools = domain_tools_from_catalog(tool_owned_paths);
    tools.sort_by(|left, right| left.name.cmp(&right.name));
    tools
}

fn domain_tools_from_catalog(tool_owned_paths: HashSet<(Method, String)>) -> Vec<DomainTool> {
    let mut tools = Vec::new();
    for endpoint in mcp_rest_endpoints() {
        let Some(spec) = domain_for_path(endpoint.path_template.as_str()) else {
            continue;
        };
        if tool_owned_paths.contains(&(endpoint.method.clone(), endpoint.path_template.clone())) {
            continue;
        }
        tools.push(DomainTool {
            name: format!(
                "piping.{}.{}",
                spec.name,
                operation_slug(endpoint.method.as_str(), endpoint.path_template.as_str())
            ),
            endpoint,
        });
    }
    tools
}

/// The contract-derived tool slug of one operation: its `operationId`, or a
/// method-and-path fragment for a document that declares none.
fn operation_slug(method: &str, path_template: &str) -> String {
    let raw = endpoint_operation_id(method, path_template).map_or_else(
        || format!("{}_{}", method.to_ascii_lowercase(), path_template),
        ToOwned::to_owned,
    );
    operation_id_fragment(raw.as_str())
}

pub(super) fn domain_for_path(path_template: &str) -> Option<&'static DomainSpec> {
    DOMAIN_SPECS
        .iter()
        .find(|spec| spec.owns_path(path_template))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::mcp::test_support::*;

    fn contract_paths() -> &'static Map<String, Value> {
        OPENAPI_DOCUMENT
            .get("paths")
            .and_then(Value::as_object)
            .expect("the OpenAPI paths object")
    }

    /// Every catalog row that owns one `(method, path)` pair.
    fn catalog_entries() -> HashMap<(String, String), Vec<&'static McpRestEndpoint>> {
        let mut entries: HashMap<(String, String), Vec<&'static McpRestEndpoint>> = HashMap::new();
        for endpoint in mcp_rest_endpoints() {
            entries
                .entry((
                    endpoint.method.as_str().to_ascii_uppercase(),
                    endpoint.path_template.clone(),
                ))
                .or_default()
                .push(endpoint);
        }
        entries
    }

    /// Every exposed contract operation of a domain must be a catalog row whose
    /// permission pair is a grantable token scope.
    ///
    /// The sweep is unfiltered: it walks the whole embedded contract and drops
    /// only the routes `openapi_rest_path_is_mcp_exposed` already refuses. A
    /// domain route with no row is unreachable for agents, and a row whose pair
    /// nobody can grant would be an authority the catalog invented rather than
    /// one the handler enforces.
    #[test]
    fn every_exposed_domain_operation_is_a_catalog_row_with_a_grantable_scope() {
        let entries = catalog_entries();
        let typed_routes = typed_tool_rest_routes();
        let grantable = user_api_token_scope_catalog_pairs()
            .iter()
            .map(|(action, resource)| {
                (
                    action_key(action).to_string(),
                    resource.as_str().to_string(),
                )
            })
            .collect::<HashSet<(String, String)>>();
        let mut checked = 0usize;
        let mut missing = Vec::new();
        let mut unscoped = Vec::new();
        let mut per_domain = Vec::new();
        for spec in DOMAIN_SPECS {
            let mut domain_checked = 0usize;
            for (path_template, path_spec) in contract_paths() {
                if !spec.owns_path(path_template) {
                    continue;
                }
                let Some(operations) = path_spec.as_object() else {
                    continue;
                };
                for method_key in operations.keys() {
                    let Ok(method) = method_from_str(method_key) else {
                        continue;
                    };
                    if !openapi_rest_path_is_mcp_exposed(method.as_str(), path_template) {
                        continue;
                    }
                    let method = method.as_str().to_ascii_uppercase();
                    checked += 1;
                    domain_checked += 1;
                    let Some(rows) = entries.get(&(method.clone(), path_template.clone())) else {
                        if !typed_tool_covers_operation(&typed_routes, &method, path_template) {
                            missing.push(format!("{method} {path_template}"));
                        }
                        continue;
                    };
                    for row in rows {
                        if !grantable
                            .contains(&(row.action.to_string(), row.resource_type.to_string()))
                        {
                            unscoped.push(format!(
                                "{method} {path_template} -> {}:{}",
                                row.action, row.resource_type
                            ));
                        }
                    }
                }
            }
            per_domain.push((spec.name, domain_checked));
        }

        assert!(checked > 0, "no domain operation was checked");
        assert!(
            per_domain.iter().all(|(_, count)| *count > 0),
            "a domain contributed no operation: {per_domain:?}"
        );
        assert!(
            missing.is_empty(),
            "exposed domain operations without a catalog row: {missing:?}"
        );
        assert!(
            unscoped.is_empty(),
            "domain catalog rows without a grantable token scope: {unscoped:?}"
        );
    }

    #[test]
    fn domain_tool_names_are_unique_and_carry_their_domain() {
        let mut names = HashSet::new();
        for tool in domain_tools() {
            let spec = domain_for_path(tool.endpoint.path_template.as_str())
                .expect("a domain tool points at a domain route");
            assert!(names.insert(tool.name.as_str()), "duplicate {}", tool.name);
            assert!(
                tool.name.starts_with(&format!("piping.{}.", spec.name)),
                "{} does not name its domain {}",
                tool.name,
                spec.name
            );
            assert_eq!(domain_tool_group(tool.name.as_str()), Some(spec.name));
            assert!(
                tool.endpoint.input_schema.is_some(),
                "{} advertises no input schema",
                tool.name
            );
            assert_eq!(
                domain_tool(tool.name.as_str()).map(|found| found.name.as_str()),
                Some(tool.name.as_str())
            );
        }
        assert!(!domain_tools().is_empty(), "no domain tool was generated");
    }

    #[test]
    fn resume_requires_connect_and_secret_while_secret_updates_accept_object_scopes() {
        let resume =
            domain_tool("piping.connections.resume_connection_session").expect("resume tool");
        let connect = context("connect", "connection_target", "*");
        assert!(!scoped_rest_endpoint_visible(&connect, resume.endpoint));
        let secret = domain_tool("piping.secrets.set_secret_value").expect("secret value tool");
        let scoped = context("secret", "secret_variable", "secret_variable:one");
        assert!(scoped_rest_endpoint_visible(&scoped, secret.endpoint));
        let resource =
            resource_id_for_endpoint(secret.endpoint, &json!({"path_params": {"id": "one"}}))
                .expect("secret resource id");
        assert_eq!(resource.as_deref(), Some("secret_variable:one"));
        assert!(scoped.allows_api_token_scope_for_resource(
            "secret",
            "secret_variable",
            resource.as_deref()
        ));
        assert!(!scoped.allows_api_token_scope_for_resource(
            "secret",
            "secret_variable",
            Some("secret_variable:two")
        ));
    }

    #[test]
    fn multipart_upload_is_not_advertised_as_a_json_tool() {
        assert!(
            !domain_tools()
                .iter()
                .any(|tool| tool.endpoint.path_template.ends_with("/files/upload"))
        );
    }

    #[test]
    fn monitoring_tools_need_monitoring_not_inventory() {
        let cases = [
            (Method::GET, "/api/v1/monitoring/coverage", "read"),
            (Method::GET, "/api/v1/monitoring/sd/preview", "read"),
            (Method::GET, "/api/v1/monitoring/exporters", "read"),
            (Method::POST, "/api/v1/monitoring/exporters", "create"),
            (Method::GET, "/api/v1/monitoring/profiles", "read"),
        ];
        for (method, path, action) in cases {
            let monitoring = context(action, "monitoring", "*");
            let inventory = context(action, "inventory", "*");
            let endpoint = mcp_rest_endpoints()
                .iter()
                .find(|endpoint| endpoint.method == method && endpoint.path_template == path)
                .unwrap_or_else(|| panic!("{path} in the MCP catalog"));
            assert!(
                scoped_rest_endpoint_visible(&monitoring, endpoint),
                "{path}"
            );
            assert!(
                !scoped_rest_endpoint_visible(&inventory, endpoint),
                "{path}"
            );
            assert_eq!(endpoint.action, action, "{path}");
            assert_eq!(endpoint.resource_type, "monitoring", "{path}");
        }
    }

    #[test]
    fn audit_reads_keep_the_event_identity_for_object_scopes() {
        let tool = domain_tool("piping.audit.get_audit_event").expect("audit event tool");
        let scoped = context("view_audit", "audit_event", "audit_event:one");
        assert!(scoped_rest_endpoint_visible(&scoped, tool.endpoint));
        let resource =
            resource_id_for_endpoint(tool.endpoint, &json!({"path_params": {"id": "one"}}))
                .unwrap();
        assert_eq!(resource.as_deref(), Some("audit_event:one"));
        assert!(scoped.allows_api_token_scope_for_resource(
            "view_audit",
            "audit_event",
            resource.as_deref()
        ));
        assert!(!scoped.allows_api_token_scope_for_resource(
            "view_audit",
            "audit_event",
            Some("audit_event:two")
        ));
    }

    /// A tool name is the only identity a caller passes, so the name must come
    /// from the contract operation id, not from a path guess.
    #[test]
    fn domain_tool_names_derive_from_the_contract_operation_id() {
        for tool in domain_tools() {
            let operation_id = endpoint_operation_id(
                tool.endpoint.method.as_str(),
                tool.endpoint.path_template.as_str(),
            )
            .expect("a cataloged domain endpoint has an operation id");
            let spec = domain_for_path(tool.endpoint.path_template.as_str())
                .expect("a domain tool points at a domain route");
            assert_eq!(
                tool.name,
                format!(
                    "piping.{}.{}",
                    spec.name,
                    operation_id_fragment(operation_id)
                )
            );
        }
    }

    /// The static table stays the owner of the routes it lists: the generated
    /// catalog must not restate their permission.
    #[test]
    fn domain_tools_keep_static_permissions_for_listed_routes() {
        let endpoint = mcp_rest_endpoint_for_operation_id("playbooks.runs.cancel")
            .expect("the static table lists the run cancel route");
        assert_eq!(endpoint.action, "update");
        assert_eq!(endpoint.resource_type, "playbook_run");

        let tool = domain_tool("piping.playbooks.cancel_run")
            .expect("the cancel route is a playbook domain tool");
        assert_eq!(tool.endpoint.action, "update");
        assert_eq!(tool.endpoint.resource_type, "playbook_run");
        assert_eq!(
            mcp_rest_endpoints()
                .iter()
                .filter(|endpoint| {
                    endpoint.method == Method::POST
                        && endpoint.path_template == "/api/v1/playbooks/runs/{run_id}/cancel"
                })
                .count(),
            1,
            "the catalog holds one entry per (method, path)"
        );
    }

    #[test]
    fn domain_tools_follow_token_scope() {
        let monitoring_read = context("read", "monitoring", "*");
        let names = visible_domain_tools(&monitoring_read)
            .into_iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        assert!(names.contains(&"piping.monitoring.list_alert_sources"));
        assert!(names.contains(&"piping.monitoring.host_labels_handler"));
        assert!(!names.contains(&"piping.monitoring.test_metric_query"));
        assert!(!names.contains(&"piping.monitoring.delete_alert_source"));
        assert!(!names.iter().any(|name| name.starts_with("piping.license.")));
        assert!(
            domain_tool("piping.monitoring.list_alert_sources").is_some(),
            "the tool exists but is not visible to this scope"
        );

        let full = full_context();
        let full_names = visible_domain_tools(&full)
            .into_iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        assert!(full_names.contains(&"piping.license.activate_license"));
        assert!(full_names.contains(&"piping.backup.import_full_backup"));
    }

    /// The interactive-session gate must key on the route, never on the
    /// operation id: a renamed catalog entry would otherwise stop minting
    /// interactive tokens through the permission check.
    #[test]
    fn connection_session_create_gate_keys_on_method_and_path() {
        let endpoint = mcp_rest_endpoint_for_operation_id("create_connection_session")
            .expect("the catalog exposes connection session creation");
        assert!(is_connection_session_create_endpoint(&endpoint));

        let mut renamed = endpoint.clone();
        renamed.operation_id = "renamed.create_connection_session".to_string();
        assert!(
            is_connection_session_create_endpoint(&renamed),
            "the gate must not depend on the operation id"
        );
        let interactive = context_with_scopes(vec![
            ApiTokenScopeContext {
                action: "connect".to_string(),
                resource_type: "connection_target".to_string(),
                resource_pattern: "*".to_string(),
            },
            ApiTokenScopeContext {
                action: "secret".to_string(),
                resource_type: "connection_target".to_string(),
                resource_pattern: "*".to_string(),
            },
        ]);
        assert!(scoped_rest_endpoint_visible(&interactive, &renamed));
        assert!(!scoped_rest_endpoint_visible(
            &context("read", "connection_session", "*"),
            &renamed
        ));

        let mut other_route = endpoint;
        other_route.path_template = "/api/v1/connections/sessions/{id}".to_string();
        assert!(!is_connection_session_create_endpoint(&other_route));
    }

    /// Runner callbacks authenticate with run-bound job tokens, so no catalog
    /// entry and no domain tool may expose them.
    #[test]
    fn job_token_callbacks_stay_out_of_the_catalog() {
        let catalog = mcp_rest_endpoints()
            .iter()
            .map(|endpoint| {
                (
                    endpoint.method.as_str().to_owned(),
                    endpoint.path_template.clone(),
                )
            })
            .collect::<HashSet<_>>();
        for path_template in [
            "/api/v1/playbooks/runs/{run_id}/artifacts",
            "/api/v1/playbooks/runs/{run_id}/events",
            "/api/v1/playbooks/runs/{run_id}/completion",
            "/api/v1/playbooks/run-groups/{group_id}/events",
            "/api/v1/playbooks/run-groups/{group_id}/events/batch",
            "/api/v1/playbooks/run-groups/{group_id}/completion-batch",
            "/api/v1/playbooks/run-groups/{group_id}/console/batch",
        ] {
            assert!(
                !catalog.contains(&("POST".to_string(), path_template.to_string())),
                "{path_template} is a job-token callback"
            );
        }
        for tool in domain_tools() {
            assert!(
                !tool
                    .endpoint
                    .path_template
                    .contains("/run-groups/{group_id}/console/"),
                "{} exposes a callback",
                tool.name
            );
        }
    }

    #[test]
    fn capabilities_report_one_group_per_domain() {
        let capabilities = mcp_capabilities_value(&full_context()).expect("capabilities value");
        let groups = capabilities
            .get("tool_groups")
            .and_then(Value::as_array)
            .expect("tool groups");
        for spec in DOMAIN_SPECS {
            let group = groups
                .iter()
                .find(|group| group.get("group").and_then(Value::as_str) == Some(spec.name))
                .unwrap_or_else(|| panic!("{} is not a tool group", spec.name));
            assert_eq!(group.get("visible"), Some(&json!(true)), "{}", spec.name);
            assert!(
                group
                    .get("tool_count")
                    .and_then(Value::as_u64)
                    .is_some_and(|count| count > 0),
                "{} reports no tools",
                spec.name
            );
        }
    }
}
