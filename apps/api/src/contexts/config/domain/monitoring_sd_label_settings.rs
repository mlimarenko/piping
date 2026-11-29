use std::collections::{BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use piping_inventory_domain::errors::AppError;

/// Maximum number of custom fields that may be allowlisted into Prometheus HTTP SD labels.
pub const SD_CUSTOM_FIELD_MAX_COUNT: usize = 16;

/// Maximum byte length of a single custom-field label value emitted into Prometheus HTTP SD.
pub const SD_CUSTOM_FIELD_MAX_VALUE_LEN: usize = 128;

/// Prefix applied to all allowlisted custom-field SD labels so they cannot collide with built-in labels.
pub const SD_CUSTOM_FIELD_LABEL_PREFIX: &str = "piping_cf_";

/// Non-secret scalar custom field types eligible for Prometheus HTTP SD metadata.
/// `longtext`, `json`, `multiselect`, `object`, and `multiobject` are denied by default
/// to protect label cardinality and prevent structured/secret payloads in SD feeds.
pub const SD_CUSTOM_FIELD_ALLOWED_TYPES: &[&str] = &[
    "text", "integer", "decimal", "boolean", "date", "datetime", "url", "select",
];

/// Minimal descriptor of an allowlisted custom field definition used during SD label projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdCustomFieldDescriptor {
    pub id: Uuid,
    pub name: String,
    pub field_type: String,
    pub is_secret: bool,
}

/// Returns true iff a custom field definition is eligible for SD metadata emission.
pub fn is_sd_custom_field_eligible(field_type: &str, is_secret: bool) -> bool {
    !is_secret && SD_CUSTOM_FIELD_ALLOWED_TYPES.contains(&field_type)
}

/// Normalizes a custom field name into a stable Prometheus label name `piping_cf_<name>`.
pub fn normalize_sd_custom_field_label(name: &str) -> Result<String, AppError> {
    let mut normalized = String::new();
    let mut prev_underscore = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            normalized.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !normalized.is_empty() {
            normalized.push('_');
            prev_underscore = true;
        }
    }
    while normalized.ends_with('_') {
        normalized.pop();
    }
    if normalized.is_empty() {
        return Err(AppError::Validation(format!(
            "Custom field '{name}' cannot be normalized into a valid Prometheus label"
        )));
    }
    Ok(format!("{SD_CUSTOM_FIELD_LABEL_PREFIX}{normalized}"))
}

/// Validates a candidate set of allowlisted custom field descriptors before persisting settings.
pub fn validate_sd_custom_field_allowlist(
    requested_ids: &[Uuid],
    descriptors: &[SdCustomFieldDescriptor],
) -> Result<(), AppError> {
    if requested_ids.len() > SD_CUSTOM_FIELD_MAX_COUNT {
        return Err(AppError::Validation(format!(
            "At most {SD_CUSTOM_FIELD_MAX_COUNT} custom fields may be exported to SD metadata"
        )));
    }
    let by_id: HashMap<Uuid, &SdCustomFieldDescriptor> =
        descriptors.iter().map(|d| (d.id, d)).collect();
    let mut seen_labels: HashSet<String> = HashSet::new();
    for id in requested_ids {
        let Some(desc) = by_id.get(id) else {
            return Err(AppError::Validation(format!(
                "Custom field definition {id} does not exist"
            )));
        };
        if desc.is_secret {
            return Err(AppError::Validation(format!(
                "Secret custom field '{}' cannot be exported to SD metadata",
                desc.name
            )));
        }
        if !is_sd_custom_field_eligible(&desc.field_type, desc.is_secret) {
            return Err(AppError::Validation(format!(
                "Custom field '{}' with type '{}' is not eligible for SD metadata; allowed scalar types: {}",
                desc.name,
                desc.field_type,
                SD_CUSTOM_FIELD_ALLOWED_TYPES.join(", ")
            )));
        }
        let label = normalize_sd_custom_field_label(&desc.name)?;
        if !seen_labels.insert(label.clone()) {
            return Err(AppError::Validation(format!(
                "Custom field '{}' collides on normalized SD label '{label}'",
                desc.name
            )));
        }
    }
    Ok(())
}

/// Projects allowlisted non-secret scalar custom field values into safe Prometheus SD labels.
///
/// Re-checks `is_secret` and scalar eligibility at projection time so a definition flipped to
/// secret is excluded immediately on the next snapshot without waiting for settings edits.
pub fn project_sd_custom_field_labels(
    descriptors: &[SdCustomFieldDescriptor],
    raw_values: &serde_json::Map<String, serde_json::Value>,
    existing_labels: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut seen_labels: BTreeSet<String> = BTreeSet::new();
    for desc in descriptors {
        if !is_sd_custom_field_eligible(&desc.field_type, desc.is_secret) {
            continue;
        }
        let Ok(label_key) = normalize_sd_custom_field_label(&desc.name) else {
            continue;
        };
        if existing_labels.contains_key(&label_key) || !seen_labels.insert(label_key.clone()) {
            continue;
        }
        let Some(raw) = raw_values.get(&desc.name) else {
            continue;
        };
        let scalar = match raw {
            serde_json::Value::String(s) => s.trim().to_string(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            _ => continue,
        };
        if scalar.is_empty()
            || scalar.len() > SD_CUSTOM_FIELD_MAX_VALUE_LEN
            || scalar.chars().any(|c| c.is_control())
        {
            continue;
        }
        out.insert(label_key, scalar);
    }
    out
}

/// Operator-controlled toggle of which connection-target metadata label groups the
/// Prometheus HTTP Service Discovery output emits.
///
/// Backed by the single-row `monitoring_sd_label_settings` table (`id = true`).
/// In per-target discovery output, target basics
/// (piping_target_id/name/kind/address) are always emitted and are not
/// represented here. Defaults preserve today's behavior: location/tenant/role/
/// status ON; hardware/network/contacts/description OFF.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitoringSdLabelGroups {
    pub location: bool,
    pub tenant: bool,
    pub role: bool,
    pub status: bool,
    pub hardware: bool,
    pub network: bool,
    pub contacts: bool,
    pub description: bool,
    /// Raw UUID / slug identifier labels (host_id, site_id/slug, tenant_id/slug,
    /// role_id/slug). Off by default; existing jsonb rows without the key
    /// deserialize to `false` via serde default.
    #[serde(default)]
    pub identifiers: bool,
    #[serde(default = "default_enabled_statuses")]
    pub device_statuses: Vec<String>,
    #[serde(default = "default_enabled_statuses")]
    pub site_statuses: Vec<String>,
    /// Allowlisted non-secret scalar custom field definition IDs emitted as `piping_cf_<name>`.
    #[serde(default)]
    pub custom_field_ids: Vec<Uuid>,
}

fn default_enabled_statuses() -> Vec<String> {
    vec!["active".to_string()]
}

impl Default for MonitoringSdLabelGroups {
    fn default() -> Self {
        Self {
            location: true,
            tenant: true,
            role: true,
            status: true,
            hardware: false,
            network: false,
            contacts: false,
            description: false,
            identifiers: false,
            device_statuses: default_enabled_statuses(),
            site_statuses: default_enabled_statuses(),
            custom_field_ids: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_secret_unsupported_oversize_and_colliding_custom_fields() {
        let secret_id = Uuid::now_v7();
        let json_id = Uuid::now_v7();
        let a_id = Uuid::now_v7();
        let b_id = Uuid::now_v7();

        assert!(validate_sd_custom_field_allowlist(
            &[secret_id],
            &[SdCustomFieldDescriptor {
                id: secret_id,
                name: "canary_secret".into(),
                field_type: "text".into(),
                is_secret: true,
            }]
        )
        .is_err());

        assert!(validate_sd_custom_field_allowlist(
            &[json_id],
            &[SdCustomFieldDescriptor {
                id: json_id,
                name: "blob".into(),
                field_type: "json".into(),
                is_secret: false,
            }]
        )
        .is_err());

        assert!(validate_sd_custom_field_allowlist(
            &[a_id, b_id],
            &[
                SdCustomFieldDescriptor {
                    id: a_id,
                    name: "env-tier".into(),
                    field_type: "text".into(),
                    is_secret: false,
                },
                SdCustomFieldDescriptor {
                    id: b_id,
                    name: "env_tier".into(),
                    field_type: "text".into(),
                    is_secret: false,
                },
            ]
        )
        .is_err());
    }

    #[test]
    fn projection_excludes_canary_secret_when_definition_flips_to_secret_and_caps_oversize() {
        let safe_id = Uuid::now_v7();
        let flipped_id = Uuid::now_v7();
        let long_id = Uuid::now_v7();
        let descriptors = vec![
            SdCustomFieldDescriptor {
                id: safe_id,
                name: "cost_center".into(),
                field_type: "text".into(),
                is_secret: false,
            },
            SdCustomFieldDescriptor {
                id: flipped_id,
                name: "api_token".into(),
                field_type: "text".into(),
                is_secret: true,
            },
            SdCustomFieldDescriptor {
                id: long_id,
                name: "too_long".into(),
                field_type: "text".into(),
                is_secret: false,
            },
        ];
        let mut raw = serde_json::Map::new();
        raw.insert("cost_center".into(), json!("eng-42"));
        raw.insert("api_token".into(), json!("CANARY-SECRET-DO-NOT-LEAK"));
        raw.insert("too_long".into(), json!("x".repeat(SD_CUSTOM_FIELD_MAX_VALUE_LEN + 1)));

        let projected = project_sd_custom_field_labels(&descriptors, &raw, &HashMap::new());
        assert_eq!(projected.get("piping_cf_cost_center").map(String::as_str), Some("eng-42"));
        assert!(!projected.contains_key("piping_cf_api_token"));
        assert!(!projected.contains_key("piping_cf_too_long"));
        assert!(!projected.values().any(|v| v.contains("CANARY-SECRET")));
    }
}
