//! NetBox descriptor -> provider-neutral source catalogue (PIP-465).
//!
//! NetBox OpenAPI paths, numeric ids, filter parameters and transport details
//! stop here. Everything above this module sees only the neutral catalogue.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::contexts::sync::domain::inventory_export::{CaptureStatus, ResourceCensus};
use crate::contexts::sync::domain::source_catalogue::{
    RelationCardinality, ScalarType, SourceCatalogue, SourceChoice, SourceCoverage,
    SourceFieldConstraints, SourceFieldSchema, SourceOperation, SourceResourceSchema,
    SourceValueSchema,
};
use crate::contexts::sync::domain::{InventoryEntity, SourceEntity};
use crate::integrations::netbox::{FieldMeta, NetboxResourceMeta, NetboxResourceRegistry};
use piping_inventory_domain::errors::AppError;

use super::netbox_dataflow_source::{DataflowCollection, MEMBERS_FIELD};
use super::netbox_source_projection::SourceBinding;

/// Convert every approved inventory entity into the neutral catalogue.
///
/// The descriptor is resolved through the entity's canonical REST collection:
/// most entities name their own collection, while a derived entity reads an
/// embedded relationship from its parent collection and declares its own
/// projected fields.
pub(crate) fn catalogue_from_registry(
    registry: &NetboxResourceRegistry,
    approved: &[SourceEntity],
) -> Result<SourceCatalogue, AppError> {
    let mut resources = Vec::with_capacity(approved.len());
    for entity in approved {
        let binding = SourceBinding::of(entity);
        let collection = binding.collection(entity);
        let meta = registry.get_resource_meta(collection).ok_or_else(|| {
            AppError::Validation(format!(
                "approved source entity '{}' is bound to collection '{}', which is not exposed by the provider registry",
                entity.as_str(),
                collection
            ))
        })?;
        let mut resource = resource_schema(entity.clone(), &meta)?;
        if matches!(binding, SourceBinding::FrontPortTemplateRearPorts) {
            resource.fields = derived_fields(entity)?;
        }
        resources.push(resource);
    }
    Ok(SourceCatalogue {
        resources,
        coverage: SourceCoverage::Complete,
    })
}

/// The live reader's catalogue, separate from the transport descriptor used by
/// capture and outbound admission. No raw write operation is offered for the
/// projected ObjectAlias record.
pub(super) fn catalogue_for_inventory_pull(
    registry: &NetboxResourceRegistry,
    approved: &[SourceEntity],
) -> Result<SourceCatalogue, AppError> {
    let mut catalogue = catalogue_from_registry(registry, approved)?;
    for resource in &mut catalogue.resources {
        if let SourceBinding::Dataflow(collection @ DataflowCollection::ObjectAliases) =
            SourceBinding::of(&resource.entity)
        {
            resource
                .operations
                .retain(|operation| *operation == SourceOperation::ReadPage);
            resource.unmapped_operations.clear();
            resource
                .fields
                .retain(|field| collection.emits_source_field(&field.name));
            resource.fields.push(SourceFieldSchema {
                name: MEMBERS_FIELD.to_string(),
                value: SourceValueSchema::Array {
                    items: Some(Box::new(SourceValueSchema::Object)),
                },
                required: true,
                nullable: false,
                read_only: true,
                constraints: SourceFieldConstraints::default(),
                unit: None,
                description: "Ordered group members projected from the upstream address lists."
                    .to_string(),
            });
        }
    }
    Ok(catalogue)
}

/// Fields projected from an embedded relationship.
fn derived_fields(entity: &SourceEntity) -> Result<Vec<SourceFieldSchema>, AppError> {
    if entity.as_str() == InventoryEntity::PortTemplateMapping.source_key() {
        let read_only = |name: &str, scalar: ScalarType| SourceFieldSchema {
            name: name.to_string(),
            value: SourceValueSchema::Scalar { scalar },
            required: false,
            nullable: true,
            read_only: true,
            constraints: SourceFieldConstraints::default(),
            unit: None,
            description: "Projected from the parent front-port-template record.".to_string(),
        };
        Ok(vec![
            read_only("front_port", ScalarType::Integer),
            read_only("front_port_position", ScalarType::Integer),
            read_only("rear_port", ScalarType::Integer),
            read_only("rear_port_position", ScalarType::Integer),
            read_only("device_type", ScalarType::Integer),
            read_only("module_type", ScalarType::Integer),
        ])
    } else {
        Err(AppError::Validation(format!(
            "derived source entity '{}' has no declared projection fields",
            entity.as_str()
        )))
    }
}

/// Convert one NetBox resource descriptor into its neutral declaration.
pub(crate) fn resource_schema(
    entity: SourceEntity,
    meta: &NetboxResourceMeta,
) -> Result<SourceResourceSchema, AppError> {
    let mut operations = BTreeSet::new();
    let mut unmapped_operations = BTreeSet::new();
    for token in &meta.operations {
        match token.as_str() {
            "list" => {
                operations.insert(SourceOperation::ReadPage);
            }
            "get" => {
                operations.insert(SourceOperation::ReadOne);
            }
            "create" => {
                operations.insert(SourceOperation::Create);
            }
            "update" => {
                operations.insert(SourceOperation::Update);
            }
            "delete" => {
                operations.insert(SourceOperation::Delete);
            }
            other => {
                unmapped_operations.insert(other.to_string());
            }
        }
    }

    let mut fields = Vec::with_capacity(meta.fields.len());
    for field in &meta.fields {
        fields.push(field_schema(field)?);
    }

    Ok(SourceResourceSchema {
        entity,
        operations,
        unmapped_operations,
        fields,
        event_model: None,
    })
}

fn field_schema(field: &FieldMeta) -> Result<SourceFieldSchema, AppError> {
    let declared = field.field_type.as_str();
    let scalar_or_container = match declared {
        "string" => SourceValueSchema::Scalar {
            scalar: ScalarType::Text,
        },
        "integer" => SourceValueSchema::Scalar {
            scalar: ScalarType::Integer,
        },
        "number" => SourceValueSchema::Scalar {
            scalar: ScalarType::Number,
        },
        "boolean" => SourceValueSchema::Scalar {
            scalar: ScalarType::Boolean,
        },
        "array" => SourceValueSchema::Array { items: None },
        "object" => SourceValueSchema::Object,
        other => SourceValueSchema::Unknown {
            declared_type: other.to_string(),
        },
    };

    let value = match field.ref_resource_key.as_deref() {
        Some(target_key) => {
            let target = SourceEntity::new(target_key).map_err(|error| {
                AppError::Validation(format!(
                    "NetBox relation '{}' targets a noncanonical entity: {error}",
                    field.name
                ))
            })?;
            SourceValueSchema::Relation {
                target,
                cardinality: if declared == "array" {
                    RelationCardinality::Many
                } else {
                    RelationCardinality::One
                },
            }
        }
        None => scalar_or_container,
    };

    let value = match &field.choices {
        Some(choices) => SourceValueSchema::Choice {
            choices: choices
                .iter()
                .map(|choice| SourceChoice {
                    value: choice.value.clone(),
                    label: choice.label.clone(),
                })
                .collect(),
            value: Box::new(value),
        },
        None => value,
    };

    Ok(SourceFieldSchema {
        name: field.name.clone(),
        value,
        required: field.required,
        // NetBox OpenAPI declares required-ness but not nullability. The neutral
        // schema does not invent a NOT NULL constraint.
        nullable: true,
        read_only: field.read_only,
        constraints: SourceFieldConstraints {
            max_length: field.max_length.clone(),
            minimum: field.minimum.clone(),
            maximum: field.maximum.clone(),
            pattern: field.pattern.clone(),
            default: field.default.clone(),
        },
        // NetBox declares no unit for these fields; `None` means "not declared".
        unit: None,
        description: field.description.clone(),
    })
}

/// Coverage evidence for a captured snapshot.
#[must_use]
pub(crate) fn captured_coverage(
    discovery_complete: bool,
    resources: &[ResourceCensus],
) -> SourceCoverage {
    let complete = discovery_complete
        && resources
            .iter()
            .all(|resource| resource.status == CaptureStatus::Captured);
    if complete {
        SourceCoverage::Complete
    } else {
        SourceCoverage::Partial
    }
}

/// Build the neutral catalogue for a sealed capture from its verified schema
/// payload and captured resource census.
pub(crate) fn catalogue_from_capture(
    schema: &Value,
    resources: &[ResourceCensus],
    discovery_complete: bool,
) -> Result<SourceCatalogue, AppError> {
    let registry = NetboxResourceRegistry::from_schema(schema.clone())?;
    let mut approved: Vec<SourceEntity> = Vec::new();
    for resource in resources {
        let Some(entity) = resource.entity.clone() else {
            continue;
        };
        if resource.payload.is_some() && !approved.contains(&entity) {
            approved.push(entity);
        }
    }
    let mut catalogue = catalogue_from_registry(&registry, &approved)?;
    catalogue.coverage = captured_coverage(discovery_complete, resources);
    Ok(catalogue)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::contexts::sync::domain::{
        AccessGrant, CapabilityGrant, credential_grant_for, piping_policy_grant,
    };

    use super::*;

    fn schema() -> serde_json::Value {
        json!({
            "paths": {
                "/api/dcim/front-port-templates/": {
                    "get": {
                        "responses": {"200": {"content": {"application/json": {"schema": {"$ref": "#/components/schemas/FrontPortTemplateList"}}}}}
                    }
                },
                "/api/dcim/front-port-templates/{id}/": {
                    "get": {"responses": {"200": {"content": {"application/json": {"schema": {"$ref": "#/components/schemas/FrontPortTemplate"}}}}}}
                }
            },
            "components": {"schemas": {
                "FrontPortTemplate": {"type": "object", "properties": {"id": {"type": "integer", "readOnly": true}, "name": {"type": "string"}}},
                "FrontPortTemplateList": {"type": "object", "properties": {"results": {"type": "array", "items": {"$ref": "#/components/schemas/FrontPortTemplate"}}}}
            }}
        })
    }

    #[test]
    fn derived_port_template_mappings_declare_projected_fields_without_id() {
        let registry = NetboxResourceRegistry::from_schema(schema()).expect("registry");
        let entity = InventoryEntity::PortTemplateMapping
            .source_key()
            .to_string();
        let entity = SourceEntity::new(&entity).expect("entity");
        let catalogue =
            catalogue_from_registry(&registry, std::slice::from_ref(&entity)).expect("catalogue");
        let resource = catalogue.resource(&entity).expect("declared resource");
        assert_eq!(resource.fields.len(), 6);
        assert!(resource.field("front_port").is_some());
        assert!(
            resource.field("id").is_none(),
            "record identity is opaque and must not be invented as a projected field"
        );
        assert!(resource.operations.contains(&SourceOperation::ReadPage));
    }

    /// The live `/api/schema/` shape of the one plugin collection whose record is
    /// folded from several arrays: a list operation, a detail operation and the
    /// `ObjectAlias` read serializer.
    fn object_alias_schema() -> serde_json::Value {
        json!({
            "paths": {
                "/api/plugins/data-flows/objectalias/": {
                    "get": {"operationId": "plugins_data_flows_objectalias_list"}
                },
                "/api/plugins/data-flows/objectalias/{id}/": {
                    "get": {
                        "operationId": "plugins_data_flows_objectalias_retrieve",
                        "responses": {"200": {"content": {"application/json": {"schema": {"$ref": "#/components/schemas/ObjectAlias"}}}}}
                    }
                }
            },
            "components": {"schemas": {
                "ObjectAlias": {"type": "object", "properties": {
                    "id": {"type": "integer", "readOnly": true},
                    "url": {"type": "string", "readOnly": true},
                    "display": {"type": "string", "readOnly": true},
                    "name": {"type": "string", "maxLength": 100},
                    "description": {"type": "string", "maxLength": 200},
                    "comments": {"type": "string"},
                    "tags": {"type": "array", "items": {"type": "object"}},
                    "owner": {"nullable": true, "allOf": [{"type": "object"}]},
                    "prefixes": {"type": "array", "items": {"type": "object"}},
                    "ip_ranges": {"type": "array", "items": {"type": "object"}},
                    "ip_addresses": {"type": "array", "items": {"type": "object"}},
                    "device_tags": {"type": "array", "items": {"type": "object"}},
                    "virtual_machine_tags": {"type": "array", "items": {"type": "object"}},
                    "tag_matching_rule": {"type": "object", "properties": {
                        "value": {"type": "string"}, "label": {"type": "string"}
                    }}
                }}
            }}
        })
    }

    #[test]
    fn object_alias_declares_the_folded_member_contract_and_no_detail_read() {
        let registry =
            NetboxResourceRegistry::from_schema(object_alias_schema()).expect("registry");
        let entity = SourceEntity::new(DataflowCollection::ObjectAliases.key()).expect("entity");
        let approved = std::slice::from_ref(&entity);
        let transport = catalogue_from_registry(&registry, approved).expect("transport catalogue");
        let raw = transport.resource(&entity).expect("transport resource");
        assert!(raw.operations.contains(&SourceOperation::ReadOne));
        assert!(raw.field("prefixes").is_some());
        assert!(raw.field(MEMBERS_FIELD).is_none());

        let catalogue = catalogue_for_inventory_pull(&registry, approved).expect("pull catalogue");
        let resource = catalogue.resource(&entity).expect("declared resource");

        let members = resource.field(MEMBERS_FIELD).expect("projected members");
        assert_eq!(
            members.value,
            SourceValueSchema::Array {
                items: Some(Box::new(SourceValueSchema::Object))
            },
            "members are typed selector entries, not an untyped array"
        );
        assert!(members.required);
        assert!(!members.nullable);
        assert!(members.read_only);

        for raw in [
            "id",
            "url",
            "display",
            "prefixes",
            "ip_ranges",
            "ip_addresses",
            "tenant",
            "device_tags",
            "virtual_machine_tags",
            "tag_matching_rule",
        ] {
            assert!(
                resource.field(raw).is_none(),
                "'{raw}' never reaches a record and must not be declared"
            );
        }
        assert!(resource.field("name").is_some());

        assert_eq!(
            resource.operations,
            std::collections::BTreeSet::from([SourceOperation::ReadPage]),
            "the plugin record is read from list pages only"
        );
        assert!(
            !resource.operations.contains(&SourceOperation::ReadOne),
            "a detail response carries the raw serializer, not this record"
        );

        // The capability a pull asks for resolves to exactly what the projection
        // reads: the folded member array on a page read.
        let rule = CapabilityGrant::new(
            AccessGrant::known([SourceOperation::ReadPage]),
            AccessGrant::known([MEMBERS_FIELD.to_owned()]),
        );
        let capability = resource
            .effective_capability(
                &credential_grant_for(&catalogue.resources, false),
                &rule,
                &piping_policy_grant(&catalogue.resources),
            )
            .expect("resolved capability");
        capability
            .ensure_request(SourceOperation::ReadPage, [MEMBERS_FIELD])
            .expect("a mapping may request the projected members");
    }
}
