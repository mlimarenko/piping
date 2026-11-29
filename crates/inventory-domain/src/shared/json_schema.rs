//! Shared offline JSON Schema compiler and validator (`PIP-376`, `PIP-375`).
//!
//! Single canonical owner for compiling and validating untrusted JSON Schemas
//! across Module Type Profiles, Config Context Profiles, and JSON Custom Fields:
//! - Strictly offline: rejects remote/file `$ref`, `$dynamicRef`, and non-local
//!   external URI references (`http:`, `https:`, `file:`, `ftp:`, `data:`, `//`).
//! - Bounded size (64 KiB) and nesting depth (16) to prevent resource exhaustion.
//! - Reports offending JSON instance paths (`instance_path`) without leaking
//!   offending values (safe for restricted/secret-adjacent data).

use serde_json::Value;

use crate::errors::AppError;

pub const MAX_SCHEMA_BYTES: usize = 64 * 1024;
pub const MAX_SCHEMA_DEPTH: usize = 16;

fn check_schema_safety(value: &Value, depth: usize) -> Result<(), AppError> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(AppError::Validation(format!(
            "JSON schema exceeds maximum nesting depth of {MAX_SCHEMA_DEPTH}"
        )));
    }
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if matches!(key.as_str(), "$ref" | "$dynamicRef") {
                    let Some(reference) = child.as_str() else {
                        return Err(AppError::Validation(format!(
                            "JSON schema `{key}` must be a local JSON pointer string"
                        )));
                    };
                    let trimmed = reference.trim();
                    if !trimmed.starts_with('#') {
                        return Err(AppError::Validation(format!(
                            "JSON schema `{key}` must be a local fragment reference (`#/...`); external/remote/file refs are forbidden"
                        )));
                    }
                }
                check_schema_safety(child, depth + 1)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                check_schema_safety(item, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Compile an untrusted JSON Schema strictly offline with size, depth, and
/// local-only `$ref` enforcement.
pub fn compile_offline_schema(schema: &Value) -> Result<jsonschema::Validator, AppError> {
    if !schema.is_object() {
        return Err(AppError::Validation(
            "schema must be a JSON object".to_string(),
        ));
    }
    let serialized_len = serde_json::to_vec(schema)
        .map(|bytes| bytes.len())
        .unwrap_or(MAX_SCHEMA_BYTES + 1);
    if serialized_len > MAX_SCHEMA_BYTES {
        return Err(AppError::Validation(format!(
            "JSON schema exceeds maximum size of {MAX_SCHEMA_BYTES} bytes"
        )));
    }
    check_schema_safety(schema, 0)?;

    jsonschema::validator_for(schema)
        .map_err(|_| AppError::Validation("invalid JSON schema definition".to_string()))
}

/// Collect up to `max_paths` offending JSON instance paths without including
/// offending values.
pub fn collect_validation_paths(
    validator: &jsonschema::Validator,
    instance: &Value,
    max_paths: usize,
) -> Vec<String> {
    let mut paths = Vec::new();
    for error in validator.iter_errors(instance) {
        let path = error.instance_path().to_string();
        let display = if path.is_empty() {
            "/".to_string()
        } else {
            path
        };
        if !paths.contains(&display) {
            paths.push(display);
        }
        if paths.len() >= max_paths {
            break;
        }
    }
    paths
}

/// Validate `instance` against `schema` using the shared offline compiler.
/// Error messages report offending JSON paths only — never offending values.
pub fn validate_against_schema(
    schema: &Value,
    instance: &Value,
    subject_label: &str,
) -> Result<(), AppError> {
    let validator = compile_offline_schema(schema)?;
    let paths = collect_validation_paths(&validator, instance, 8);
    if paths.is_empty() {
        return Ok(());
    }
    Err(AppError::Validation(format!(
        "{subject_label} does not match schema at path(s): {}",
        paths.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_remote_and_file_refs() {
        let http_schema = json!({
            "type": "object",
            "properties": {
                "a": { "$ref": "https://example.com/schema.json" }
            }
        });
        assert!(compile_offline_schema(&http_schema).is_err());

        let file_schema = json!({
            "$ref": "file:///etc/passwd"
        });
        assert!(compile_offline_schema(&file_schema).is_err());
    }

    #[test]
    fn allows_local_fragment_refs_and_reports_paths_without_values() {
        let schema = json!({
            "type": "object",
            "$defs": {
                "port": { "type": "integer", "minimum": 1, "maximum": 65535 }
            },
            "properties": {
                "port": { "$ref": "#/$defs/port" },
                "secret_token": { "type": "string", "minLength": 10 }
            },
            "required": ["port"]
        });
        let valid = json!({ "port": 443, "secret_token": "super-secret-value" });
        assert!(validate_against_schema(&schema, &valid, "config").is_ok());

        let invalid = json!({ "port": "bad-secret-value", "secret_token": "tiny" });
        let err = validate_against_schema(&schema, &invalid, "config")
            .expect_err("invalid instance must fail");
        let msg = err.to_string();
        assert!(msg.contains("/port"), "expected /port in {msg}");
        assert!(
            !msg.contains("bad-secret-value") && !msg.contains("tiny"),
            "offending values must not leak into error: {msg}"
        );
    }
}
