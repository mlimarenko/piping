use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::scope::ConnConfProtocol;
use piping_inventory_domain::errors::AppError;

/// The exact `{"unset": true}` marker that removes an inherited value.
pub(crate) fn is_unset_sentinel(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.len() == 1 && map.get("unset") == Some(&Value::Bool(true)))
}

/// Parse the explicit native inventory trust scope. Record inheritance is applied
/// before calling this for dispatch; the unset sentinel is accepted on writes.
pub(crate) fn native_host_key_endpoints(params: &Value) -> Result<Vec<(String, u16)>, AppError> {
    let invalid = || AppError::Validation("Invalid native_host_key_endpoints".into());
    let Some(value) = params.get("native_host_key_endpoints") else {
        return Ok(Vec::new());
    };
    if is_unset_sentinel(value) {
        return Ok(Vec::new());
    }
    let entries = value.as_array().ok_or_else(invalid)?;
    if entries.len() > 256 {
        return Err(invalid());
    }
    entries
        .iter()
        .map(|entry| {
            let entry = entry.as_object().ok_or_else(invalid)?;
            if entry.keys().any(|key| key != "host" && key != "port") {
                return Err(invalid());
            }
            let host = entry
                .get("host")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            // Match the runner's SSH host-token boundary, with IP parsing for IPv6.
            if host.is_empty()
                || host.len() > 253
                || host.starts_with('-')
                || !host
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".:-_".contains(&c))
                || (host.contains(':') && host.parse::<std::net::Ipv6Addr>().is_err())
                || (!host.contains(':')
                    && host.trim_end_matches('.').split('.').any(|label| {
                        label.is_empty()
                            || label.len() > 63
                            || label.starts_with('-')
                            || label.ends_with('-')
                    }))
            {
                return Err(invalid());
            }
            let port = match entry.get("port") {
                None => 22,
                Some(value) => value
                    .as_u64()
                    .filter(|port| (1..=65535).contains(port))
                    .ok_or_else(invalid)? as u16,
            };
            Ok((host.to_owned(), port))
        })
        .collect()
}

/// Validate SSH record params before save or update.
/// Enforces that options, if present, contains only supported shell and exact OpenSSH keywords
/// with valid types and values.
pub(crate) fn validate_ssh_record_params(params: &Value) -> Result<(), AppError> {
    if !params.is_object() {
        return Err(AppError::Validation(
            "Connection record params must be a JSON object".into(),
        ));
    }
    if let Some(options) = params.get("options") {
        piping_contracts::ssh_options::validate_ssh_options_value(options)
            .map_err(|e| AppError::Validation(e.to_string()))?;
    }
    if let Some(timeout) = params.get("timeout_secs") {
        piping_contracts::connection_timeout::extract_connect_timeout_seconds(
            &serde_json::json!({"timeout": timeout}),
        )
        .map_err(|error| AppError::Validation(error.to_string()))?;
    }
    if let Some(jump) = params.get("jump") {
        let hops = jump
            .as_array()
            .ok_or_else(|| AppError::Validation("SSH jump must be an array".into()))?;
        if hops.len() > 8 {
            return Err(AppError::Validation(
                "SSH jump supports at most 8 hops".into(),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for hop in hops {
            let reference = hop
                .as_object()
                .filter(|object| object.len() == 1)
                .and_then(|object| object.get("connconf_record_id"))
                .and_then(Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok())
                .ok_or_else(|| {
                    AppError::Validation(
                        "Each SSH jump must reference one connection configuration".into(),
                    )
                })?;
            if !seen.insert(reference) {
                return Err(AppError::Validation(
                    "SSH jump contains a duplicate configuration".into(),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod native_endpoint_tests {
    use super::native_host_key_endpoints;
    use serde_json::json;

    #[test]
    fn native_endpoint_schema_enforces_exact_bounded_tokens() {
        assert_eq!(native_host_key_endpoints(&json!({"native_host_key_endpoints":[{"host":"Host.example"},{"host":"2001:db8::1","port":2222}]})).unwrap(), vec![("Host.example".into(), 22), ("2001:db8::1".into(), 2222)]);
        for value in [
            json!(null),
            json!([{"host":"*.example"}]),
            json!([{"host":"{{primary_ip4}}"}]),
            json!([{"host":"host","port":0}]),
            json!([{"host":"host","extra":1}]),
            json!([{"host":"."}]),
            json!(vec![json!({"host":"host"}); 257]),
        ] {
            assert!(
                native_host_key_endpoints(&json!({"native_host_key_endpoints":value})).is_err()
            );
        }
        assert!(
            native_host_key_endpoints(&json!({"native_host_key_endpoints":{"unset":true}}))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn ssh_record_params_validates_openssh_options_strictly() {
        use super::validate_ssh_record_params;

        let valid = json!({
            "host": "192.0.2.1",
            "port": 22,
            "options": {
                "shell": "powershell",
                "openssh": {
                    "ServerAliveInterval": "15",
                    "TCPKeepAlive": "yes",
                    "Compression": "yes",
                    "Ciphers": "chacha20-poly1305@openssh.com"
                }
            },
            "jump": [{"connconf_record_id": uuid::Uuid::now_v7()}]
        });
        assert!(validate_ssh_record_params(&valid).is_ok());

        // Non-object params
        assert!(validate_ssh_record_params(&json!("not-object")).is_err());

        // Unknown option field
        let mut invalid_field = valid.clone();
        invalid_field["options"]["arbitrary_key"] = json!("value");
        assert!(validate_ssh_record_params(&invalid_field).is_err());

        // Unsupported openssh directive
        let mut unsupported_dir = valid.clone();
        unsupported_dir["options"]["openssh"]["ProxyCommand"] = json!("touch /tmp/bad");
        assert!(validate_ssh_record_params(&unsupported_dir).is_err());

        // Out of range integer
        let mut out_of_range = valid.clone();
        out_of_range["options"]["openssh"]["ServerAliveInterval"] = json!("99999");
        assert!(validate_ssh_record_params(&out_of_range).is_err());

        // Invalid type (number instead of string)
        let mut bad_type = valid.clone();
        bad_type["options"]["openssh"]["ServerAliveInterval"] = json!(15);
        assert!(validate_ssh_record_params(&bad_type).is_err());

        // Jump hop with terminal-only option
        let mut jump_terminal = valid.clone();
        jump_terminal["jump"][0]["options"]["openssh"]["RemoteCommand"] = json!("whoami");
        assert!(validate_ssh_record_params(&jump_terminal).is_err());
    }
}

/// A named, protocol-typed bundle of connection parameters.
///
/// Maps to the `connconf_record` table. The `params` JSONB carries the typed
/// parameter tree; `base_record_id` is the optional template-inheritance parent
/// (same protocol, cycle-checked in the service). `owner_user_id = None` means
/// org-shared, `Some` means a personal/private record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnConfRecord {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub protocol: ConnConfProtocol,
    pub base_record_id: Option<Uuid>,
    pub enabled: bool,
    pub owner_user_id: Option<Uuid>,
    pub params: Value,
    pub custom_field_data: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NewConnConfRecord {
    pub name: String,
    pub description: Option<String>,
    pub protocol: ConnConfProtocol,
    pub base_record_id: Option<Uuid>,
    pub enabled: Option<bool>,
    pub owner_user_id: Option<Uuid>,
    pub params: Option<Value>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct UpdateConnConfRecord {
    pub name: Option<String>,
    pub description: Option<String>,
    pub protocol: Option<ConnConfProtocol>,
    /// Outer `Some` = caller set the field; inner `Option` carries null-able value.
    pub base_record_id: Option<Option<Uuid>>,
    pub enabled: Option<bool>,
    pub params: Option<Value>,
}
