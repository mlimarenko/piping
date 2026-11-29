//! OpenSSH metadata and validation shared by connection settings, proxy and runner.
//!
//! `params.options.openssh` maps exact OpenSSH keywords to string values.
//! Application-managed directives are excluded from the catalog.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const QOS_NAMES: &[&str] = &[
    "af11",
    "af12",
    "af13",
    "af21",
    "af22",
    "af23",
    "af31",
    "af32",
    "af33",
    "af41",
    "af42",
    "af43",
    "cs0",
    "cs1",
    "cs2",
    "cs3",
    "cs4",
    "cs5",
    "cs6",
    "cs7",
    "ef",
    "le",
    "lowdelay",
    "throughput",
    "reliability",
    "none",
];

/// Jump clients inherit the target's askpass environment and must never prompt
/// for that target's password or consume an ambient authentication identity.
pub const JUMP_AUTHENTICATION_OPTIONS: &[(&str, &str)] = &[
    ("BatchMode", "yes"),
    ("PreferredAuthentications", "publickey"),
    ("PasswordAuthentication", "no"),
    ("KbdInteractiveAuthentication", "no"),
    ("PubkeyAuthentication", "yes"),
];

/// Category of an OpenSSH option for grouping and presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshOptionCategory {
    Network,
    Authentication,
    Security,
    Session,
}

impl SshOptionCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Authentication => "authentication",
            Self::Security => "security",
            Self::Session => "session",
        }
    }
}

/// Data kind of an OpenSSH option value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshOptionKind {
    Boolean,
    Integer,
    Choice,
    Text,
}

impl SshOptionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Boolean => "boolean",
            Self::Integer => "integer",
            Self::Choice => "choice",
            Self::Text => "text",
        }
    }
}

/// Metadata descriptor for one supported OpenSSH keyword.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshOptionMetadata {
    pub keyword: String,
    pub category: SshOptionCategory,
    pub kind: SshOptionKind,
    pub choices: Vec<String>,
    pub minimum: Option<i64>,
    pub maximum: Option<i64>,
    pub default_value: Option<String>,
}

/// Serialized catalog response schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshOptionCatalogResponse {
    pub items: Vec<SshOptionMetadata>,
}

/// Execution context for option compatibility gating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshOptionContext {
    /// Interactive terminal SSH session (supports RemoteCommand, RequestTTY, SetEnv).
    InteractiveTerminal,
    /// One-shot non-interactive command execution.
    OneShotExec,
    /// Intermediate jump host / ProxyJump bastion hop.
    JumpHop,
    /// Ansible runner connection.
    Ansible,
}

impl SshOptionContext {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InteractiveTerminal => "interactive terminal",
            Self::OneShotExec => "one-shot exec",
            Self::JumpHop => "jump hop",
            Self::Ansible => "Ansible",
        }
    }
}

/// Validation error for OpenSSH options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshOptionValidationError {
    UnsupportedOption(String),
    InvalidType {
        keyword: String,
        expected: &'static str,
    },
    InvalidValue {
        keyword: String,
        message: String,
    },
    InjectionDetected {
        keyword: String,
        reason: &'static str,
    },
    IncompatibleContext {
        keyword: String,
        context: &'static str,
        reason: &'static str,
    },
    InvalidStructure(&'static str),
}

impl std::fmt::Display for SshOptionValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedOption(key) => {
                write!(f, "Unsupported OpenSSH option '{key}'")
            }
            Self::InvalidType { keyword, expected } => {
                write!(f, "OpenSSH option '{keyword}' requires a {expected}")
            }
            Self::InvalidValue { keyword, message } => {
                write!(f, "OpenSSH option '{keyword}' has invalid value: {message}")
            }
            Self::InjectionDetected { keyword, reason } => {
                write!(
                    f,
                    "OpenSSH option '{keyword}' rejected due to potential injection: {reason}"
                )
            }
            Self::IncompatibleContext {
                keyword,
                context,
                reason,
            } => {
                write!(
                    f,
                    "OpenSSH option '{keyword}' cannot be used in {context} context: {reason}"
                )
            }
            Self::InvalidStructure(msg) => write!(f, "Invalid OpenSSH options structure: {msg}"),
        }
    }
}

impl std::error::Error for SshOptionValidationError {}

/// Parsed and validated SSH options container.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedSshOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub openssh: BTreeMap<String, String>,
}

/// Return the complete catalog of supported OpenSSH options with metadata.
pub fn ssh_options_catalog() -> Vec<SshOptionMetadata> {
    vec![
        // Network
        SshOptionMetadata {
            keyword: "AddressFamily".to_string(),
            category: SshOptionCategory::Network,
            kind: SshOptionKind::Choice,
            choices: vec!["any".to_string(), "inet".to_string(), "inet6".to_string()],
            minimum: None,
            maximum: None,
            default_value: Some("any".to_string()),
        },
        SshOptionMetadata {
            keyword: "BindAddress".to_string(),
            category: SshOptionCategory::Network,
            kind: SshOptionKind::Text,
            choices: Vec::new(),
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "BindInterface".to_string(),
            category: SshOptionCategory::Network,
            kind: SshOptionKind::Text,
            choices: Vec::new(),
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "ConnectionAttempts".to_string(),
            category: SshOptionCategory::Network,
            kind: SshOptionKind::Integer,
            choices: Vec::new(),
            minimum: Some(1),
            maximum: Some(255),
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "ServerAliveInterval".to_string(),
            category: SshOptionCategory::Network,
            kind: SshOptionKind::Integer,
            choices: Vec::new(),
            minimum: Some(0),
            maximum: Some(3600),
            default_value: Some("15".to_string()),
        },
        SshOptionMetadata {
            keyword: "ServerAliveCountMax".to_string(),
            category: SshOptionCategory::Network,
            kind: SshOptionKind::Integer,
            choices: Vec::new(),
            minimum: Some(1),
            maximum: Some(255),
            default_value: Some("3".to_string()),
        },
        SshOptionMetadata {
            keyword: "TCPKeepAlive".to_string(),
            category: SshOptionCategory::Network,
            kind: SshOptionKind::Boolean,
            choices: vec!["yes".to_string(), "no".to_string()],
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "IPQoS".to_string(),
            category: SshOptionCategory::Network,
            kind: SshOptionKind::Text,
            choices: QOS_NAMES.iter().map(|name| (*name).to_string()).collect(),
            minimum: None,
            maximum: None,
            default_value: None,
        },
        // Security / Crypto
        SshOptionMetadata {
            keyword: "Compression".to_string(),
            category: SshOptionCategory::Security,
            kind: SshOptionKind::Boolean,
            choices: vec!["yes".to_string(), "no".to_string()],
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "Ciphers".to_string(),
            category: SshOptionCategory::Security,
            kind: SshOptionKind::Text,
            choices: Vec::new(),
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "MACs".to_string(),
            category: SshOptionCategory::Security,
            kind: SshOptionKind::Text,
            choices: Vec::new(),
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "KexAlgorithms".to_string(),
            category: SshOptionCategory::Security,
            kind: SshOptionKind::Text,
            choices: Vec::new(),
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "HostKeyAlgorithms".to_string(),
            category: SshOptionCategory::Security,
            kind: SshOptionKind::Text,
            choices: Vec::new(),
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "PubkeyAcceptedAlgorithms".to_string(),
            category: SshOptionCategory::Security,
            kind: SshOptionKind::Text,
            choices: Vec::new(),
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "CASignatureAlgorithms".to_string(),
            category: SshOptionCategory::Security,
            kind: SshOptionKind::Text,
            choices: Vec::new(),
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "RequiredRSASize".to_string(),
            category: SshOptionCategory::Security,
            kind: SshOptionKind::Integer,
            choices: Vec::new(),
            minimum: Some(1024),
            maximum: Some(8192),
            default_value: Some("1024".to_string()),
        },
        SshOptionMetadata {
            keyword: "RekeyLimit".to_string(),
            category: SshOptionCategory::Security,
            kind: SshOptionKind::Text,
            choices: Vec::new(),
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "StrictHostKeyChecking".to_string(),
            category: SshOptionCategory::Security,
            kind: SshOptionKind::Choice,
            choices: vec!["yes".to_string(), "accept-new".to_string()],
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "CheckHostIP".to_string(),
            category: SshOptionCategory::Security,
            kind: SshOptionKind::Boolean,
            choices: vec!["yes".to_string(), "no".to_string()],
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "UpdateHostKeys".to_string(),
            category: SshOptionCategory::Security,
            kind: SshOptionKind::Choice,
            choices: vec!["yes".to_string(), "no".to_string()],
            minimum: None,
            maximum: None,
            default_value: Some("no".to_string()),
        },
        SshOptionMetadata {
            keyword: "FingerprintHash".to_string(),
            category: SshOptionCategory::Security,
            kind: SshOptionKind::Choice,
            choices: vec!["sha256".to_string(), "md5".to_string()],
            minimum: None,
            maximum: None,
            default_value: Some("sha256".to_string()),
        },
        // Authentication
        SshOptionMetadata {
            keyword: "PreferredAuthentications".to_string(),
            category: SshOptionCategory::Authentication,
            kind: SshOptionKind::Choice,
            choices: vec![
                "publickey".to_string(),
                "password".to_string(),
                "publickey,password".to_string(),
                "password,publickey".to_string(),
            ],
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "PasswordAuthentication".to_string(),
            category: SshOptionCategory::Authentication,
            kind: SshOptionKind::Boolean,
            choices: vec!["yes".to_string(), "no".to_string()],
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "PubkeyAuthentication".to_string(),
            category: SshOptionCategory::Authentication,
            kind: SshOptionKind::Boolean,
            choices: vec!["yes".to_string(), "no".to_string()],
            minimum: None,
            maximum: None,
            default_value: Some("yes".to_string()),
        },
        SshOptionMetadata {
            keyword: "NumberOfPasswordPrompts".to_string(),
            category: SshOptionCategory::Authentication,
            kind: SshOptionKind::Integer,
            choices: Vec::new(),
            minimum: Some(1),
            maximum: Some(5),
            default_value: Some("1".to_string()),
        },
        SshOptionMetadata {
            keyword: "BatchMode".to_string(),
            category: SshOptionCategory::Authentication,
            kind: SshOptionKind::Boolean,
            choices: vec!["yes".to_string(), "no".to_string()],
            minimum: None,
            maximum: None,
            default_value: None,
        },
        // Session
        SshOptionMetadata {
            keyword: "LogLevel".to_string(),
            category: SshOptionCategory::Session,
            kind: SshOptionKind::Choice,
            choices: vec![
                "QUIET".to_string(),
                "FATAL".to_string(),
                "ERROR".to_string(),
                "INFO".to_string(),
                "VERBOSE".to_string(),
                "DEBUG".to_string(),
                "DEBUG1".to_string(),
                "DEBUG2".to_string(),
                "DEBUG3".to_string(),
            ],
            minimum: None,
            maximum: None,
            default_value: Some("ERROR".to_string()),
        },
        SshOptionMetadata {
            keyword: "EscapeChar".to_string(),
            category: SshOptionCategory::Session,
            kind: SshOptionKind::Text,
            choices: Vec::new(),
            minimum: None,
            maximum: None,
            default_value: Some("~".to_string()),
        },
        SshOptionMetadata {
            keyword: "RequestTTY".to_string(),
            category: SshOptionCategory::Session,
            kind: SshOptionKind::Choice,
            choices: vec![
                "yes".to_string(),
                "no".to_string(),
                "force".to_string(),
                "auto".to_string(),
            ],
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "RemoteCommand".to_string(),
            category: SshOptionCategory::Session,
            kind: SshOptionKind::Text,
            choices: Vec::new(),
            minimum: None,
            maximum: None,
            default_value: None,
        },
        SshOptionMetadata {
            keyword: "SetEnv".to_string(),
            category: SshOptionCategory::Session,
            kind: SshOptionKind::Text,
            choices: Vec::new(),
            minimum: None,
            maximum: None,
            default_value: None,
        },
    ]
}

/// Find a supported directive metadata by its exact OpenSSH keyword.
pub fn lookup_option_metadata(keyword: &str) -> Option<SshOptionMetadata> {
    ssh_options_catalog()
        .into_iter()
        .find(|item| item.keyword == keyword)
}

/// Validate a single directive value against its keyword definition.
pub fn validate_directive_value(
    keyword: &str,
    value: &str,
) -> Result<(), SshOptionValidationError> {
    let meta = lookup_option_metadata(keyword)
        .ok_or_else(|| SshOptionValidationError::UnsupportedOption(keyword.to_string()))?;

    // Universal injection guards
    if value.contains('\0') {
        return Err(SshOptionValidationError::InjectionDetected {
            keyword: keyword.to_string(),
            reason: "NUL byte is forbidden",
        });
    }
    if value.contains('\n') || value.contains('\r') {
        return Err(SshOptionValidationError::InjectionDetected {
            keyword: keyword.to_string(),
            reason: "Carriage return and newline are forbidden",
        });
    }
    if value.ends_with('\\') {
        return Err(SshOptionValidationError::InjectionDetected {
            keyword: keyword.to_string(),
            reason: "Trailing backslash line continuation is forbidden",
        });
    }
    if value.len() > 8192 {
        return Err(SshOptionValidationError::InvalidValue {
            keyword: keyword.to_string(),
            message: "Value exceeds maximum length of 8192 bytes".to_string(),
        });
    }

    match meta.kind {
        SshOptionKind::Boolean => {
            if value != "yes" && value != "no" {
                return Err(SshOptionValidationError::InvalidValue {
                    keyword: keyword.to_string(),
                    message: format!("Must be 'yes' or 'no', got '{value}'"),
                });
            }
        }
        SshOptionKind::Integer => {
            let parsed = value.trim().parse::<i64>().map_err(|_| {
                SshOptionValidationError::InvalidValue {
                    keyword: keyword.to_string(),
                    message: format!("Expected integer, got '{value}'"),
                }
            })?;
            if let Some(min) = meta.minimum {
                if parsed < min {
                    return Err(SshOptionValidationError::InvalidValue {
                        keyword: keyword.to_string(),
                        message: format!("Value {parsed} is below minimum {min}"),
                    });
                }
            }
            if let Some(max) = meta.maximum {
                if parsed > max {
                    return Err(SshOptionValidationError::InvalidValue {
                        keyword: keyword.to_string(),
                        message: format!("Value {parsed} exceeds maximum {max}"),
                    });
                }
            }
        }
        SshOptionKind::Choice => {
            if !meta.choices.iter().any(|c| c == value) {
                // Special check for IPQoS which allows two QoS values
                if keyword == "IPQoS" && validate_ipqos(value).is_ok() {
                    return Ok(());
                }
                return Err(SshOptionValidationError::InvalidValue {
                    keyword: keyword.to_string(),
                    message: format!(
                        "Value '{value}' is not one of allowed choices: [{}]",
                        meta.choices.join(", ")
                    ),
                });
            }
        }
        SshOptionKind::Text => {
            validate_text_directive(keyword, value)?;
        }
    }

    Ok(())
}

fn validate_ipqos(value: &str) -> Result<(), SshOptionValidationError> {
    let parts: Vec<&str> = value.split_whitespace().collect();
    if parts.is_empty() || parts.len() > 2 {
        return Err(SshOptionValidationError::InvalidValue {
            keyword: "IPQoS".to_string(),
            message: "IPQoS accepts 1 or 2 space-separated QoS values".to_string(),
        });
    }
    for part in parts {
        let is_valid_name = QOS_NAMES.iter().any(|n| n.eq_ignore_ascii_case(part));
        let is_valid_numeric = part
            .strip_prefix("0x")
            .and_then(|h| u8::from_str_radix(h, 16).ok())
            .or_else(|| part.parse::<u8>().ok())
            .is_some();
        if !is_valid_name && !is_valid_numeric {
            return Err(SshOptionValidationError::InvalidValue {
                keyword: "IPQoS".to_string(),
                message: format!("Invalid QoS class or DSCP value '{part}'"),
            });
        }
    }
    Ok(())
}

fn validate_algorithm_list(keyword: &str, value: &str) -> Result<(), SshOptionValidationError> {
    if value.is_empty() {
        return Err(SshOptionValidationError::InvalidValue {
            keyword: keyword.to_string(),
            message: "Algorithm list must not be empty".to_string(),
        });
    }
    let rest = if let Some(stripped) = value.strip_prefix(['+', '-', '^']) {
        stripped
    } else {
        value
    };
    if rest.is_empty() {
        return Err(SshOptionValidationError::InvalidValue {
            keyword: keyword.to_string(),
            message: "Algorithm list after prefix must not be empty".to_string(),
        });
    }
    for token in rest.split(',') {
        if token.is_empty() {
            return Err(SshOptionValidationError::InvalidValue {
                keyword: keyword.to_string(),
                message: "Empty token in comma-separated algorithm list".to_string(),
            });
        }
        if !token.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.' | b'-' | b'_' | b'*' | b'?')
        }) {
            return Err(SshOptionValidationError::InvalidValue {
                keyword: keyword.to_string(),
                message: format!("Algorithm token '{token}' contains invalid characters"),
            });
        }
    }
    Ok(())
}

fn validate_text_directive(keyword: &str, value: &str) -> Result<(), SshOptionValidationError> {
    match keyword {
        "BindAddress" => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(SshOptionValidationError::InvalidValue {
                    keyword: keyword.to_string(),
                    message: "BindAddress must not be empty".to_string(),
                });
            }
            if trimmed.starts_with('-') {
                return Err(SshOptionValidationError::InjectionDetected {
                    keyword: keyword.to_string(),
                    reason: "Option flag '-' is not allowed",
                });
            }
            if IpAddr::from_str(trimmed).is_err()
                && !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            {
                return Err(SshOptionValidationError::InvalidValue {
                    keyword: keyword.to_string(),
                    message: format!("'{value}' is not a valid IP address or hostname"),
                });
            }
        }
        "BindInterface" => {
            let trimmed = value.trim();
            if trimmed.is_empty() || trimmed.len() > 64 {
                return Err(SshOptionValidationError::InvalidValue {
                    keyword: keyword.to_string(),
                    message: "BindInterface must be between 1 and 64 characters".to_string(),
                });
            }
            if trimmed.starts_with('-') {
                return Err(SshOptionValidationError::InjectionDetected {
                    keyword: keyword.to_string(),
                    reason: "Option flag '-' is not allowed",
                });
            }
            if !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
            {
                return Err(SshOptionValidationError::InvalidValue {
                    keyword: keyword.to_string(),
                    message: format!("Interface name '{value}' contains invalid characters"),
                });
            }
        }
        "IPQoS" => validate_ipqos(value)?,
        "Ciphers"
        | "MACs"
        | "KexAlgorithms"
        | "HostKeyAlgorithms"
        | "PubkeyAcceptedAlgorithms"
        | "CASignatureAlgorithms" => {
            validate_algorithm_list(keyword, value)?;
        }
        "RekeyLimit" => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(SshOptionValidationError::InvalidValue {
                    keyword: keyword.to_string(),
                    message: "RekeyLimit must not be empty".to_string(),
                });
            }
            if trimmed == "default" || trimmed == "none" {
                return Ok(());
            }
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.is_empty() || parts.len() > 2 {
                return Err(SshOptionValidationError::InvalidValue {
                    keyword: keyword.to_string(),
                    message: "RekeyLimit format: <data-size> [<time>]".to_string(),
                });
            }
            let data_part = parts[0];
            let data_digits = data_part.trim_end_matches(['K', 'k', 'M', 'm', 'G', 'g']);
            if data_digits.is_empty() || data_digits.parse::<u64>().is_err() {
                return Err(SshOptionValidationError::InvalidValue {
                    keyword: keyword.to_string(),
                    message: format!("Invalid RekeyLimit data size '{data_part}'"),
                });
            }
            if parts.len() == 2 {
                let time_part = parts[1];
                let time_digits =
                    time_part.trim_end_matches(['s', 'S', 'm', 'M', 'h', 'H', 'd', 'D', 'w', 'W']);
                if time_digits.is_empty() || time_digits.parse::<u64>().is_err() {
                    return Err(SshOptionValidationError::InvalidValue {
                        keyword: keyword.to_string(),
                        message: format!("Invalid RekeyLimit time '{time_part}'"),
                    });
                }
            }
        }
        "EscapeChar" => {
            let single =
                value.len() == 1 && value.is_ascii() && !value.chars().any(char::is_control);
            let caret = value.len() == 2 && value.starts_with('^') && value.is_ascii();
            if value != "none" && !single && !caret {
                return Err(SshOptionValidationError::InvalidValue {
                    keyword: keyword.to_string(),
                    message: "EscapeChar must be 'none' or a single ASCII character".to_string(),
                });
            }
        }
        "RemoteCommand" => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(SshOptionValidationError::InvalidValue {
                    keyword: keyword.to_string(),
                    message: "RemoteCommand must not be empty".to_string(),
                });
            }
            if trimmed.starts_with('-') {
                return Err(SshOptionValidationError::InjectionDetected {
                    keyword: keyword.to_string(),
                    reason: "Option flag '-' is not allowed",
                });
            }
        }
        "SetEnv" => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(SshOptionValidationError::InvalidValue {
                    keyword: keyword.to_string(),
                    message: "SetEnv must not be empty".to_string(),
                });
            }
            if trimmed.contains("${") || trimmed.contains('%') {
                return Err(SshOptionValidationError::InjectionDetected {
                    keyword: keyword.to_string(),
                    reason: "Client environment and token expansion are not permitted",
                });
            }
            if let Some((var_name, _)) = trimmed.split_once('=') {
                let var_name = var_name.strip_prefix('"').unwrap_or(var_name);
                if var_name.is_empty()
                    || !var_name.bytes().enumerate().all(|(i, b)| {
                        if i == 0 {
                            b.is_ascii_alphabetic() || b == b'_'
                        } else {
                            b.is_ascii_alphanumeric() || b == b'_'
                        }
                    })
                {
                    return Err(SshOptionValidationError::InvalidValue {
                        keyword: keyword.to_string(),
                        message: format!("SetEnv variable name '{var_name}' is invalid"),
                    });
                }
            } else {
                return Err(SshOptionValidationError::InvalidValue {
                    keyword: keyword.to_string(),
                    message: "SetEnv entries must be NAME=VALUE".to_string(),
                });
            }
        }
        _ => {}
    }
    Ok(())
}

/// Validate a map of exact OpenSSH keywords to string values.
pub fn validate_openssh_options(
    options: &BTreeMap<String, String>,
) -> Result<(), SshOptionValidationError> {
    for (key, val) in options {
        validate_directive_value(key, val)?;
    }
    Ok(())
}

/// Validate an OpenSSH options map within a specific execution context.
pub fn validate_openssh_options_in_context(
    options: &BTreeMap<String, String>,
    context: SshOptionContext,
) -> Result<(), SshOptionValidationError> {
    for (key, val) in options {
        validate_directive_value(key, val)?;

        match context {
            SshOptionContext::InteractiveTerminal => {}
            SshOptionContext::OneShotExec => {
                if key == "RemoteCommand" {
                    return Err(SshOptionValidationError::IncompatibleContext {
                        keyword: key.clone(),
                        context: context.as_str(),
                        reason: "RemoteCommand is only honored in interactive terminal sessions",
                    });
                }
                if key == "RequestTTY" {
                    return Err(SshOptionValidationError::IncompatibleContext {
                        keyword: key.clone(),
                        context: context.as_str(),
                        reason: "RequestTTY is only honored in interactive terminal sessions",
                    });
                }
            }
            SshOptionContext::JumpHop => {
                if JUMP_AUTHENTICATION_OPTIONS
                    .iter()
                    .any(|(keyword, required)| {
                        key.as_str() == *keyword && val.as_str() != *required
                    })
                {
                    return Err(SshOptionValidationError::IncompatibleContext {
                        keyword: key.clone(),
                        context: context.as_str(),
                        reason: "SSH jump hops require non-interactive public-key authentication",
                    });
                }
                if matches!(key.as_str(), "RemoteCommand" | "RequestTTY" | "SetEnv") {
                    return Err(SshOptionValidationError::IncompatibleContext {
                        keyword: key.clone(),
                        context: context.as_str(),
                        reason: "Terminal-only directives cannot be configured on jump hops",
                    });
                }
            }
            SshOptionContext::Ansible => {
                if key == "RemoteCommand" {
                    return Err(SshOptionValidationError::IncompatibleContext {
                        keyword: key.clone(),
                        context: context.as_str(),
                        reason: "RemoteCommand is not supported in Ansible playbooks",
                    });
                }
                if key == "RequestTTY" {
                    return Err(SshOptionValidationError::IncompatibleContext {
                        keyword: key.clone(),
                        context: context.as_str(),
                        reason: "RequestTTY is not supported in Ansible playbooks",
                    });
                }
            }
        }
    }
    Ok(())
}

/// Validate and extract the `openssh` JSON object into a typed map.
pub fn validate_openssh_value(
    value: &Value,
) -> Result<BTreeMap<String, String>, SshOptionValidationError> {
    let obj = value
        .as_object()
        .ok_or(SshOptionValidationError::InvalidStructure(
            "openssh must be a JSON object mapping keyword to string value",
        ))?;
    let mut map = BTreeMap::new();
    for (k, v) in obj {
        let str_val = v
            .as_str()
            .ok_or_else(|| SshOptionValidationError::InvalidType {
                keyword: k.clone(),
                expected: "string value",
            })?;
        validate_directive_value(k, str_val)?;
        map.insert(k.clone(), str_val.to_string());
    }
    Ok(map)
}

/// Validate the complete `options` JSON object (supporting `shell` and `openssh`).
pub fn validate_ssh_options_value(
    value: &Value,
) -> Result<ValidatedSshOptions, SshOptionValidationError> {
    let obj = value
        .as_object()
        .ok_or(SshOptionValidationError::InvalidStructure(
            "options must be a JSON object",
        ))?;

    let mut shell = None;
    let mut openssh = BTreeMap::new();

    for (k, v) in obj {
        match k.as_str() {
            "shell" => {
                let s = v
                    .as_str()
                    .ok_or(SshOptionValidationError::InvalidStructure(
                        "options.shell must be a string",
                    ))?;
                if !matches!(s, "sh" | "powershell" | "cmd") {
                    return Err(SshOptionValidationError::InvalidStructure(
                        "options.shell must be sh, powershell or cmd",
                    ));
                }
                shell = Some(s.to_string());
            }
            "openssh" => {
                openssh = validate_openssh_value(v)?;
            }
            _ => {
                return Err(SshOptionValidationError::UnsupportedOption(format!(
                    "options.{k}"
                )));
            }
        }
    }

    Ok(ValidatedSshOptions { shell, openssh })
}

/// Validate SSH jump options (must be a JSON object without terminal-only directives).
pub fn validate_ssh_jump_options_value(
    value: &Value,
) -> Result<ValidatedSshOptions, SshOptionValidationError> {
    let options = validate_ssh_options_value(value)?;
    validate_openssh_options_in_context(&options.openssh, SshOptionContext::JumpHop)?;
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn jump_authentication_cannot_consume_the_target_password() {
        for (keyword, value) in [
            ("BatchMode", "no"),
            ("PasswordAuthentication", "yes"),
            ("PreferredAuthentications", "password"),
            ("PreferredAuthentications", "publickey,password"),
            ("PubkeyAuthentication", "no"),
        ] {
            let options = BTreeMap::from([(keyword.to_string(), value.to_string())]);
            assert!(
                validate_openssh_options_in_context(&options, SshOptionContext::JumpHop).is_err()
            );
        }
        let options = BTreeMap::from([
            ("BatchMode".to_owned(), "yes".to_owned()),
            (
                "PreferredAuthentications".to_owned(),
                "publickey".to_owned(),
            ),
            ("PasswordAuthentication".to_owned(), "no".to_owned()),
            ("PubkeyAuthentication".to_owned(), "yes".to_owned()),
        ]);
        assert!(validate_openssh_options_in_context(&options, SshOptionContext::JumpHop).is_ok());
    }

    #[test]
    fn strict_host_key_checking_rejects_disabling_pins() {
        assert!(validate_directive_value("StrictHostKeyChecking", "yes").is_ok());
        assert!(validate_directive_value("StrictHostKeyChecking", "accept-new").is_ok());
        assert!(validate_directive_value("StrictHostKeyChecking", "no").is_err());
        assert!(validate_directive_value("StrictHostKeyChecking", "ask").is_err());
        assert!(validate_directive_value("StrictHostKeyChecking", "off").is_err());
    }

    #[test]
    fn update_host_keys_rejects_ask() {
        assert!(validate_directive_value("UpdateHostKeys", "yes").is_ok());
        assert!(validate_directive_value("UpdateHostKeys", "no").is_ok());
        assert!(validate_directive_value("UpdateHostKeys", "ask").is_err());
    }

    #[test]
    fn number_ranges_are_enforced() {
        assert!(validate_directive_value("ServerAliveInterval", "15").is_ok());
        assert!(validate_directive_value("ServerAliveInterval", "0").is_ok());
        assert!(validate_directive_value("ServerAliveInterval", "3600").is_ok());
        assert!(validate_directive_value("ServerAliveInterval", "-1").is_err());
        assert!(validate_directive_value("ServerAliveInterval", "3601").is_err());

        assert!(validate_directive_value("NumberOfPasswordPrompts", "1").is_ok());
        assert!(validate_directive_value("NumberOfPasswordPrompts", "5").is_ok());
        assert!(validate_directive_value("NumberOfPasswordPrompts", "0").is_err());
        assert!(validate_directive_value("NumberOfPasswordPrompts", "6").is_err());

        assert!(validate_directive_value("RequiredRSASize", "1024").is_ok());
        assert!(validate_directive_value("RequiredRSASize", "4096").is_ok());
        assert!(validate_directive_value("RequiredRSASize", "512").is_err());
        assert!(validate_directive_value("RequiredRSASize", "8193").is_err());
    }

    #[test]
    fn injection_attempts_are_blocked() {
        for keyword in ["Ciphers", "ServerAliveInterval", "RemoteCommand", "SetEnv"] {
            assert!(validate_directive_value(keyword, "foo\nbar").is_err());
            assert!(validate_directive_value(keyword, "foo\rbar").is_err());
            assert!(validate_directive_value(keyword, "foo\0bar").is_err());
            assert!(validate_directive_value(keyword, "foo\\").is_err());
        }
    }

    #[test]
    fn blocked_options_are_rejected() {
        for forbidden in [
            "ProxyCommand",
            "LocalCommand",
            "Match",
            "Include",
            "IdentityFile",
            "UserKnownHostsFile",
            "GlobalKnownHostsFile",
            "ControlPath",
            "ControlMaster",
            "ControlPersist",
            "LocalForward",
            "RemoteForward",
            "DynamicForward",
            "IdentityAgent",
            "ForwardAgent",
            "ForwardX11",
            "SendEnv",
            "ConnectTimeout",
        ] {
            assert!(
                validate_directive_value(forbidden, "value").is_err(),
                "forbidden option '{forbidden}' must be rejected"
            );
        }
    }

    #[test]
    fn preferred_authentications_allows_only_publickey_and_password() {
        assert!(validate_directive_value("PreferredAuthentications", "publickey").is_ok());
        assert!(validate_directive_value("PreferredAuthentications", "password").is_ok());
        assert!(validate_directive_value("PreferredAuthentications", "publickey,password").is_ok());
        assert!(validate_directive_value("PreferredAuthentications", "password,publickey").is_ok());
        assert!(validate_directive_value("PreferredAuthentications", "gssapi-with-mic").is_err());
        assert!(
            validate_directive_value("PreferredAuthentications", "keyboard-interactive").is_err()
        );
    }

    #[test]
    fn setenv_allows_explicit_key_values_only() {
        assert!(validate_directive_value("SetEnv", "FOO=BAR").is_ok());
        assert!(validate_directive_value("SetEnv", "FOO=BAR BAZ=123").is_ok());
        assert!(validate_directive_value("SetEnv", "INVALID").is_err());
        assert!(validate_directive_value("SetEnv", "123=BAD").is_err());
        assert!(validate_directive_value("SetEnv", "FOO=\"two words\"").is_ok());
        assert!(validate_directive_value("SetEnv", "\"FOO=two words\"").is_ok());
        assert!(validate_directive_value("SetEnv", "FOO=${CLIENT_SECRET}").is_err());
        assert!(validate_directive_value("SetEnv", "FOO=%d").is_err());
    }

    #[test]
    fn context_gating_rejects_incompatible_directives() {
        let mut options = BTreeMap::new();
        options.insert("RemoteCommand".to_string(), "ls -la".to_string());

        assert!(
            validate_openssh_options_in_context(&options, SshOptionContext::InteractiveTerminal)
                .is_ok()
        );
        assert!(
            validate_openssh_options_in_context(&options, SshOptionContext::OneShotExec).is_err()
        );
        assert!(validate_openssh_options_in_context(&options, SshOptionContext::JumpHop).is_err());
        assert!(validate_openssh_options_in_context(&options, SshOptionContext::Ansible).is_err());

        let mut tty_options = BTreeMap::new();
        tty_options.insert("RequestTTY".to_string(), "yes".to_string());
        assert!(
            validate_openssh_options_in_context(
                &tty_options,
                SshOptionContext::InteractiveTerminal
            )
            .is_ok()
        );
        assert!(
            validate_openssh_options_in_context(&tty_options, SshOptionContext::OneShotExec)
                .is_err()
        );
        assert!(
            validate_openssh_options_in_context(&tty_options, SshOptionContext::JumpHop).is_err()
        );
        assert!(
            validate_openssh_options_in_context(&tty_options, SshOptionContext::Ansible).is_err()
        );
    }

    #[test]
    fn validate_ssh_options_value_rejects_invalid_types_and_keys() {
        assert!(validate_ssh_options_value(&json!("bad")).is_err());
        assert!(validate_ssh_options_value(&json!({"unknown_key": "val"})).is_err());
        assert!(validate_ssh_options_value(&json!({"shell": "bash"})).is_err());
        assert!(validate_ssh_options_value(&json!({"shell": "sh"})).is_ok());

        // Value must be string in openssh map, not number or boolean
        assert!(
            validate_ssh_options_value(&json!({"openssh": {"ServerAliveInterval": 15}})).is_err()
        );
        assert!(validate_ssh_options_value(&json!({"openssh": {"TCPKeepAlive": true}})).is_err());

        // Valid openssh map
        let valid = json!({
            "shell": "powershell",
            "openssh": {
                "ServerAliveInterval": "15",
                "TCPKeepAlive": "yes",
                "Ciphers": "chacha20-poly1305@openssh.com,aes256-gcm@openssh.com"
            }
        });
        let parsed = validate_ssh_options_value(&valid).expect("should validate");
        assert_eq!(parsed.shell.as_deref(), Some("powershell"));
        assert_eq!(parsed.openssh.len(), 3);
        assert_eq!(
            parsed
                .openssh
                .get("ServerAliveInterval")
                .map(String::as_str),
            Some("15")
        );
    }
}
