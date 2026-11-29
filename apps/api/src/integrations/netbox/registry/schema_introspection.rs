use super::*;
use piping_inventory_domain::shared::json_schema::{
    MAX_SCHEMA_BYTES, MAX_SCHEMA_DEPTH, compile_offline_schema,
};

const LOCAL_SCHEMA_PREFIX: &str = "#/components/schemas/";
const SAMPLE_ENVELOPE_NODE_LIMIT: usize = 256;

struct SampleListShape<'a> {
    envelope: &'a Map<String, Value>,
    members: [(&'static str, SampleResponseSchema<'a>); 4],
    items: &'a Value,
}

#[derive(Clone, Copy)]
struct SampleResponseSchema<'a> {
    node: &'a Map<String, Value>,
    nullable: bool,
    write_only: bool,
}

struct EnvelopeProofBudget {
    nodes: usize,
    bytes: usize,
}

// Child declarations are proved separately. Keep only assertions on this
// value, and never pass the upstream schema or its references to the compiler.
fn sample_assertions(
    registry: &NetboxResourceRegistry,
    schema: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    let kind = schema.get("type")?.as_str()?;
    let scalar = matches!(kind, "string" | "integer" | "number" | "boolean");
    let number = matches!(kind, "integer" | "number");
    let mut assertions = Map::new();
    for (keyword, value) in schema {
        match keyword.as_str() {
            "type" | "nullable" | "readOnly" | "writeOnly" | "title" | "description"
            | "summary" | "example" | "examples" | "default" | "deprecated" | "externalDocs"
            | "xml" => continue,
            // OpenAPI formats are annotations here; the JSON type is checked separately.
            "format" if value.is_string() => continue,
            "properties" if kind == "object" && value.is_object() => continue,
            "items" if kind == "array" && value.is_object() => continue,
            "additionalProperties" if kind == "object" => {
                if value.as_bool() == Some(false) {
                    let declared = schema
                        .get("properties")
                        .and_then(Value::as_object)
                        .into_iter()
                        .flat_map(Map::keys)
                        .map(|name| (name.clone(), Value::Bool(true)))
                        .collect();
                    assertions.insert("properties".into(), Value::Object(declared));
                } else if value.as_bool() == Some(true)
                    || value.as_object().is_some_and(Map::is_empty)
                {
                    continue;
                } else {
                    return None;
                }
            }
            "enum" if scalar && value.as_array()?.iter().all(is_schema_scalar) => {}
            "const" if scalar && is_schema_scalar(value) => {}
            "minLength" | "maxLength" if kind == "string" && value.as_u64().is_some() => {}
            "pattern" if kind == "string" && value.as_str()?.len() <= 1024 => {}
            "minimum" | "maximum" | "multipleOf" if number && value.is_number() => {}
            "exclusiveMinimum" | "exclusiveMaximum" if number => {
                // OpenAPI 3.0 uses a boolean modifier; JSON Schema takes the bound itself.
                if let Some(exclusive) = value.as_bool() {
                    let bound = if keyword == "exclusiveMinimum" {
                        "minimum"
                    } else {
                        "maximum"
                    };
                    let bound = schema.get(bound)?.as_number()?;
                    if exclusive {
                        assertions.insert(keyword.clone(), Value::Number(bound.clone()));
                    }
                    continue;
                }
                if !value.is_number() {
                    return None;
                }
            }
            "minItems" | "maxItems" if kind == "array" && value.as_u64().is_some() => {}
            "uniqueItems" if kind == "array" && value.is_boolean() => {}
            "required" if kind == "object" => {
                // In an OpenAPI response, only proven write-only properties
                // leave the required set. Unknown declarations remain required.
                let properties = schema.get("properties").and_then(Value::as_object);
                let mut seen = HashSet::new();
                let mut required = Vec::new();
                for name in value.as_array()? {
                    let key = name.as_str()?;
                    if !seen.insert(key) {
                        return None;
                    }
                    let declaration = properties
                        .and_then(|properties| properties.get(key))
                        .and_then(|schema| registry.sample_response_schema(schema));
                    if !declaration.is_some_and(|schema| schema.write_only) {
                        required.push(name.clone());
                    }
                }
                if !required.is_empty() {
                    assertions.insert(keyword.clone(), Value::Array(required));
                }
                continue;
            }
            "minProperties" | "maxProperties" if kind == "object" && value.as_u64().is_some() => {}
            key if key.starts_with("x-") => continue,
            _ => return None,
        }
        assertions.insert(keyword.clone(), value.clone());
    }
    Some(assertions)
}

fn is_schema_scalar(value: &Value) -> bool {
    !matches!(value, Value::Object(_) | Value::Array(_))
}

fn take_property_assertions(schema: &mut Map<String, Value>) -> Map<String, Value> {
    match schema.remove("properties") {
        Some(Value::Object(properties)) => properties,
        _ => Map::new(),
    }
}

fn compile_sample_assertions(
    assertions: Map<String, Value>,
    remaining_bytes: &mut usize,
) -> Option<Option<jsonschema::Validator>> {
    if assertions.is_empty() {
        return Some(None);
    }
    let schema = Value::Object(assertions);
    let size = serde_json::to_vec(&schema).ok()?.len();
    if size > MAX_SCHEMA_BYTES {
        return None;
    }
    *remaining_bytes = remaining_bytes.checked_sub(size)?;
    let validator = if sample_has_pattern(&schema) {
        // This locally built schema has no reference keywords. Use the linear
        // engine here rather than enabling backtracking for provider patterns.
        jsonschema::options()
            .with_pattern_options(
                jsonschema::PatternOptions::regex()
                    .size_limit(MAX_SCHEMA_BYTES)
                    .dfa_size_limit(MAX_SCHEMA_BYTES),
            )
            .build(&schema)
            .ok()?
    } else {
        compile_offline_schema(&schema).ok()?
    };
    Some(Some(validator))
}

fn sample_has_pattern(schema: &Value) -> bool {
    schema.get("pattern").is_some()
        || schema.get("items").is_some_and(sample_has_pattern)
        || schema
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|properties| properties.values().any(sample_has_pattern))
}

impl NetboxResourceRegistry {
    /// Resolve a sample value and exclude anything that is not known to be readable.
    pub(crate) fn sample_read_schema<'a>(
        &'a self,
        schema: &'a Value,
    ) -> Option<(&'a Map<String, Value>, bool)> {
        let declaration = self.sample_response_schema(schema)?;
        (!declaration.write_only).then_some((declaration.node, declaration.nullable))
    }

    fn sample_response_schema<'a>(&'a self, schema: &'a Value) -> Option<SampleResponseSchema<'a>> {
        let mut current = schema;
        let mut nullable = None;
        let mut write_only = None;
        let mut read_only = false;
        for _ in 0..32 {
            let object = current.as_object()?;
            if [
                "oneOf",
                "anyOf",
                "not",
                "if",
                "then",
                "else",
                "dependencies",
                "dependentSchemas",
                "patternProperties",
                "prefixItems",
                "$id",
                "$dynamicRef",
                "$recursiveRef",
            ]
            .iter()
            .any(|key| object.contains_key(*key))
            {
                return None;
            }
            for (key, resolved) in [("nullable", &mut nullable), ("writeOnly", &mut write_only)] {
                if let Some(value) = object.get(key) {
                    let flag = value.as_bool()?;
                    if resolved.is_some_and(|previous| previous != flag) {
                        return None;
                    }
                    *resolved = Some(flag);
                }
            }
            if let Some(flag) = object.get("readOnly") {
                read_only |= flag.as_bool()?;
            }
            if read_only && write_only == Some(true) {
                return None;
            }
            let reference = object.get("$ref");
            let all_of = object.get("allOf");
            if reference.is_none() && all_of.is_none() {
                if !matches!(
                    object.get("type")?.as_str()?,
                    "string" | "integer" | "number" | "boolean" | "object" | "array"
                ) {
                    return None;
                }
                return Some(SampleResponseSchema {
                    node: object,
                    nullable: nullable.unwrap_or(false),
                    write_only: write_only.unwrap_or(false),
                });
            }
            // OpenAPI 3.0 Reference Object siblings cannot prove response access.
            if reference.is_some() && object.len() != 1 {
                return None;
            }
            // A single-member allOf can carry annotations, not a competing shape.
            if object.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "$ref"
                        | "allOf"
                        | "nullable"
                        | "readOnly"
                        | "writeOnly"
                        | "title"
                        | "summary"
                        | "description"
                        | "deprecated"
                        | "example"
                )
            }) {
                return None;
            }
            current = match (reference, all_of) {
                (Some(reference), None) => {
                    let name = reference.as_str()?.strip_prefix(LOCAL_SCHEMA_PREFIX)?;
                    if name.is_empty() || name.contains(['/', '~']) {
                        return None;
                    }
                    self.schemas()?.get(name)?
                }
                (None, Some(composition)) => match composition.as_array()?.as_slice() {
                    [schema] => schema,
                    _ => return None,
                },
                _ => return None,
            };
        }
        None
    }

    /// The items schema of the exact collection GET used by the repository.
    pub(crate) fn sample_list_items_schema(&self, entity: &str) -> Option<&Value> {
        Some(self.sample_list_shape(entity)?.items)
    }

    /// Validate the actual envelope before deserializing its optional links.
    pub(crate) fn sample_list_envelope_guard(
        &self,
        entity: &str,
    ) -> Option<Option<jsonschema::Validator>> {
        let shape = self.sample_list_shape(entity)?;
        let mut guard = sample_assertions(self, shape.envelope)?;
        let mut budget = EnvelopeProofBudget {
            nodes: SAMPLE_ENVELOPE_NODE_LIMIT,
            bytes: MAX_SCHEMA_BYTES,
        };
        let mut members = take_property_assertions(&mut guard);
        for (name, schema) in shape.members {
            // The record projection proves each item; the envelope proves the array.
            let item_depth = if name == "results" { None } else { Some(1) };
            let proof = self.sample_envelope_value_schema(schema, item_depth, &mut budget)?;
            members.insert(name.to_owned(), proof);
        }
        let declared = shape.envelope.get("properties")?.as_object()?;
        for required in guard
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let required = required.as_str()?;
            if !shape.members.iter().any(|(name, _)| *name == required) {
                let field = self.sample_response_schema(declared.get(required)?)?;
                let proof = self.sample_envelope_value_schema(field, Some(1), &mut budget)?;
                members.insert(required.to_owned(), proof);
            }
        }
        guard.insert("properties".into(), Value::Object(members));
        let mut remaining_bytes = MAX_SCHEMA_BYTES;
        compile_sample_assertions(guard, &mut remaining_bytes)
    }

    // Compile only selected response nodes. This expands local declarations into
    // a bounded JSON Schema, not into a second runtime validator.
    fn sample_envelope_value_schema(
        &self,
        declaration: SampleResponseSchema<'_>,
        depth: Option<usize>,
        budget: &mut EnvelopeProofBudget,
    ) -> Option<Value> {
        if declaration.write_only || depth.is_some_and(|depth| depth * 2 + 2 > MAX_SCHEMA_DEPTH) {
            return None;
        }
        budget.nodes = budget.nodes.checked_sub(1)?;
        let schema = declaration.node;
        let kind = schema.get("type")?.as_str()?;
        let mut assertions = sample_assertions(self, schema)?;
        assertions.insert(
            "type".into(),
            if declaration.nullable {
                Value::Array(vec![
                    Value::String(kind.into()),
                    Value::String("null".into()),
                ])
            } else {
                Value::String(kind.into())
            },
        );
        let size = serde_json::to_vec(&assertions).ok()?.len();
        budget.bytes = budget.bytes.checked_sub(size)?;

        match (kind, depth) {
            ("array", Some(depth)) => {
                let item = self.sample_response_schema(schema.get("items")?)?;
                let item = self.sample_envelope_value_schema(item, Some(depth + 1), budget)?;
                assertions.insert("items".into(), item);
            }
            ("object", Some(depth)) => {
                let declared = schema.get("properties").and_then(Value::as_object);
                let missing_declaration = assertions
                    .get("required")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .any(|name| name.as_str().and_then(|name| declared?.get(name)).is_none());
                if missing_declaration {
                    return None;
                }
                let mut properties = take_property_assertions(&mut assertions);
                for (name, child) in declared.into_iter().flatten() {
                    let child = self.sample_response_schema(child)?;
                    if !child.write_only {
                        let proof =
                            self.sample_envelope_value_schema(child, Some(depth + 1), budget)?;
                        properties.insert(name.clone(), proof);
                    }
                }
                if !properties.is_empty() {
                    assertions.insert("properties".into(), Value::Object(properties));
                }
            }
            _ => {}
        }
        Some(Value::Object(assertions))
    }

    pub(crate) fn sample_value_guard(
        &self,
        schema: &Map<String, Value>,
        remaining_bytes: &mut usize,
    ) -> Option<Option<jsonschema::Validator>> {
        compile_sample_assertions(sample_assertions(self, schema)?, remaining_bytes)
    }

    fn sample_list_shape(&self, entity: &str) -> Option<SampleListShape<'_>> {
        let (app, collection) = entity.split_once('.')?;
        if app.is_empty() || collection.is_empty() || collection.contains('.') {
            return None;
        }
        let descriptor = self.get_descriptor(entity)?;
        let canonical = format!("api/{app}/{collection}/");
        if descriptor.list_path != canonical || !descriptor.supports_operation("list") {
            return None;
        }
        let path = format!("/{canonical}");
        let path_item = self.schema.get("paths")?.get(&path)?.as_object()?;
        let response = path_item.get("get")?.get("responses")?.get("200")?;
        if path_item.contains_key("$ref") || response.get("$ref").is_some() {
            return None;
        }
        let schema = self.extract_json_schema_from_content(response.get("content"))?;
        let (envelope, _) = self.sample_read_schema(schema)?;
        if envelope.get("type")?.as_str()? != "object" {
            return None;
        }
        let properties = envelope.get("properties")?.as_object()?;
        let member = |name: &str, kind: &str| {
            let schema = self.sample_response_schema(properties.get(name)?)?;
            (!schema.write_only
                && schema.node.get("type")?.as_str()? == kind
                && (kind != "string" || schema.nullable))
                .then_some(schema)
        };
        let results = member("results", "array")?;
        Some(SampleListShape {
            envelope,
            members: [
                ("count", member("count", "integer")?),
                ("next", member("next", "string")?),
                ("previous", member("previous", "string")?),
                ("results", results),
            ],
            items: results.node.get("items")?,
        })
    }

    pub(super) fn extract_fields_meta(
        &self,
        resource_key: &str,
        request_schema_name: Option<&str>,
        response_schema_name: Option<&str>,
    ) -> Vec<FieldMeta> {
        let schemas = self.schemas();
        let mut schema_def = None;
        let mut chosen_name = None;

        for name in [request_schema_name, response_schema_name]
            .into_iter()
            .flatten()
        {
            if let Some(schema) = schemas.and_then(|s| s.get(name))
                && schema.is_object()
            {
                schema_def = Some(schema);
                chosen_name = Some(name.to_string());
                break;
            }
        }

        if schema_def.is_none() {
            let resource_name = resource_key.split('.').next_back().unwrap_or(resource_key);
            let singular = resource_name.strip_suffix('s').unwrap_or(resource_name);
            let singular = singular.replace(['-', '_'], " ");
            let schema_name = singular
                .split_whitespace()
                .map(|part| {
                    let mut chars = part.chars();
                    match chars.next() {
                        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                        None => "".to_string(),
                    }
                })
                .collect::<String>();
            let resource_capitalized = resource_name
                .chars()
                .next()
                .map(|first| first.to_ascii_uppercase().to_string() + &resource_name[1..])
                .unwrap_or_else(|| resource_name.to_string());
            let schema_variants = vec![
                format!("{}Request", schema_name),
                schema_name.clone(),
                format!("{}Serializer", schema_name),
                resource_capitalized.clone(),
                format!("{}Request", resource_capitalized),
                format!("{}Serializer", resource_capitalized),
            ];
            if let Some(schemas) = schemas {
                for variant in schema_variants {
                    if let Some(schema) = schemas.get(&variant)
                        && schema.is_object()
                    {
                        schema_def = Some(schema);
                        chosen_name = Some(variant);
                        break;
                    }
                }
            }
        }

        let Some(schema_def) = schema_def else {
            piping_inventory_domain::observability::log_event(
                piping_inventory_domain::observability::LogLevel::Debug,
                "integration.netbox.registry.schema_component.missing",
                piping_inventory_domain::observability::EventFields::default()
                    .with_operation("netbox.registry.extract_fields_meta")
                    .with_resource("integration_call", "netbox.registry")
                    .with_context("provider", "netbox")
                    .with_context("resource_key", resource_key.to_string())
                    .with_context("request_schema", format!("{:?}", request_schema_name))
                    .with_context("response_schema", format!("{:?}", response_schema_name)),
            );
            return Vec::new();
        };

        let mut read_only_map: HashMap<String, bool> = HashMap::new();
        if let Some(response_schema_name) = response_schema_name
            && let Some(response_def) = schemas.and_then(|s| s.get(response_schema_name))
            && let Some(props) = response_def.get("properties").and_then(Value::as_object)
        {
            for (fname, fschema) in props {
                if fschema
                    .get("readOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    read_only_map.insert(fname.to_string(), true);
                }
            }
        }

        let Some(properties) = schema_def.get("properties").and_then(Value::as_object) else {
            return Vec::new();
        };
        let required_fields: HashSet<String> = schema_def
            .get("required")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect::<HashSet<_>>()
            })
            .unwrap_or_default();

        let mut fields_meta = Vec::new();
        let mut field_names: HashSet<String> = HashSet::new();
        for (field_name, field_schema) in properties {
            let Some(field_schema) = field_schema.as_object() else {
                continue;
            };

            let choices = self.extract_choices(field_schema);
            let description = field_schema.get("description").and_then(Value::as_str);
            let help_text = self.clean_help_text(description, choices.as_ref());

            let field_metadata = FieldMeta {
                name: field_name.to_string(),
                field_type: self.infer_openapi_type(field_schema),
                required: required_fields.contains(field_name),
                read_only: field_schema
                    .get("readOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || read_only_map.get(field_name).copied().unwrap_or(false),
                description: help_text.unwrap_or_default(),
                max_length: field_schema.get("maxLength").cloned(),
                minimum: field_schema.get("minimum").cloned(),
                maximum: field_schema.get("maximum").cloned(),
                pattern: field_schema
                    .get("pattern")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string()),
                choices,
                ref_resource_key: self.extract_ref_resource_key(field_schema),
                default: field_schema.get("default").cloned(),
            };

            field_names.insert(field_name.to_string());
            fields_meta.push(field_metadata);
        }

        // Add read-only fields from response schema that are not in request schema
        if let Some(response_schema_name) = response_schema_name
            && let Some(response_def) = schemas.and_then(|s| s.get(response_schema_name))
            && let Some(props) = response_def.get("properties").and_then(Value::as_object)
        {
            for (fname, fschema) in props {
                if field_names.contains(fname) {
                    continue;
                }
                let Some(fschema) = fschema.as_object() else {
                    continue;
                };
                if !fschema
                    .get("readOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    continue;
                }
                let choices = self.extract_choices(fschema);
                let description = fschema.get("description").and_then(Value::as_str);
                let help_text = self.clean_help_text(description, choices.as_ref());
                fields_meta.push(FieldMeta {
                    name: fname.to_string(),
                    field_type: self.infer_openapi_type(fschema),
                    required: false,
                    read_only: true,
                    description: help_text.unwrap_or_default(),
                    max_length: fschema.get("maxLength").cloned(),
                    minimum: fschema.get("minimum").cloned(),
                    maximum: fschema.get("maximum").cloned(),
                    pattern: fschema
                        .get("pattern")
                        .and_then(Value::as_str)
                        .map(|s| s.to_string()),
                    choices,
                    ref_resource_key: self.extract_ref_resource_key(fschema),
                    default: fschema.get("default").cloned(),
                });
            }
        }

        piping_inventory_domain::observability::log_event(
            piping_inventory_domain::observability::LogLevel::Debug,
            "integration.netbox.registry.fields_extracted",
            piping_inventory_domain::observability::EventFields::default()
                .with_operation("netbox.registry.extract_fields_meta")
                .with_resource("integration_call", "netbox.registry")
                .with_status("ok")
                .with_context("provider", "netbox")
                .with_context("resource_key", resource_key.to_string())
                .with_context("field_count", fields_meta.len().to_string())
                .with_context("schema_name", format!("{:?}", chosen_name)),
        );
        fields_meta
    }

    pub(super) fn schema_has_field(&self, schema_name: Option<&str>, field_name: &str) -> bool {
        let Some(schema_name) = schema_name else {
            return false;
        };
        let Some(schemas) = self.schemas() else {
            return false;
        };
        let Some(schema_def) = schemas.get(schema_name) else {
            return false;
        };
        let Some(properties) = schema_def.get("properties").and_then(Value::as_object) else {
            return false;
        };
        properties.contains_key(field_name)
    }

    pub(super) fn schemas(&self) -> Option<&Map<String, Value>> {
        self.schema
            .get("components")
            .and_then(Value::as_object)
            .and_then(|components| components.get("schemas"))
            .and_then(Value::as_object)
    }

    pub(super) fn schema_ref_to_name(&self, reference: &str) -> Option<String> {
        if reference.starts_with(LOCAL_SCHEMA_PREFIX) {
            return Some(
                reference
                    .trim_start_matches(LOCAL_SCHEMA_PREFIX)
                    .to_string(),
            );
        }
        if reference.contains("/schemas/") {
            return reference.split('/').next_back().map(ToString::to_string);
        }
        None
    }

    pub(super) fn iter_schema_ref_names(&self, node: &Value) -> Vec<String> {
        let mut names = Vec::new();
        fn walk(value: &Value, names: &mut Vec<String>, registry: &NetboxResourceRegistry) {
            match value {
                Value::Object(map) => {
                    if let Some(Value::String(reference)) = map.get("$ref")
                        && let Some(name) = registry.schema_ref_to_name(reference)
                    {
                        names.push(name);
                    }
                    for child in map.values() {
                        walk(child, names, registry);
                    }
                }
                Value::Array(list) => {
                    for child in list {
                        walk(child, names, registry);
                    }
                }
                _ => {}
            }
        }
        walk(node, &mut names, self);
        names
    }

    pub(super) fn normalize_schema_base_name(&self, name: &str) -> String {
        let mut base = name.to_string();
        let prefixes = ["Brief", "Nested", "Patched"];
        let suffixes = ["Request", "Serializer"];
        let mut changed = true;
        while changed {
            changed = false;
            for prefix in prefixes {
                if base.starts_with(prefix) && base.len() > prefix.len() {
                    base = base[prefix.len()..].to_string();
                    changed = true;
                }
            }
            for suffix in suffixes {
                if base.ends_with(suffix) && base.len() > suffix.len() {
                    base = base[..base.len() - suffix.len()].to_string();
                    changed = true;
                }
            }
        }
        base
    }

    pub(super) fn map_ref_schema_name_to_resource_key(
        &self,
        ref_schema_name: &str,
    ) -> Option<String> {
        let base = self.normalize_schema_base_name(ref_schema_name);
        self.schema_base_name_to_resource_key.get(&base).cloned()
    }

    pub(super) fn extract_json_schema_from_content<'a>(
        &self,
        content: Option<&'a Value>,
    ) -> Option<&'a Value> {
        let content = content?.as_object()?;
        let json_content = content.get("application/json")?.as_object()?;
        json_content.get("schema")
    }

    pub(super) fn extract_response_schema_name(&self, operation: Option<&Value>) -> Option<String> {
        let operation = operation?.as_object()?;
        let responses = operation.get("responses")?.as_object()?;

        for status in ["200", "201"] {
            if let Some(resp) = responses.get(status).and_then(Value::as_object)
                && let Some(schema) = self.extract_json_schema_from_content(resp.get("content"))
            {
                let refs = self.iter_schema_ref_names(schema);
                if let Some(first) = refs.first() {
                    return Some(first.to_string());
                }
            }
        }

        for resp in responses.values() {
            if let Some(resp) = resp.as_object()
                && let Some(schema) = self.extract_json_schema_from_content(resp.get("content"))
            {
                let refs = self.iter_schema_ref_names(schema);
                if let Some(first) = refs.first() {
                    return Some(first.to_string());
                }
            }
        }
        None
    }

    pub(super) fn extract_request_schema_name(&self, operation: Option<&Value>) -> Option<String> {
        let operation = operation?.as_object()?;
        let request_body = operation.get("requestBody")?.as_object()?;
        let schema = self.extract_json_schema_from_content(request_body.get("content"))?;
        let refs = self.iter_schema_ref_names(schema);
        refs.first().cloned()
    }

    pub(super) fn infer_openapi_type(&self, schema: &Map<String, Value>) -> String {
        if let Some(Value::String(t)) = schema.get("type") {
            return t.to_string();
        }
        if schema.get("items").and_then(Value::as_object).is_some() {
            return "array".to_string();
        }
        for key in ["oneOf", "anyOf", "allOf"] {
            if let Some(Value::Array(variants)) = schema.get(key) {
                let mut inferred = Vec::new();
                for variant in variants {
                    if let Some(variant) = variant.as_object() {
                        inferred.push(self.infer_openapi_type(variant));
                    }
                }
                for preferred in ["integer", "number", "string", "boolean", "array", "object"] {
                    if inferred.iter().any(|t| t == preferred) {
                        return preferred.to_string();
                    }
                }
            }
        }
        if schema.contains_key("$ref") {
            return "object".to_string();
        }
        "string".to_string()
    }

    pub(super) fn enum_desc_line_re() -> &'static Regex {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| {
            // Compile-time-constant pattern; a parse failure is a programmer
            // error caught deterministically at first use, not a runtime condition.
            #[expect(clippy::expect_used, reason = "compile-time-constant pattern; a parse failure would be a programmer error")]
            Regex::new(r"^\s*\*\s*`(?P<value>[^`]+)`\s*-\s*(?P<label>.+?)\s*$")
                .expect("enum description regex should compile")
        })
    }

    pub(super) fn parse_enum_description_labels(
        &self,
        description: &str,
    ) -> HashMap<String, String> {
        let mut mapping = HashMap::new();
        for line in description.lines() {
            if let Some(caps) = Self::enum_desc_line_re().captures(line) {
                let value = caps.name("value").map(|m| m.as_str()).unwrap_or("").trim();
                let label = caps.name("label").map(|m| m.as_str()).unwrap_or("").trim();
                if !value.is_empty() && !label.is_empty() {
                    mapping.insert(value.to_string(), label.to_string());
                }
            }
        }
        mapping
    }

    pub(super) fn extract_choices(&self, schema: &Map<String, Value>) -> Option<Vec<FieldChoice>> {
        if let Some(extracted) = self.extract_choices_from_enum_values(schema) {
            return Some(extracted);
        }
        if let Some(extracted) = self.extract_choices_from_value_label_object(schema) {
            return Some(extracted);
        }
        self.extract_choices_from_variants(schema)
    }

    pub(super) fn extract_choices_from_enum_values(
        &self,
        schema: &Map<String, Value>,
    ) -> Option<Vec<FieldChoice>> {
        let enum_values = schema.get("enum").and_then(Value::as_array)?;
        let labels = schema
            .get("description")
            .and_then(Value::as_str)
            .map(|desc| self.parse_enum_description_labels(desc))
            .unwrap_or_default();

        let mut out = Vec::new();
        for value in enum_values {
            if !matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_)) {
                continue;
            }
            let label = value
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| value.to_string());
            out.push(FieldChoice {
                value: value.clone(),
                label: labels.get(&label).cloned().unwrap_or(label),
            });
        }

        if out.is_empty() {
            return None;
        }
        Some(out)
    }

    pub(super) fn extract_choices_from_value_label_object(
        &self,
        schema: &Map<String, Value>,
    ) -> Option<Vec<FieldChoice>> {
        if schema.get("type") != Some(&Value::String("object".to_string())) {
            return None;
        }

        let props = schema.get("properties").and_then(Value::as_object)?;
        let value_schema = props.get("value").and_then(Value::as_object)?;
        let label_schema = props.get("label").and_then(Value::as_object)?;
        let value_enum = value_schema.get("enum").and_then(Value::as_array)?;
        let label_enum = label_schema.get("enum").and_then(Value::as_array)?;
        if value_enum.len() != label_enum.len() {
            return None;
        }

        let mut paired = Vec::new();
        for (value, label) in value_enum.iter().zip(label_enum.iter()) {
            if !matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_)) {
                continue;
            }
            let label_str = label
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| value.to_string());
            paired.push(FieldChoice {
                value: value.clone(),
                label: label_str,
            });
        }

        if paired.is_empty() {
            return None;
        }
        Some(paired)
    }

    pub(super) fn extract_choices_from_variants(
        &self,
        schema: &Map<String, Value>,
    ) -> Option<Vec<FieldChoice>> {
        for key in ["oneOf", "anyOf", "allOf"] {
            let Some(Value::Array(variants)) = schema.get(key) else {
                continue;
            };
            for variant in variants {
                let Some(variant) = variant.as_object() else {
                    continue;
                };
                if let Some(extracted) = self.extract_choices(variant) {
                    return Some(extracted);
                }
            }
        }
        None
    }

    pub(super) fn clean_help_text(
        &self,
        description: Option<&str>,
        choices: Option<&Vec<FieldChoice>>,
    ) -> Option<String> {
        let description = description?;
        let Some(choices) = choices else {
            return Some(description.to_string());
        };
        if choices.is_empty() {
            return Some(description.to_string());
        }
        let all_enum_lines = description
            .lines()
            .filter(|line| !line.trim().is_empty())
            .all(|line| Self::enum_desc_line_re().is_match(line));
        if all_enum_lines {
            return None;
        }
        Some(description.to_string())
    }

    pub(super) fn extract_ref_resource_key(&self, schema: &Map<String, Value>) -> Option<String> {
        let refs = self.iter_schema_ref_names(&Value::Object(schema.clone()));
        for ref_name in refs {
            if let Some(mapped) = self.map_ref_schema_name_to_resource_key(&ref_name) {
                return Some(mapped);
            }
        }
        None
    }
}
