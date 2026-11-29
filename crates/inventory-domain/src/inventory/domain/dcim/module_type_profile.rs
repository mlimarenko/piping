use crate::errors::AppError;
use crate::shared::json_schema::{compile_offline_schema, validate_against_schema};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Compile the supplied JSON Schema via the shared offline compiler
/// (`crates/inventory-domain/src/shared/json_schema.rs`).
pub fn profile_validator(schema: &serde_json::Value) -> Result<jsonschema::Validator, AppError> {
    compile_offline_schema(schema)
}

pub fn validate_profile_attributes(
    schema: Option<&serde_json::Value>,
    attributes: Option<&serde_json::Value>,
) -> Result<(), AppError> {
    if let Some(schema) = schema {
        let empty = serde_json::Value::Null;
        validate_against_schema(
            schema,
            attributes.unwrap_or(&empty),
            "attribute_data",
        )?;
    }
    Ok(())
}

/// Schema describing the attributes of a module type.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct ModuleTypeProfile {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub comments: String,
    pub schema: Option<serde_json::Value>,
    pub owner_id: Option<Uuid>,
    pub custom_fields: serde_json::Value,
    pub tags: Vec<String>,
    pub created: Option<chrono::DateTime<chrono::Utc>>,
    pub last_updated: Option<chrono::DateTime<chrono::Utc>>,
}
