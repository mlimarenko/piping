use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::contexts::sync::application::{
    EntityMappingDraft, FieldMappingDraft, MappingConfigurationDraft,
};
use crate::contexts::sync::domain::inventory_selection::PullSelection;
use crate::contexts::sync::domain::{AbsencePolicy, FieldMapping, MappingRef, MappingTarget};
use crate::contexts::sync::infrastructure::persistence::MappingConfigDocument;
use piping_inventory_domain::errors::AppError;

// Shared with the rest of the `mapping_specs` subtree via `super::transform`.
pub(super) use crate::api::rest::routes::validation::parse_uuid;

pub(super) fn format_mapping_configuration_id(logical_id: Uuid, version_id: i32) -> String {
    MappingRef {
        logical_id,
        version_id,
    }
    .to_wire()
}

pub(super) fn parse_mapping_configuration_id(id: &str) -> Result<(Uuid, i32), AppError> {
    let reference = MappingRef::parse(id)?;
    Ok((reference.logical_id, reference.version_id))
}

fn object_field<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a Value, AppError> {
    map.get(key)
        .ok_or_else(|| AppError::Validation(format!("{key} is required")))
}

fn string_field(map: &Map<String, Value>, key: &str) -> Result<String, AppError> {
    object_field(map, key)?
        .as_str()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::Validation(format!("{key} must be a non-empty string")))
}

fn optional_string_field(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .map(|value| value.trim().to_string())
}

fn nullable_string_patch(
    map: &Map<String, Value>,
    key: &str,
    current: Option<String>,
) -> Option<String> {
    match map.get(key) {
        Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.trim().to_string()),
        _ => current,
    }
}

fn uuid_field(map: &Map<String, Value>, key: &str) -> Result<Uuid, AppError> {
    let value = string_field(map, key)?;
    parse_uuid(&value, key)
}

fn optional_uuid_field(map: &Map<String, Value>, key: &str) -> Result<Option<Uuid>, AppError> {
    match optional_string_field(map, key) {
        Some(value) if !value.is_empty() => parse_uuid(&value, key).map(Some),
        _ => Ok(None),
    }
}

fn field_arg(path: Option<&Value>) -> Value {
    json!({ "field": path.and_then(Value::as_str).unwrap_or_default() })
}

pub(super) fn transform_operator_name(expression: &Value) -> Option<&str> {
    expression.as_object().and_then(|map| {
        map.get("op")
            .or_else(|| map.get("operator"))
            .and_then(Value::as_str)
    })
}

fn normalize_sync_transform_to_domain(expression: Value) -> Result<Value, AppError> {
    let Some(map) = expression.as_object() else {
        return Ok(expression);
    };
    if map.contains_key("canonical_json") {
        return decode_opaque_concat(map);
    }
    if map.contains_key("op") {
        return Ok(expression);
    }

    let Some(op) = map.get("operator").and_then(Value::as_str) else {
        return Ok(expression);
    };
    let args = map
        .get("args")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let domain_args = match op {
        "identity" | "trim" | "lower" | "upper" | "mac_normalize" | "ipv4_prefix_canonical" => {
            vec![field_arg(args.get("field"))]
        }
        "literal" => vec![args.get("value").cloned().unwrap_or(Value::Null)],
        "concat" => concat_domain_args(&args)?,
        "coerce" => vec![
            field_arg(args.get("field")),
            Value::String(
                args.get("to")
                    .and_then(Value::as_str)
                    .map(|value| if value == "float" { "number" } else { value })
                    .unwrap_or("string")
                    .to_string(),
            ),
        ],
        "split_index" => vec![
            field_arg(args.get("field")),
            args.get("separator")
                .cloned()
                .unwrap_or_else(|| Value::String("-".to_string())),
            args.get("index").cloned().unwrap_or_else(|| json!(0)),
        ],
        "lookup" => {
            let mut table = Map::new();
            if let Some(rows) = args.get("table").and_then(Value::as_array) {
                for row in rows {
                    if let (Some(from), Some(to)) = (
                        row.get("from").and_then(Value::as_str),
                        row.get("to").and_then(Value::as_str),
                    ) {
                        table.insert(from.to_string(), Value::String(to.to_string()));
                    }
                }
            }
            vec![
                Value::Object(table),
                field_arg(args.get("key_field").or_else(|| args.get("field"))),
            ]
        }
        "template" => {
            let mut out = vec![
                args.get("pattern")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            ];
            if let Some(vars) = args.get("vars").and_then(Value::as_object) {
                for (name, field) in vars {
                    out.push(json!({
                        "name": name,
                        "value": field_arg(Some(field)),
                    }));
                }
            }
            out
        }
        "dereference" => vec![
            field_arg(args.get("fk_field").or_else(|| args.get("field"))),
            args.get("target_attr")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        ],
        "date_format" => {
            let format = args
                .get("format")
                .cloned()
                .unwrap_or_else(|| Value::String("%Y-%m-%d".to_string()));
            vec![field_arg(args.get("field")), format.clone(), format]
        }
        "tags_merge" => vec![
            field_arg(args.get("field_a")),
            field_arg(args.get("field_b")),
        ],
        _ => map
            .get("args")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    };

    Ok(json!({ "op": op, "args": domain_args }))
}

#[derive(Deserialize)]
struct CanonicalConcat {
    op: String,
    args: Vec<Value>,
    #[serde(flatten)]
    metadata: Map<String, Value>,
}

fn decode_opaque_concat(map: &Map<String, Value>) -> Result<Value, AppError> {
    let invalid = || AppError::Validation("invalid opaque concat expression".to_string());
    if map.len() != 2 || map.get("operator").and_then(Value::as_str) != Some("concat") {
        return Err(invalid());
    }
    let text = map
        .get("canonical_json")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let canonical: CanonicalConcat = serde_json::from_str(text).map_err(|_| invalid())?;
    if canonical.op != "concat"
        || (canonical.metadata.is_empty() && concat_editor_args(&canonical.args).is_some())
    {
        return Err(invalid());
    }
    let mut domain = canonical.metadata;
    domain.insert("op".to_string(), Value::String(canonical.op));
    domain.insert("args".to_string(), Value::Array(canonical.args));
    Ok(Value::Object(domain))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConcatOperand {
    kind: ConcatOperandKind,
    value: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ConcatOperandKind {
    Field,
    Literal,
}

/// `resolve_field_path` skips empty segments, so a path like `"."` selects the
/// whole record instead of a field.
fn has_field_segment(path: &str) -> bool {
    path.split('.').any(|segment| !segment.trim().is_empty())
}

fn concat_domain_args(args: &Map<String, Value>) -> Result<Vec<Value>, AppError> {
    if args
        .keys()
        .any(|key| !matches!(key.as_str(), "operands" | "sep"))
    {
        return Err(AppError::Validation("concat: unknown argument".into()));
    }
    let operands = args
        .get("operands")
        .ok_or_else(|| AppError::Validation("concat: missing operands".into()))?;
    let operands = Vec::<ConcatOperand>::deserialize(operands)
        .map_err(|error| AppError::Validation(format!("concat: {error}")))?;
    if operands.len() < 2 {
        return Err(AppError::Validation(
            "concat: expected at least 2 operands".into(),
        ));
    }
    let mut domain_args = Vec::with_capacity(operands.len() + 1);
    for operand in operands {
        domain_args.push(match operand.kind {
            ConcatOperandKind::Field if has_field_segment(&operand.value) => {
                json!({ "field": operand.value })
            }
            ConcatOperandKind::Field => {
                return Err(AppError::Validation("concat: empty field path".into()));
            }
            ConcatOperandKind::Literal => json!({ "literal": operand.value }),
        });
    }
    if let Some(separator) = args.get("sep") {
        let text = separator
            .as_str()
            .ok_or_else(|| AppError::Validation("concat: separator must be a string".into()))?;
        domain_args.push(json!({ "sep": text }));
    }
    Ok(domain_args)
}

fn normalize_entity_mappings_transforms(mut value: Value) -> Result<Value, AppError> {
    let Value::Array(entities) = &mut value else {
        return Ok(value);
    };

    for entity in entities {
        let Some(entity_map) = entity.as_object_mut() else {
            continue;
        };
        let Some(fields) = entity_map
            .get_mut("field_mappings")
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        for field in fields {
            let Some(field_map) = field.as_object_mut() else {
                continue;
            };
            if let Some(forward) = field_map.remove("forward_transform") {
                field_map.insert(
                    "forward_transform".to_string(),
                    normalize_sync_transform_to_domain(forward)?,
                );
            }
            if let Some(reverse) = field_map.remove("reverse_transform") {
                let reverse = if reverse.is_null() {
                    reverse
                } else {
                    normalize_sync_transform_to_domain(reverse)?
                };
                field_map.insert("reverse_transform".to_string(), reverse);
            }
        }
    }

    Ok(value)
}

pub(super) fn entity_drafts_from_value(value: Value) -> Result<Vec<EntityMappingDraft>, AppError> {
    serde_json::from_value(normalize_entity_mappings_transforms(value)?)
        .map_err(|error| AppError::Validation(format!("invalid entity_mappings: {error}")))
}

/// Preview and persistence evaluate the same normalized editor expressions.
pub(super) fn draft_from_mapping_config_value(
    value: Value,
) -> Result<MappingConfigurationDraft, AppError> {
    let Value::Object(mut map) = value else {
        return Err(AppError::Validation(
            "mapping_config must be a JSON object".to_string(),
        ));
    };
    if let Some(entity_mappings) = map.remove("entity_mappings") {
        map.insert(
            "entity_mappings".to_string(),
            normalize_entity_mappings_transforms(entity_mappings)?,
        );
    }
    serde_json::from_value(Value::Object(map))
        .map_err(|error| AppError::Validation(format!("invalid mapping_config: {error}")))
}

pub(super) fn create_draft_from_sync_payload(
    payload: Value,
) -> Result<(Uuid, MappingConfigurationDraft), AppError> {
    let Value::Object(map) = payload else {
        return Err(AppError::Validation(
            "mapping configuration create body must be a JSON object".to_string(),
        ));
    };

    let provider_id = uuid_field(&map, "provider_id")?;
    let logical_id = optional_uuid_field(&map, "logical_id")?.unwrap_or_else(Uuid::now_v7);
    let source_provider_id =
        optional_uuid_field(&map, "source_provider_id")?.unwrap_or(provider_id);
    let target = mapping_target_from_payload(&map)?;
    let entity_mappings = entity_drafts_from_value(
        map.get("entity_mappings")
            .cloned()
            .unwrap_or_else(|| json!([])),
    )?;

    Ok((
        logical_id,
        MappingConfigurationDraft {
            name: string_field(&map, "name")?,
            description: optional_string_field(&map, "description"),
            source_provider_id,
            target,
            direction: string_field(&map, "direction")?,
            conflict_mode: string_field(&map, "conflict_mode")?,
            absence_policy: absence_policy_from_payload(&map)?.unwrap_or_default(),
            selection: selection_from_payload(&map, None)?,
            entity_mappings,
        },
    ))
}

/// Resolve the wire `selection` against the current value.
///
/// A missing key keeps `current`, so a patch that edits unrelated fields never
/// changes the stored selection; an explicit `null` means the full rule.
fn selection_from_payload(
    map: &Map<String, Value>,
    current: Option<PullSelection>,
) -> Result<Option<PullSelection>, AppError> {
    match map.get("selection") {
        None => Ok(current),
        Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|error| AppError::Validation(format!("invalid selection: {error}"))),
    }
}

fn absence_policy_from_payload(
    map: &Map<String, Value>,
) -> Result<Option<AbsencePolicy>, AppError> {
    map.get("absence_policy")
        .map(|value| {
            serde_json::from_value(value.clone())
                .map_err(|error| AppError::Validation(format!("invalid absence_policy: {error}")))
        })
        .transpose()
}

/// Parse the required `target` object from a sync mapping-configuration
/// payload. A missing target is rejected: there is no implicit default.
fn mapping_target_from_payload(map: &Map<String, Value>) -> Result<MappingTarget, AppError> {
    let value = map.get("target").ok_or_else(|| {
        AppError::Validation("mapping configuration requires an explicit target".to_string())
    })?;
    serde_json::from_value(value.clone())
        .map_err(|error| AppError::Validation(format!("invalid target: {error}")))
}

fn document_to_draft(document: &MappingConfigDocument) -> MappingConfigurationDraft {
    let mut fields_by_entity: HashMap<Uuid, Vec<&FieldMapping>> = HashMap::new();
    for field in &document.field_mappings {
        fields_by_entity
            .entry(field.entity_mapping_id)
            .or_default()
            .push(field);
    }

    let entity_mappings = document
        .entity_mappings
        .iter()
        .map(|entity| EntityMappingDraft {
            source_entity: entity.source_entity.clone(),
            target_entity: entity.target_entity.clone(),
            enabled: entity.enabled,
            field_mappings: fields_by_entity
                .get(&entity.id)
                .into_iter()
                .flat_map(|fields| fields.iter().copied())
                .map(|field| FieldMappingDraft {
                    source_field: field.source_field.clone(),
                    target_field: field.target_field.clone(),
                    forward_transform: field.forward_transform_json.clone(),
                    reverse_transform: field.reverse_transform_json.clone(),
                    round_trip_critical: field.round_trip_critical,
                })
                .collect(),
        })
        .collect();

    MappingConfigurationDraft {
        name: document.name.clone(),
        description: document.description.clone(),
        source_provider_id: document.source_provider_id,
        target: document.target.clone(),
        direction: document.direction.as_str().to_string(),
        conflict_mode: document.conflict_mode.as_str().to_string(),
        absence_policy: document.absence_policy,
        selection: document.selection.clone(),
        entity_mappings,
    }
}

pub(super) fn patch_draft_from_sync_payload(
    payload: Value,
    document: &MappingConfigDocument,
) -> Result<MappingConfigurationDraft, AppError> {
    let Value::Object(map) = payload else {
        return Err(AppError::Validation(
            "mapping configuration patch body must be a JSON object".to_string(),
        ));
    };

    let current = document_to_draft(document);
    let entity_mappings = match map.get("entity_mappings") {
        Some(value) => entity_drafts_from_value(value.clone())?,
        None => current.entity_mappings,
    };

    Ok(MappingConfigurationDraft {
        name: optional_string_field(&map, "name").unwrap_or(current.name),
        description: nullable_string_patch(&map, "description", current.description),
        source_provider_id: document.source_provider_id,
        target: document.target.clone(),
        direction: optional_string_field(&map, "direction").unwrap_or(current.direction),
        conflict_mode: map
            .get("conflict_mode")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or(current.conflict_mode),
        absence_policy: absence_policy_from_payload(&map)?.unwrap_or(current.absence_policy),
        selection: selection_from_payload(&map, current.selection)?,
        entity_mappings,
    })
}

fn field_path_from_arg(value: Option<&Value>) -> String {
    value
        .and_then(|arg| arg.get("field"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn sync_transform_from_domain(expression: &Value) -> Value {
    let Some(map) = expression.as_object() else {
        return expression.clone();
    };
    if map.contains_key("operator") && !map.contains_key("op") {
        return expression.clone();
    }

    let Some(op) = map.get("op").and_then(Value::as_str) else {
        return expression.clone();
    };
    let args = map
        .get("args")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let args_value = match op {
        "identity" | "trim" | "lower" | "upper" | "mac_normalize" | "ipv4_prefix_canonical" => {
            json!({ "field": field_path_from_arg(args.first()) })
        }
        "literal" => json!({
            "value": args.first().cloned().unwrap_or(Value::Null),
            "value_type": "string",
        }),
        // Only the editor's `operands` (and its optional `sep`) can be shown in
        // the args form; otherwise preserve numbers and types in server JSON.
        "concat" if map.len() != 2 || !map.contains_key("args") => {
            return json!({ "operator": "concat", "canonical_json": expression.to_string() });
        }
        "concat" => match concat_editor_args(&args) {
            Some(args_value) => args_value,
            None => {
                return json!({ "operator": "concat", "canonical_json": expression.to_string() });
            }
        },
        "coerce" => json!({
            "field": field_path_from_arg(args.first()),
            "to": args.get(1).and_then(Value::as_str).unwrap_or("string"),
        }),
        "split_index" => json!({
            "field": field_path_from_arg(args.first()),
            "separator": args.get(1).and_then(Value::as_str).unwrap_or("-"),
            "index": args.get(2).and_then(Value::as_i64).unwrap_or(0),
        }),
        "lookup" => {
            let table = args
                .first()
                .and_then(Value::as_object)
                .map(|table| {
                    table
                        .iter()
                        .map(|(from, to)| json!({ "from": from, "to": to }))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            json!({
                "key_field": field_path_from_arg(args.get(1)),
                "table": table,
            })
        }
        "template" => {
            let mut vars = Map::new();
            for arg in args.iter().skip(1) {
                if let (Some(name), Some(value)) = (
                    arg.get("name").and_then(Value::as_str),
                    arg.get("value")
                        .and_then(|value| value.get("field"))
                        .and_then(Value::as_str),
                ) {
                    vars.insert(name.to_string(), Value::String(value.to_string()));
                }
            }
            json!({
                "pattern": args.first().and_then(Value::as_str).unwrap_or_default(),
                "vars": Value::Object(vars),
            })
        }
        "dereference" => json!({
            "fk_field": field_path_from_arg(args.first()),
            "target_attr": args.get(1).and_then(Value::as_str).unwrap_or_default(),
        }),
        "date_format" => json!({
            "field": field_path_from_arg(args.first()),
            "format": args.get(2).and_then(Value::as_str).unwrap_or("%Y-%m-%d"),
        }),
        "tags_merge" => json!({
            "field_a": field_path_from_arg(args.first()),
            "field_b": field_path_from_arg(args.get(1)),
        }),
        _ => json!({}),
    };

    json!({ "operator": op, "args": args_value })
}

/// A saved part without an exact editor representation remains in domain form.
fn concat_editor_args(args: &[Value]) -> Option<Value> {
    let mut operands = Vec::with_capacity(args.len());
    let mut result = Map::new();
    for (index, part) in args.iter().enumerate() {
        let node = part.as_object()?;
        if node.len() != 1 {
            return None;
        }
        let (key, value) = node.iter().next()?;
        let text = value.as_str()?;
        match key.as_str() {
            "sep" if index + 1 == args.len() => {
                result.insert(key.clone(), value.clone());
            }
            "literal" => operands.push(json!({ "kind": "literal", "value": text })),
            "field" if has_field_segment(text) => {
                operands.push(json!({ "kind": "field", "value": text }))
            }
            _ => return None,
        }
    }
    if operands.len() < 2 {
        return None;
    }
    result.insert("operands".into(), Value::Array(operands));
    Some(Value::Object(result))
}

pub(super) fn sync_entity_mappings(document: &MappingConfigDocument) -> Vec<Value> {
    let mut fields_by_entity: HashMap<Uuid, Vec<&FieldMapping>> = HashMap::new();
    for field in &document.field_mappings {
        fields_by_entity
            .entry(field.entity_mapping_id)
            .or_default()
            .push(field);
    }

    document
        .entity_mappings
        .iter()
        .map(|entity| {
            let field_mappings = fields_by_entity
                .get(&entity.id)
                .into_iter()
                .flat_map(|fields| fields.iter().copied())
                .map(|field| {
                    json!({
                        "id": field.id.to_string(),
                        "source_field": field.source_field,
                        "target_field": field.target_field,
                        "enabled": true,
                        "forward_transform": sync_transform_from_domain(&field.forward_transform_json),
                        "reverse_transform": field.reverse_transform_json.as_ref().map(sync_transform_from_domain),
                    })
                })
                .collect::<Vec<_>>();
            json!({
                "id": entity.id.to_string(),
                "source_entity": entity.source_entity,
                "target_entity": entity.target_entity,
                "enabled": entity.enabled,
                "field_mappings": field_mappings,
            })
        })
        .collect()
}

pub(super) fn sync_mapping_configuration_response(
    document: &MappingConfigDocument,
    is_latest: bool,
) -> super::SyncMappingConfigurationResponse {
    let reference = document.reference;
    super::SyncMappingConfigurationResponse {
        id: format_mapping_configuration_id(reference.logical_id, reference.version_id),
        logical_id: reference.logical_id.to_string(),
        name: document.name.clone(),
        version: reference.version_id,
        version_id: reference.version_id,
        is_latest,
        provider_id: document.source_provider_id.to_string(),
        source_provider_id: document.source_provider_id.to_string(),
        target: document.target.clone(),
        status: document.status.as_str().to_string(),
        direction: document.direction.as_str().to_string(),
        conflict_mode: document.conflict_mode.as_str().to_string(),
        absence_policy: document.absence_policy,
        selection: document.selection.clone(),
        entity_mappings: sync_entity_mappings(document),
        created_at: document.created_at.to_rfc3339(),
        created_by: document.created_by.map(|id| id.to_string()),
        retired_at: document.retired_at.map(|ts| ts.to_rfc3339()),
        in_flight_job_count: 0,
    }
}

#[cfg(test)]
mod mapping_payload_tests {
    use super::*;
    use crate::contexts::sync::application::validate_mapping_configuration;
    use crate::contexts::sync::domain::{
        ConflictMode, MappingConfigurationStatus, MappingDirection, TransformDirection,
        evaluate_expression,
    };

    fn mapping_document() -> MappingConfigDocument {
        let provider = Uuid::now_v7();
        MappingConfigDocument {
            reference: MappingRef::new(Uuid::now_v7(), 1),
            name: "test".into(),
            description: None,
            source_provider_id: provider,
            source_domain_id: provider,
            target: MappingTarget::LocalInventory,
            status: MappingConfigurationStatus::Active,
            direction: MappingDirection::Pull,
            conflict_mode: ConflictMode::SourceWins,
            absence_policy: AbsencePolicy::RetainAndReport,
            selection: None,
            created_by: None,
            created_at: chrono::Utc::now(),
            retired_at: None,
            entity_mappings: vec![],
            field_mappings: vec![],
        }
    }

    #[test]
    fn policy_defaults_rejects_unknown_and_survives_patch_and_digest() {
        let document = mapping_document();
        let payload = json!({"provider_id": document.source_provider_id, "name":"test", "target": document.target,
            "direction":"pull", "conflict_mode":"source_wins"});
        let (_, draft) = create_draft_from_sync_payload(payload.clone()).unwrap();
        assert_eq!(draft.absence_policy, AbsencePolicy::RetainAndReport);
        let mut invalid = payload;
        invalid["absence_policy"] = json!("unknown");
        assert!(create_draft_from_sync_payload(invalid).is_err());
        assert!(patch_draft_from_sync_payload(json!({"absence_policy": null}), &document).is_err());
        let mut destructive = document.clone();
        destructive.absence_policy = AbsencePolicy::DeleteSourceOwned;
        assert_eq!(
            patch_draft_from_sync_payload(json!({"name":"edit"}), &destructive)
                .unwrap()
                .absence_policy,
            AbsencePolicy::DeleteSourceOwned
        );
        assert_ne!(document.content_digest(), destructive.content_digest());
        assert_eq!(
            sync_mapping_configuration_response(&destructive, true).absence_policy,
            AbsencePolicy::DeleteSourceOwned
        );
        let decoded: MappingConfigDocument =
            serde_json::from_value(serde_json::to_value(&destructive).unwrap()).unwrap();
        assert_eq!(decoded.absence_policy, AbsencePolicy::DeleteSourceOwned);
    }

    #[test]
    fn patch_keeps_saved_selection_unless_wire_null_is_explicit() {
        let mut document = mapping_document();
        document.selection = Some(
            serde_json::from_value(json!({
                "filters": { "virtualization.virtual-machines": { "include_ids": ["vm-1"] } }
            }))
            .unwrap(),
        );
        let renamed = patch_draft_from_sync_payload(json!({"name": "renamed"}), &document).unwrap();
        assert_eq!(renamed.name, "renamed");
        assert_eq!(renamed.selection, document.selection);
        let cleared = patch_draft_from_sync_payload(json!({"selection": null}), &document).unwrap();
        assert!(cleared.selection.is_none());
    }

    #[test]
    fn preview_decodes_editor_transforms_into_domain_expressions() {
        let provider = Uuid::now_v7();
        let mapping_config = json!({
            "name": "Device name mapping",
            "source_provider_id": provider,
            "target": { "kind": "local_inventory" },
            "direction": "pull",
            "conflict_mode": "source_wins",
            "entity_mappings": [{
                "source_entity": "dcim.device",
                "target_entity": "device",
                "field_mappings": [
                    {
                        "source_field": "name",
                        "target_field": "name",
                        "forward_transform": { "operator": "trim", "args": { "field": "name" } },
                        "reverse_transform": null
                    },
                    {
                        "source_field": "serial",
                        "target_field": "serial",
                        "forward_transform": { "operator": "upper", "args": { "field": "serial" } },
                        "reverse_transform": null
                    }
                ]
            }]
        });

        let draft = draft_from_mapping_config_value(mapping_config).unwrap();
        let fields = &draft.entity_mappings[0].field_mappings;
        assert_eq!(
            fields[0].forward_transform,
            json!({ "op": "trim", "args": [{ "field": "name" }] })
        );
        assert_eq!(
            fields[1].forward_transform,
            json!({ "op": "upper", "args": [{ "field": "serial" }] })
        );
        assert!(fields[0].reverse_transform.is_none());
        assert!(fields[1].reverse_transform.is_none());
        assert!(
            validate_mapping_configuration(&draft)
                .iter()
                .all(|diagnostic| !diagnostic.is_error())
        );

        let sample = json!({ "name": "  core-sw-01  ", "serial": "ab12cd" });
        assert_eq!(
            evaluate_expression(
                &fields[0].forward_transform,
                &sample,
                TransformDirection::Forward,
            )
            .unwrap(),
            json!("core-sw-01")
        );
        assert_eq!(
            evaluate_expression(
                &fields[1].forward_transform,
                &sample,
                TransformDirection::Forward,
            )
            .unwrap(),
            json!("AB12CD")
        );
    }

    /// Preview request body in the shape the editor sends (mapping-config body
    /// also carries `provider_id` so the persistence entry accepts it).
    fn concat_mapping_config(forward_transform: Value) -> Value {
        let provider = Uuid::now_v7();
        json!({
            "provider_id": provider,
            "source_provider_id": provider,
            "name": "Device name mapping",
            "target": { "kind": "local_inventory" },
            "direction": "pull",
            "conflict_mode": "source_wins",
            "entity_mappings": [{
                "source_entity": "dcim.device",
                "target_entity": "device",
                "field_mappings": [{
                    "source_field": "name",
                    "target_field": "name",
                    "forward_transform": forward_transform,
                    "reverse_transform": null
                }]
            }]
        })
    }

    fn concat_forward(draft: &MappingConfigurationDraft) -> Value {
        draft.entity_mappings[0].field_mappings[0]
            .forward_transform
            .clone()
    }

    #[test]
    fn concat_editor_operands_preview_and_persist_in_canonical_form() {
        let mapping_config = concat_mapping_config(json!({
            "operator": "concat",
            "args": {
                "operands": [
                    { "kind": "field", "value": "site.slug" },
                    { "kind": "literal", "value": "-" },
                    { "kind": "field", "value": "name" }
                ]
            }
        }));
        let canonical = json!({
            "op": "concat",
            "args": [
                { "field": "site.slug" },
                { "literal": "-" },
                { "field": "name" }
            ]
        });

        // Preview entry point.
        let draft = draft_from_mapping_config_value(mapping_config.clone()).unwrap();
        assert_eq!(concat_forward(&draft), canonical);
        assert!(
            validate_mapping_configuration(&draft)
                .iter()
                .all(|diagnostic| !diagnostic.is_error())
        );
        let sample = json!({ "site": { "slug": "dc1" }, "name": "core-sw-01" });
        assert_eq!(
            evaluate_expression(
                &concat_forward(&draft),
                &sample,
                TransformDirection::Forward,
            )
            .unwrap(),
            json!("dc1-core-sw-01")
        );

        // Persistence entry point stores the same canonical expression.
        let (_, created) = create_draft_from_sync_payload(mapping_config).unwrap();
        assert_eq!(concat_forward(&created), canonical);
        assert_eq!(
            evaluate_expression(
                &concat_forward(&created),
                &sample,
                TransformDirection::Forward,
            )
            .unwrap(),
            json!("dc1-core-sw-01")
        );
    }

    #[test]
    fn concat_saved_expression_reads_back_as_editor_operands() {
        let saved = json!({
            "op": "concat",
            "args": [
                { "field": "site.slug" },
                { "literal": "-" },
                { "field": "name" },
                { "sep": "/" }
            ]
        });
        let editor = sync_transform_from_domain(&saved);
        assert_eq!(
            editor,
            json!({
                "operator": "concat",
                "args": {
                    "operands": [
                        { "kind": "field", "value": "site.slug" },
                        { "kind": "literal", "value": "-" },
                        { "kind": "field", "value": "name" }
                    ],
                    "sep": "/"
                }
            })
        );

        // Editing and saving the read-back form keeps the saved expression,
        // including the separator the args form does not render.
        let resaved = draft_from_mapping_config_value(concat_mapping_config(editor)).unwrap();
        assert_eq!(concat_forward(&resaved), saved);
        let sample = json!({ "site": { "slug": "dc1" }, "name": "core-sw-01" });
        assert_eq!(
            evaluate_expression(
                &concat_forward(&resaved),
                &sample,
                TransformDirection::Forward
            )
            .unwrap(),
            json!("dc1/-/core-sw-01")
        );

        // Every other saved shape stays lossless: a part mixing keys, a nested
        // operator (which the evaluator resolves before `literal`), and plain
        // scalars keep their own type instead of being retyped as text.
        for opaque in [
            json!(null),
            json!(7),
            json!("plain"),
            json!(["a"]),
            json!({ "literal": null }),
            json!({ "operator": "concat", "canonical_json": "data" }),
            json!({ "literal": { "operator": "concat", "canonical_json": "data" } }),
            json!({ "op": "literal", "args": [{ "operator": "concat", "canonical_json": "data" }] }),
            json!({ "op": "lookup", "args": [{ "operator": "concat", "canonical_json": "data", "core-sw-01": "found" }, { "field": "name" }] }),
            json!({ "field": "name", "literal": "-" }),
            json!({ "op": "upper", "args": [{ "field": "name" }], "literal": "-" }),
            json!({ "op": "upper", "args": [{ "field": "name" }] }),
            json!({ "field": "name", "extra": true }),
        ] {
            let saved = json!({
                "op": "concat",
                "args": [{ "field": "site.slug" }, opaque, { "field": "name" }]
            });
            let editor = sync_transform_from_domain(&saved);
            assert_eq!(editor["operator"], "concat");
            let wire = serde_json::to_string(&editor).unwrap();
            let received: Value = serde_json::from_str(&wire).unwrap();
            let payload = concat_mapping_config(received);
            let preview = draft_from_mapping_config_value(payload.clone()).unwrap();
            let created = create_draft_from_sync_payload(payload).unwrap().1;
            for draft in [preview, created] {
                let restored = concat_forward(&draft);
                assert_eq!(restored, saved);
                assert!(
                    validate_mapping_configuration(&draft)
                        .iter()
                        .all(|diagnostic| !diagnostic.is_error())
                );
                assert_eq!(
                    evaluate_expression(&restored, &sample, TransformDirection::Forward).unwrap(),
                    evaluate_expression(&saved, &sample, TransformDirection::Forward).unwrap()
                );
            }
        }

        let saved = json!({
            "op": "concat",
            "args": [{ "field": "name" }, { "literal": "!" }],
            "operator": "metadata",
            "canonical_json": { "nested": 9007199254740993_u64 },
            "extra": true
        });
        let editor = sync_transform_from_domain(&saved);
        assert!(
            editor
                .get("canonical_json")
                .and_then(Value::as_str)
                .is_some()
        );
        let wire = serde_json::to_string(&editor).unwrap();
        let received: Value = serde_json::from_str(&wire).unwrap();
        let payload = concat_mapping_config(received);
        let preview = draft_from_mapping_config_value(payload.clone()).unwrap();
        let created = create_draft_from_sync_payload(payload).unwrap().1;
        for draft in [preview, created] {
            assert_eq!(concat_forward(&draft), saved);
            assert_eq!(
                evaluate_expression(
                    &concat_forward(&draft),
                    &sample,
                    TransformDirection::Forward
                )
                .unwrap(),
                json!("core-sw-01!")
            );
        }
    }

    #[test]
    fn opaque_concat_roundtrips_uint_through_wire_and_evaluator() {
        let saved = json!({
            "op": "concat",
            "args": [{ "literal": 9007199254740993_u64 }, { "literal": "-" }, { "field": "name" }]
        });
        let editor = sync_transform_from_domain(&saved);
        let wire = serde_json::to_string(&editor).unwrap();
        let received: Value = serde_json::from_str(&wire).unwrap();
        let payload = concat_mapping_config(received);
        let preview = draft_from_mapping_config_value(payload.clone()).unwrap();
        let (_, created) = create_draft_from_sync_payload(payload).unwrap();
        for draft in [preview, created] {
            assert_eq!(concat_forward(&draft), saved);
            assert!(
                validate_mapping_configuration(&draft)
                    .iter()
                    .all(|diagnostic| !diagnostic.is_error())
            );
            assert_eq!(
                evaluate_expression(
                    &concat_forward(&draft),
                    &json!({ "name": "router" }),
                    TransformDirection::Forward
                )
                .unwrap(),
                json!("9007199254740993-router")
            );
        }
    }

    #[test]
    fn opaque_concat_rejects_ambiguous_or_invalid_wrappers() {
        for wrapper in [
            json!({ "operator": "trim", "canonical_json": "{\"op\":\"concat\",\"args\":[1,2]}" }),
            json!({ "operator": "concat", "canonical_json": "{\"op\":\"trim\",\"args\":[1,2]}" }),
            json!({ "operator": "concat", "canonical_json": "{\"op\":\"concat\",\"args\":{}}" }),
            json!({ "operator": "concat", "canonical_json": "{" }),
            json!({ "operator": "concat", "canonical_json": "{\"op\":\"concat\",\"op\":\"concat\",\"args\":[1,2]}" }),
            json!({ "operator": "concat", "canonical_json": "{\"op\":\"concat\",\"args\":[1,2]}", "args": {} }),
            json!({ "operator": "concat", "canonical_json": "{\"op\":\"concat\",\"args\":[1,2]}", "op": "concat" }),
            json!({ "operator": "concat", "canonical_json": "{\"operator\":\"concat\",\"canonical_json\":\"{}\"}" }),
            json!({ "operator": "concat", "canonical_json": "{\"op\":\"concat\",\"args\":[1],\"args\":[2]}" }),
            json!({ "operator": "concat", "canonical_json": "{\"op\":\"concat\",\"args\":[{\"field\":\"name\"},{\"literal\":\"x\"}]}" }),
        ] {
            assert!(matches!(
                draft_from_mapping_config_value(concat_mapping_config(wrapper)),
                Err(AppError::Validation(_))
            ));
        }
    }

    #[test]
    fn concat_invalid_operands_are_rejected_not_dropped() {
        let field = json!({ "kind": "field", "value": "name" });
        let valid = json!([field, {"kind":"literal", "value":"!"}]);
        let mut invalid = vec![
            json!({}),
            json!({"operands":[field]}),
            json!({"operands":[field,{"kind":"expression","value":"name"}]}),
            json!({"operands":[field,{"kind":"literal","value":"x","extra":true}]}),
            json!({"operands":valid,"sep":null}),
            json!({"operands":valid,"sep":1}),
        ];
        for path in ["", ".", "..", " . "] {
            invalid.push(json!({"operands":[field, {"kind":"field","value":path}]}));
        }
        for args in invalid {
            let draft = concat_mapping_config(json!({"operator":"concat", "args":args}));
            assert!(matches!(
                draft_from_mapping_config_value(draft),
                Err(AppError::Validation(_))
            ));
        }
    }
}
