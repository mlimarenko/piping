//! Bounded MiniJinja-based template renderer (`PIP-374`, `PIP-373`, `PIP-384`).
//!
//! Single canonical template engine owned by `piping-inventory-domain`:
//! - Strict undefined (`UndefinedBehavior::Strict`): unknown variables fail with
//!   source position instead of silently rendering empty strings.
//! - Fuel, recursion depth, input size, and output size limits — no partial
//!   output is ever returned on error.
//! - No filesystem, network, shell, SQL, or arbitrary callable access; only
//!   explicitly allowlisted immutable includes (if supplied) may be loaded.
//! - Rejects secret sentinel keys/objects in input context.
//! - Output policies (`text`, `json`, `csv`, `yaml`) validate/sanitize output
//!   and return deterministic bytes + SHA-256 digest.

use std::collections::BTreeMap;

use minijinja::{AutoEscape, Environment, UndefinedBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::errors::AppError;

pub const MAX_TEMPLATE_BYTES: usize = 128 * 1024;
pub const MAX_CONTEXT_BYTES: usize = 512 * 1024;
pub const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
pub const DEFAULT_MAX_FUEL: u64 = 200_000;
pub const DEFAULT_MAX_RECURSION: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TemplateOutputPolicy {
    Text,
    Json,
    Csv,
    Yaml,
}

impl TemplateOutputPolicy {
    pub fn parse(raw: &str) -> Result<Self, AppError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "text" | "plain" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            "csv" => Ok(Self::Csv),
            "yaml" | "yml" => Ok(Self::Yaml),
            other => Err(AppError::Validation(format!(
                "invalid template output_policy `{other}`; expected text, json, csv, or yaml"
            ))),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
            Self::Csv => "csv",
            Self::Yaml => "yaml",
        }
    }

    pub const fn default_mime_type(self) -> &'static str {
        match self {
            Self::Text => "text/plain; charset=utf-8",
            Self::Json => "application/json; charset=utf-8",
            Self::Csv => "text/csv; charset=utf-8",
            Self::Yaml => "application/yaml; charset=utf-8",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TemplateRenderLimits {
    pub max_template_bytes: usize,
    pub max_context_bytes: usize,
    pub max_output_bytes: usize,
    pub max_fuel: u64,
    pub max_recursion: usize,
}

impl Default for TemplateRenderLimits {
    fn default() -> Self {
        Self {
            max_template_bytes: MAX_TEMPLATE_BYTES,
            max_context_bytes: MAX_CONTEXT_BYTES,
            max_output_bytes: MAX_OUTPUT_BYTES,
            max_fuel: DEFAULT_MAX_FUEL,
            max_recursion: DEFAULT_MAX_RECURSION,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RenderedTemplateOutput {
    pub rendered: String,
    pub sha256: String,
    pub bytes: usize,
    pub output_policy: TemplateOutputPolicy,
}

/// Reject secret sentinel keys or secret-reference payloads in render context
/// so template rendering can never expose secret material.
fn reject_secret_inputs(value: &Value, path: &str) -> Result<(), AppError> {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let lower = k.to_ascii_lowercase();
                if lower == "__secret__"
                    || lower == "secret_ref"
                    || lower == "secret_value"
                    || lower == "secret_plaintext"
                {
                    return Err(AppError::Validation(format!(
                        "secret input is forbidden in template context at `{path}/{k}`"
                    )));
                }
                let child_path = if path.is_empty() {
                    format!("/{k}")
                } else {
                    format!("{path}/{k}")
                };
                reject_secret_inputs(v, &child_path)?;
            }
        }
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                reject_secret_inputs(item, &format!("{path}/{idx}"))?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Sanitize CSV cells against spreadsheet formula injection while preserving
/// valid CSV line structure.
fn sanitize_csv_output(raw: &str) -> String {
    raw.lines()
        .map(|line| {
            line.split(',')
                .map(|cell| {
                    let trimmed = cell.trim_start();
                    if matches!(
                        trimmed.chars().next(),
                        Some('=' | '+' | '-' | '@' | '\t' | '\r')
                    ) {
                        format!("'{cell}")
                    } else {
                        cell.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Validate template syntax without rendering (strict mode, bounded size).
pub fn validate_template_syntax(
    template_code: &str,
    limits: TemplateRenderLimits,
) -> Result<(), AppError> {
    if template_code.len() > limits.max_template_bytes {
        return Err(AppError::Validation(format!(
            "template_code exceeds maximum size of {} bytes",
            limits.max_template_bytes
        )));
    }
    let mut env = Environment::new();
    env.set_auto_escape_callback(|_| AutoEscape::None);
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    env.set_fuel(Some(limits.max_fuel));
    env.set_recursion_limit(limits.max_recursion);
    env.add_template("main", template_code).map_err(|err| {
        let loc = err
            .line()
            .map(|line| format!(" at line {line}"))
            .unwrap_or_default();
        AppError::Validation(format!("template syntax error{loc}: {err}"))
    })
}

/// Render `template_code` with `context` and optional allowlisted immutable
/// `includes` under strict undefined, fuel/size/depth limits, and output policy.
pub fn render_bounded_template(
    template_code: &str,
    context: &Value,
    policy: TemplateOutputPolicy,
    includes: &BTreeMap<String, String>,
    limits: TemplateRenderLimits,
) -> Result<RenderedTemplateOutput, AppError> {
    if template_code.len() > limits.max_template_bytes {
        return Err(AppError::Validation(format!(
            "template_code exceeds maximum size of {} bytes",
            limits.max_template_bytes
        )));
    }
    if !context.is_object() {
        return Err(AppError::Validation(
            "template render context must be a JSON object".to_string(),
        ));
    }
    let context_bytes = serde_json::to_vec(context)
        .map(|b| b.len())
        .unwrap_or(limits.max_context_bytes + 1);
    if context_bytes > limits.max_context_bytes {
        return Err(AppError::Validation(format!(
            "template render context exceeds maximum size of {} bytes",
            limits.max_context_bytes
        )));
    }
    reject_secret_inputs(context, "")?;

    let mut env = Environment::new();
    env.set_auto_escape_callback(|_| AutoEscape::None);
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    env.set_fuel(Some(limits.max_fuel));
    env.set_recursion_limit(limits.max_recursion);

    for (inc_name, inc_body) in includes {
        if inc_body.len() > limits.max_template_bytes {
            return Err(AppError::Validation(format!(
                "included template `{inc_name}` exceeds maximum size"
            )));
        }
        env.add_template_owned(inc_name.clone(), inc_body.clone())
            .map_err(|err| {
                AppError::Validation(format!(
                    "included template `{inc_name}` syntax error: {err}"
                ))
            })?;
    }

    env.add_template("main", template_code).map_err(|err| {
        let loc = err
            .line()
            .map(|line| format!(" at line {line}"))
            .unwrap_or_default();
        AppError::Validation(format!("template syntax error{loc}: {err}"))
    })?;

    let tmpl = env
        .get_template("main")
        .map_err(|err| AppError::Internal(format!("failed to load compiled template: {err}")))?;

    let raw_output = tmpl.render(context).map_err(|err| {
        let loc = err
            .line()
            .map(|line| format!(" at line {line}"))
            .unwrap_or_default();
        AppError::Validation(format!("template render error{loc}: {err}"))
    })?;

    if raw_output.len() > limits.max_output_bytes {
        return Err(AppError::Validation(format!(
            "rendered template output exceeds maximum size of {} bytes",
            limits.max_output_bytes
        )));
    }

    let rendered = match policy {
        TemplateOutputPolicy::Json => {
            serde_json::from_str::<Value>(&raw_output).map_err(|err| {
                AppError::Validation(format!(
                    "rendered template output is not valid JSON: {err}"
                ))
            })?;
            raw_output
        }
        TemplateOutputPolicy::Csv => sanitize_csv_output(&raw_output),
        TemplateOutputPolicy::Text | TemplateOutputPolicy::Yaml => raw_output,
    };

    if rendered.len() > limits.max_output_bytes {
        return Err(AppError::Validation(format!(
            "rendered template output exceeds maximum size of {} bytes",
            limits.max_output_bytes
        )));
    }

    let digest = Sha256::digest(rendered.as_bytes());
    let sha256 = hex::encode(digest);
    let bytes = rendered.len();

    Ok(RenderedTemplateOutput {
        rendered,
        sha256,
        bytes,
        output_policy: policy,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_deterministic_text_and_reports_undefined_line() {
        let tmpl = "hostname {{ device.name }}\nntp server {{ ntp }}";
        let ctx = json!({ "device": { "name": "edge-01" }, "ntp": "10.0.0.1" });
        let out1 = render_bounded_template(
            tmpl,
            &ctx,
            TemplateOutputPolicy::Text,
            &BTreeMap::new(),
            TemplateRenderLimits::default(),
        )
        .expect("render ok");
        let out2 = render_bounded_template(
            tmpl,
            &ctx,
            TemplateOutputPolicy::Text,
            &BTreeMap::new(),
            TemplateRenderLimits::default(),
        )
        .expect("render ok");
        assert_eq!(out1.rendered, "hostname edge-01\nntp server 10.0.0.1");
        assert_eq!(out1.sha256, out2.sha256);

        let err = render_bounded_template(
            "line1\n{{ missing_var }}",
            &ctx,
            TemplateOutputPolicy::Text,
            &BTreeMap::new(),
            TemplateRenderLimits::default(),
        )
        .expect_err("undefined var must fail");
        assert!(err.to_string().contains("line 2"), "got {err}");
    }

    #[test]
    fn enforces_json_policy_fuel_size_and_secret_guard() {
        let ctx = json!({ "name": "sw-1" });
        assert!(
            render_bounded_template(
                r#"{"host": "{{ name }}"}"#,
                &ctx,
                TemplateOutputPolicy::Json,
                &BTreeMap::new(),
                TemplateRenderLimits::default(),
            )
            .is_ok()
        );
        assert!(
            render_bounded_template(
                "{not-json",
                &ctx,
                TemplateOutputPolicy::Json,
                &BTreeMap::new(),
                TemplateRenderLimits::default(),
            )
            .is_err()
        );

        let secret_ctx = json!({ "auth": { "secret_ref": "vault://x" } });
        assert!(
            render_bounded_template(
                "ok",
                &secret_ctx,
                TemplateOutputPolicy::Text,
                &BTreeMap::new(),
                TemplateRenderLimits::default(),
            )
            .is_err()
        );

        let tight = TemplateRenderLimits {
            max_fuel: 10,
            ..Default::default()
        };
        assert!(
            render_bounded_template(
                "{% for i in range(100) %}{{ i }}{% endfor %}",
                &ctx,
                TemplateOutputPolicy::Text,
                &BTreeMap::new(),
                tight,
            )
            .is_err()
        );

        let small_out = TemplateRenderLimits {
            max_output_bytes: 5,
            ..Default::default()
        };
        assert!(
            render_bounded_template(
                "0123456789",
                &ctx,
                TemplateOutputPolicy::Text,
                &BTreeMap::new(),
                small_out,
            )
            .is_err()
        );
    }

    #[test]
    fn supports_allowlisted_includes_and_csv_formula_neutralization() {
        let mut includes = BTreeMap::new();
        includes.insert("header.j2".to_string(), "! generated for {{ name }}".to_string());
        let out = render_bounded_template(
            "{% include 'header.j2' %}\nend",
            &json!({ "name": "core-1" }),
            TemplateOutputPolicy::Text,
            &includes,
            TemplateRenderLimits::default(),
        )
        .expect("include ok");
        assert_eq!(out.rendered, "! generated for core-1\nend");

        let csv = render_bounded_template(
            "name,note\n{{ name }},=CMD()",
            &json!({ "name": "rtr-1" }),
            TemplateOutputPolicy::Csv,
            &BTreeMap::new(),
            TemplateRenderLimits::default(),
        )
        .expect("csv ok");
        assert_eq!(csv.rendered, "name,note\nrtr-1,'=CMD()");
    }
}
