//! NetBox resource registry: descriptors, field metadata, filter parameters and supported operations for each known resource.
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use piping_inventory_domain::errors::AppError;

#[derive(Debug, Clone, Serialize)]
pub struct FilterParam {
    pub param_type: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FieldChoice {
    pub value: Value,
    pub label: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FieldMeta {
    pub name: String,
    pub field_type: String,
    pub required: bool,
    pub read_only: bool,
    pub description: String,
    pub max_length: Option<Value>,
    pub minimum: Option<Value>,
    pub maximum: Option<Value>,
    pub pattern: Option<String>,
    pub choices: Option<Vec<FieldChoice>>,
    pub ref_resource_key: Option<String>,
    pub default: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NetboxResourceDescriptor {
    pub resource_key: String,
    pub list_path: String,
    pub detail_path_template: String,
    pub operations_supported: HashSet<String>,
    pub filter_params: HashMap<String, FilterParam>,
    pub ordering_supported: bool,
    pub fields_meta: Vec<FieldMeta>,
    pub changelog_message_supported: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct NetboxResourceMeta {
    pub resource_key: String,
    pub fields: Vec<FieldMeta>,
    pub operations: Vec<String>,
    pub filters: HashMap<String, FilterParam>,
    pub relationships: Option<HashMap<String, String>>,
    pub list_path: String,
    pub detail_path_template: String,
    pub ordering_supported: bool,
    pub changelog_message_supported: bool,
}

#[derive(Debug, Clone)]
struct PathSelection {
    list_path_key: String,
    detail_path_key: String,
    has_detail_candidates: bool,
}

#[derive(Debug, Clone)]
struct OperationSummary {
    operations_supported: HashSet<String>,
    filter_params: HashMap<String, FilterParam>,
    ordering_supported: bool,
}

impl NetboxResourceDescriptor {
    pub fn supports_operation(&self, operation: &str) -> bool {
        self.operations_supported.contains(operation)
    }

    pub fn get_detail_path(&self, resource_id: &str) -> String {
        self.detail_path_template
            .replace("{id}", resource_id)
            .replace("{pk}", resource_id)
    }
}

#[derive(Debug)]
pub struct NetboxResourceRegistry {
    schema: Value,
    descriptors: HashMap<String, NetboxResourceDescriptor>,
    schema_base_name_to_resource_key: HashMap<String, String>,
    resource_response_schema_name: HashMap<String, String>,
}

impl NetboxResourceRegistry {
    pub fn from_schema(schema: Value) -> Result<Self, AppError> {
        if schema.get("paths").and_then(Value::as_object).is_none() {
            return Err(AppError::Validation(
                "NetBox schema missing 'paths' section".to_string(),
            ));
        }

        let mut registry = Self {
            schema,
            descriptors: HashMap::new(),
            schema_base_name_to_resource_key: HashMap::new(),
            resource_response_schema_name: HashMap::new(),
        };
        registry.build_descriptors();
        Ok(registry)
    }

    /// Construct a registry with no resources. Used for provider types that do
    /// not expose a discoverable schema (e.g. the Custom provider).
    pub fn empty() -> Self {
        Self {
            schema: Value::Object(Map::new()),
            descriptors: HashMap::new(),
            schema_base_name_to_resource_key: HashMap::new(),
            resource_response_schema_name: HashMap::new(),
        }
    }

    pub fn get_descriptor(&self, resource_key: &str) -> Option<&NetboxResourceDescriptor> {
        self.descriptors.get(resource_key)
    }

    pub fn list_resources(&self) -> Vec<String> {
        let mut resources: Vec<String> = self.descriptors.keys().cloned().collect();
        resources.sort();
        resources
    }

    pub fn has_resource(&self, resource_key: &str) -> bool {
        self.descriptors.contains_key(resource_key)
    }

    pub fn get_resource_meta(&self, resource_key: &str) -> Option<NetboxResourceMeta> {
        let descriptor = self.get_descriptor(resource_key)?;
        let mut operations: Vec<String> = descriptor.operations_supported.iter().cloned().collect();
        operations.sort();
        let mut relationships = HashMap::new();
        for field in &descriptor.fields_meta {
            if let Some(ref_resource_key) = field.ref_resource_key.as_ref() {
                relationships.insert(field.name.clone(), ref_resource_key.clone());
            }
        }
        Some(NetboxResourceMeta {
            resource_key: resource_key.to_string(),
            fields: descriptor.fields_meta.clone(),
            operations,
            filters: descriptor.filter_params.clone(),
            relationships: if relationships.is_empty() {
                None
            } else {
                Some(relationships)
            },
            list_path: descriptor.list_path.clone(),
            detail_path_template: descriptor.detail_path_template.clone(),
            ordering_supported: descriptor.ordering_supported,
            changelog_message_supported: descriptor.changelog_message_supported,
        })
    }

    /// Property map of the read serializer the discovered schema declares for
    /// this resource.
    ///
    /// `None` when the schema exposes no detail response component, so a caller
    /// that needs the exact read shape can fail instead of guessing it.
    pub fn response_schema_properties(&self, resource_key: &str) -> Option<&Map<String, Value>> {
        let name = self.resource_response_schema_name.get(resource_key)?;
        self.schemas()?.get(name)?.get("properties")?.as_object()
    }
}

mod builders;
mod schema_introspection;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn sample_schema() -> Value {
        json!({
            "paths": {
                "/api/dcim/sites/": {
                    "get": {
                        "parameters": [
                            { "name": "ordering", "in": "query", "schema": { "type": "string" } },
                            { "name": "name", "in": "query", "schema": { "type": "string" } }
                        ],
                        "responses": {
                            "200": {
                                "content": {
                                    "application/json": {
                                        "schema": { "$ref": "#/components/schemas/SiteList" }
                                    }
                                }
                            }
                        }
                    },
                    "post": {
                        "requestBody": {
                            "content": {
                                "application/json": {
                                    "schema": { "$ref": "#/components/schemas/SiteRequest" }
                                }
                            }
                        }
                    },
                    "patch": {
                        "requestBody": {
                            "content": {
                                "application/json": {
                                    "schema": { "type": "array" }
                                }
                            }
                        }
                    }
                },
                "/api/dcim/sites/{id}/": {
                    "get": {
                        "responses": {
                            "200": {
                                "content": {
                                    "application/json": {
                                        "schema": { "$ref": "#/components/schemas/Site" }
                                    }
                                }
                            }
                        }
                    },
                    "delete": {}
                }
            },
            "components": {
                "schemas": {
                    "SiteRequest": {
                        "type": "object",
                        "required": ["name"],
                        "properties": {
                            "name": { "type": "string" },
                            "status": {
                                "type": "string",
                                "enum": ["active", "planned"],
                                "description": "* `active` - Active\n* `planned` - Planned"
                            }
                        }
                    },
                    "Site": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "integer", "readOnly": true },
                            "name": { "type": "string" },
                            "status": { "type": "string" }
                        }
                    },
                    "SiteList": {
                        "type": "object",
                        "properties": {
                            "results": {
                                "type": "array",
                                "items": { "$ref": "#/components/schemas/Site" }
                            }
                        }
                    }
                }
            }
        })
    }

    #[test]
    fn registry_builds_descriptor_and_operations() {
        let registry = NetboxResourceRegistry::from_schema(sample_schema()).expect("registry");
        assert!(registry.has_resource("dcim.sites"));
        let descriptor = registry.get_descriptor("dcim.sites").expect("descriptor");
        assert_eq!(descriptor.list_path, "api/dcim/sites/");
        assert_eq!(descriptor.get_detail_path("42"), "api/dcim/sites/42/");
        assert!(descriptor.supports_operation("list"));
        assert!(descriptor.supports_operation("create"));
        assert!(descriptor.supports_operation("bulk_update"));
        assert!(descriptor.supports_operation("get"));
        assert!(descriptor.supports_operation("delete"));
        assert!(descriptor.ordering_supported);
        assert!(descriptor.filter_params.contains_key("name"));
    }

    #[test]
    fn update_operations_follow_patch_at_the_correct_path() {
        let array_operation = json!({
            "requestBody": {"content": {"application/json": {
                "schema": {"type": "array", "items": {"type": "object"}}
            }}},
            "responses": {"200": {"description": "updated"}}
        });
        for (list, detail, update, bulk_update) in [
            (
                json!({"get": {}, "put": array_operation}),
                Some(json!({"patch": null})),
                false,
                false,
            ),
            (
                json!({"get": {}, "patch": array_operation, "delete": {}}),
                None,
                false,
                true,
            ),
            (
                json!({"get": {}, "patch": array_operation}),
                Some(json!({"patch": {"responses": {"200": {"description": "updated"}}}})),
                true,
                true,
            ),
        ] {
            let mut paths = json!({"/api/dcim/sites/": list});
            let list_only = detail.is_none();
            if let Some(detail) = detail {
                paths["/api/dcim/sites/{id}/"] = detail;
            }
            let registry = NetboxResourceRegistry::from_schema(json!({"paths": paths})).unwrap();
            let descriptor = registry.get_descriptor("dcim.sites").unwrap();
            assert_eq!(descriptor.supports_operation("update"), update);
            assert_eq!(descriptor.supports_operation("bulk_update"), bulk_update);
            if list_only {
                assert!(descriptor.supports_operation("list"));
                assert!(descriptor.supports_operation("bulk_delete"));
                assert!(!descriptor.supports_operation("get"));
                assert!(!descriptor.supports_operation("delete"));
            }
            let meta = registry.get_resource_meta("dcim.sites").unwrap();
            assert_eq!(meta.operations.contains(&"update".to_string()), update);
            assert_eq!(
                meta.operations.contains(&"bulk_update".to_string()),
                bulk_update
            );
        }
    }

    #[test]
    fn plugin_collections_keep_distinct_resource_keys_and_list_paths() {
        let schema = json!({
            "paths": {
                "/api/plugins/data-flows/dataflows/": { "get": { "responses": { "200": {
                    "content": { "application/json": {
                        "schema": { "$ref": "#/components/schemas/DataFlowList" }
                    } }
                } } } },
                "/api/plugins/data-flows/dataflows/{id}/": { "get": { "responses": { "200": {
                    "content": { "application/json": {
                        "schema": { "$ref": "#/components/schemas/DataFlow" }
                    } }
                } } } },
                "/api/plugins/data-flows/applications/": { "get": { "responses": { "200": {
                    "content": { "application/json": {
                        "schema": { "$ref": "#/components/schemas/ApplicationList" }
                    } }
                } } } },
                "/api/plugins/data-flows/applications/{id}/": { "get": { "responses": { "200": {
                    "content": { "application/json": {
                        "schema": { "$ref": "#/components/schemas/Application" }
                    } }
                } } } },
                "/api/dcim/sites/": { "get": {} },
                "/api/dcim/sites/{id}/": { "get": { "responses": { "200": {
                    "content": { "application/json": {
                        "schema": { "$ref": "#/components/schemas/Site" }
                    } }
                } } } },
                "/api/plugins/data-flows/dataflows/{id}/notes/": { "get": {} }
            },
            "components": {
                "schemas": {
                    "DataFlowList": { "type": "object" },
                    "DataFlow": { "type": "object", "properties": {
                        "id": { "type": "integer" }
                    } },
                    "ApplicationList": { "type": "object" },
                    "Application": { "type": "object", "properties": {
                        "id": { "type": "integer" }
                    } },
                    "Site": { "type": "object", "properties": {
                        "id": { "type": "integer" }
                    } }
                }
            }
        });
        let registry = NetboxResourceRegistry::from_schema(schema).expect("registry");
        assert!(registry.has_resource("data-flows.dataflows"));
        assert!(registry.has_resource("data-flows.applications"));
        assert!(
            !registry.has_resource("plugins.data-flows"),
            "the plugin namespace must not collapse onto one resource"
        );
        assert_eq!(
            registry
                .get_descriptor("data-flows.dataflows")
                .expect("dataflow descriptor")
                .list_path,
            "api/plugins/data-flows/dataflows/"
        );
        assert_eq!(
            registry
                .get_descriptor("data-flows.applications")
                .expect("application descriptor")
                .list_path,
            "api/plugins/data-flows/applications/"
        );
        assert_eq!(
            registry
                .response_schema_properties("data-flows.applications")
                .and_then(|properties| properties.get("id")),
            Some(&json!({"type": "integer"}))
        );
        assert_eq!(
            registry
                .get_descriptor("dcim.sites")
                .expect("site descriptor")
                .list_path,
            "api/dcim/sites/"
        );
    }

    #[test]
    fn registry_extracts_field_choices_from_enum_description() {
        let registry = NetboxResourceRegistry::from_schema(sample_schema()).expect("registry");
        let descriptor = registry.get_descriptor("dcim.sites").expect("descriptor");
        let status = descriptor
            .fields_meta
            .iter()
            .find(|field| field.name == "status")
            .expect("status field");
        let choices = status.choices.as_ref().expect("choices");
        let labels: Vec<_> = choices.iter().map(|choice| choice.label.as_str()).collect();
        assert!(labels.contains(&"Active"));
        assert!(labels.contains(&"Planned"));
        assert!(status.description.is_empty());
    }
}
