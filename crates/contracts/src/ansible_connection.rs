//! Validation of prepared connection payloads shared by preview and the runner.

use serde_json::Value;

/// A prepared-payload refusal whose text never includes credential values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionValidationError(&'static str);

impl std::fmt::Display for ConnectionValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for ConnectionValidationError {}

type Result<T> = std::result::Result<T, ConnectionValidationError>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetMode {
    Endpoint,
    NativeDefaults,
}

fn require(condition: bool, message: &'static str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(ConnectionValidationError(message))
    }
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str> {
    let text = value
        .get(name)
        .and_then(Value::as_str)
        .ok_or(ConnectionValidationError("missing resolved SSH field"))?;
    require(
        !text.is_empty() && !text.chars().any(char::is_control),
        "invalid resolved SSH field",
    )?;
    Ok(text)
}

fn port(endpoint: &Value) -> Result<u16> {
    let value = match endpoint.get("port") {
        None | Some(Value::Null) => 22,
        Some(value) => value
            .as_u64()
            .ok_or(ConnectionValidationError("invalid SSH port"))?,
    };
    require((1..=65535).contains(&value), "invalid SSH port")?;
    Ok(value as u16)
}

/// Validate an endpoint-bound payload without materializing files or connecting.
pub fn validate(payload: &Value) -> Result<()> {
    validate_for(payload, TargetMode::Endpoint)
}

/// Validate the SSH defaults delegated to a project-owned native inventory.
pub fn validate_native_defaults(payload: &Value) -> Result<()> {
    validate_for(payload, TargetMode::NativeDefaults)
}

fn validate_for(payload: &Value, mode: TargetMode) -> Result<()> {
    require(payload.is_object(), "invalid resolved route")?;
    match connection_type(payload)? {
        "ssh" => validate_ssh(payload, mode),
        "winrm" | "psrp" => {
            require(
                mode == TargetMode::Endpoint,
                "native inventory defaults support SSH only",
            )?;
            validate_windows(payload)
        }
        _ => Err(ConnectionValidationError("unsupported resolved transport")),
    }
}

/// The prepared transport; an omitted discriminator is the canonical SSH default.
pub fn connection_type(payload: &Value) -> Result<&str> {
    match payload.get("connection_type") {
        None => Ok("ssh"),
        Some(Value::String(value)) if matches!(value.as_str(), "ssh" | "winrm" | "psrp") => {
            Ok(value.as_str())
        }
        Some(_) => Err(ConnectionValidationError("unsupported resolved transport")),
    }
}

fn validate_windows(payload: &Value) -> Result<()> {
    let host = field(payload, "host")?;
    require(
        !host.starts_with('-')
            && host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".:-_".contains(&c)),
        "invalid resolved Windows host",
    )?;
    port(payload)?;
    require(
        payload
            .get("jump")
            .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty)),
        "WinRM and PSRP do not support SSH jump routes",
    )?;
    let credentials = payload
        .get("credentials")
        .ok_or(ConnectionValidationError("missing Windows credentials"))?;
    let user = field(credentials, "username")?;
    require(
        user.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-@\\".contains(&c))
            && !user.starts_with('-'),
        "invalid Windows username",
    )?;
    require(
        credentials
            .get("password")
            .and_then(Value::as_str)
            .is_some_and(|password| !password.is_empty()),
        "Windows transport requires a password credential",
    )?;
    require(
        credentials.get("private_key").is_none_or(Value::is_null),
        "Windows transport does not accept an SSH private key",
    )?;
    if let Some(options) = payload.get("options") {
        let options = options
            .as_object()
            .ok_or(ConnectionValidationError("invalid Windows options"))?;
        require(
            options
                .keys()
                .all(|key| matches!(key.as_str(), "scheme" | "transport" | "ca_cert")),
            "unsupported Windows connection option",
        )?;
        if let Some(scheme) = options.get("scheme").and_then(Value::as_str) {
            require(
                matches!(scheme, "http" | "https"),
                "invalid Windows connection scheme",
            )?;
            if scheme == "http" {
                require(port(payload)? == 5985, "cleartext WinRM requires port 5985")?;
            }
        }
        if let Some(transport) = options.get("transport").and_then(Value::as_str) {
            require(
                matches!(transport, "basic" | "ntlm"),
                "unsupported Windows authentication transport",
            )?;
        }
        if options.get("ca_cert").is_some() {
            require(
                options.get("scheme").and_then(Value::as_str) != Some("http"),
                "a CA certificate requires an https Windows endpoint",
            )?;
        }
    }
    Ok(())
}

fn validate_ssh(payload: &Value, mode: TargetMode) -> Result<()> {
    require(
        payload.get("jump").is_none_or(Value::is_array),
        "invalid resolved jump route",
    )?;
    let hops = payload
        .get("jump")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    require(hops.len() <= 8, "too many resolved SSH hops")?;
    for (index, endpoint) in hops.iter().chain(std::iter::once(payload)).enumerate() {
        if index < hops.len() || mode == TargetMode::Endpoint {
            let host = field(endpoint, "host")?;
            require(
                !host.starts_with('-')
                    && host
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b".:-_".contains(&c)),
                "invalid resolved SSH host",
            )?;
            port(endpoint)?;
        }
        let credentials = endpoint
            .get("credentials")
            .ok_or(ConnectionValidationError("missing SSH credentials"))?;
        let user = field(credentials, "username")?;
        require(
            user.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-@".contains(&c))
                && !user.starts_with('-'),
            "invalid SSH username",
        )?;
        require(
            credentials
                .get("private_key")
                .and_then(Value::as_str)
                .is_some_and(|key| !key.is_empty()),
            "SSH route requires a private key",
        )?;
        for name in ["password", "passphrase", "private_key_passphrase"] {
            require(
                credentials
                    .get(name)
                    .is_none_or(|value| value.is_null() || value.as_str() == Some("")),
                "interactive/password SSH authentication is unsupported",
            )?;
        }
    }
    for hop in hops {
        require(
            hop.get("jump")
                .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty)),
            "nested jump routes are unsupported",
        )?;
    }
    let pins = payload
        .get("known_hosts_lines")
        .and_then(Value::as_array)
        .ok_or(ConnectionValidationError(
            "stored SSH host pins are required",
        ))?;
    require(
        !pins.is_empty()
            && pins.iter().all(|line| {
                line.as_str()
                    .is_some_and(|line| !line.is_empty() && !line.contains(['\n', '\r', '\0']))
            }),
        "stored SSH host pins are required",
    )?;
    // A bastion's pin does not establish trust in the target (or another hop).
    for endpoint in hops
        .iter()
        .chain((mode == TargetMode::Endpoint).then_some(payload))
    {
        let host = field(endpoint, "host")?;
        let port = port(endpoint)?;
        let bracketed = format!("[{host}]:{port}");
        require(
            pins.iter().filter_map(Value::as_str).any(|line| {
                line.split_whitespace().next().is_some_and(|name| {
                    name.eq_ignore_ascii_case(&bracketed)
                        || port == 22 && name.eq_ignore_ascii_case(host)
                })
            }),
            "stored SSH host pins are required for every endpoint",
        )?;
    }
    for (index, endpoint) in hops.iter().chain(std::iter::once(payload)).enumerate() {
        if let Some(options) = endpoint.get("options") {
            let parsed = crate::ssh_options::validate_ssh_options_value(options)
                .map_err(|_| ConnectionValidationError("invalid SSH options"))?;
            if index < hops.len() {
                crate::ssh_options::validate_openssh_options_in_context(
                    &parsed.openssh,
                    crate::ssh_options::SshOptionContext::JumpHop,
                )
                .map_err(|_| ConnectionValidationError("invalid SSH jump options"))?;
            } else {
                crate::ssh_options::validate_openssh_options_in_context(
                    &parsed.openssh,
                    crate::ssh_options::SshOptionContext::Ansible,
                )
                .map_err(|_| ConnectionValidationError("unsupported SSH option for Ansible"))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn managed_connection_requires_credentials_and_host_pins_before_dispatch() {
        let ready = json!({
            "host":"host.example.test", "port":22,
            "credentials":{"username":"operator", "private_key":"synthetic-private-key"},
            "known_hosts_lines":["host.example.test ssh-ed25519 SYNTHETIC"]
        });
        assert!(validate(&ready).is_ok());
        for missing in ["credentials", "known_hosts_lines", "host"] {
            let mut payload = ready.clone();
            payload.as_object_mut().unwrap().remove(missing);
            assert!(validate(&payload).is_err(), "missing {missing}");
        }
        let mut password_only = ready.clone();
        password_only["credentials"] =
            json!({"username":"operator", "password":"synthetic-password"});
        assert!(validate(&password_only).is_err());
    }

    #[test]
    fn prepared_windows_transports_require_their_own_authentication_and_options() {
        for transport in ["winrm", "psrp"] {
            let ready = json!({
                "connection_type":transport, "host":"host.example.test", "port":5986,
                "credentials":{"username":"operator", "password":"synthetic-password"},
                "options":{"scheme":"https", "transport":"ntlm"}
            });
            assert!(validate(&ready).is_ok());
            let mut missing = ready.clone();
            missing["credentials"]
                .as_object_mut()
                .unwrap()
                .remove("password");
            assert!(validate(&missing).is_err());
            let mut invalid_transport = ready.clone();
            invalid_transport["options"]["transport"] = json!("unsupported");
            assert!(validate(&invalid_transport).is_err());
            assert!(validate_native_defaults(&ready).is_err());
        }
    }

    #[test]
    fn a_jump_pin_never_confirms_an_unpinned_target_or_another_hop() {
        let mut payload = json!({
            "host":"host.example.test", "port":2222,
            "credentials":{"username":"operator", "private_key":"synthetic-private-key"},
            "jump":[{"host":"jump.example.test", "credentials":{"username":"operator", "private_key":"synthetic-private-key"}}],
            "known_hosts_lines":["jump.example.test ssh-ed25519 SYNTHETIC"]
        });
        assert!(validate(&payload).is_err());
        payload["known_hosts_lines"] = json!(["[host.example.test]:2222 ssh-ed25519 SYNTHETIC"]);
        assert!(validate(&payload).is_err());
        payload["known_hosts_lines"] = json!([
            "[host.example.test]:2222 ssh-ed25519 SYNTHETIC",
            "jump.example.test ssh-ed25519 SYNTHETIC"
        ]);
        assert!(validate(&payload).is_ok());
    }

    #[test]
    fn ssh_connection_validates_openssh_options_and_ansible_context() {
        let mut ready = json!({
            "host":"host.example.test", "port":22,
            "credentials":{"username":"operator", "private_key":"key"},
            "known_hosts_lines":["host.example.test ssh-ed25519 SYNTHETIC"],
            "options": {
                "shell": "sh",
                "openssh": {
                    "ServerAliveInterval": "20",
                    "TCPKeepAlive": "yes",
                    "Ciphers": "chacha20-poly1305@openssh.com"
                }
            }
        });
        assert!(validate(&ready).is_ok());

        // Unsupported key in options
        ready["options"]["invalid_key"] = json!("bad");
        assert!(validate(&ready).is_err());
        ready["options"]
            .as_object_mut()
            .unwrap()
            .remove("invalid_key");

        // Invalid directive in openssh
        ready["options"]["openssh"]["ProxyCommand"] = json!("rm -rf /");
        assert!(validate(&ready).is_err());
        ready["options"]["openssh"]
            .as_object_mut()
            .unwrap()
            .remove("ProxyCommand");

        // RemoteCommand rejected in Ansible context
        ready["options"]["openssh"]["RemoteCommand"] = json!("ls -la");
        assert!(validate(&ready).is_err());
        ready["options"]["openssh"]
            .as_object_mut()
            .unwrap()
            .remove("RemoteCommand");

        // RequestTTY rejected in Ansible context
        ready["options"]["openssh"]["RequestTTY"] = json!("yes");
        assert!(validate(&ready).is_err());
        ready["options"]["openssh"]
            .as_object_mut()
            .unwrap()
            .remove("RequestTTY");
    }
}
