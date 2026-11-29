//! Connect-timeout semantics shared by proxy transports and prepared SSH routes.

use serde_json::Value;

pub const DEFAULT_PROXY_CONNECT_TIMEOUT_SECS: f64 = 15.0;
pub const MIN_PROXY_CONNECT_TIMEOUT_SECS: f64 = 1.0;
pub const MAX_PROXY_CONNECT_TIMEOUT_SECS: f64 = 300.0;

pub fn extract_connect_timeout_seconds(payload: &Value) -> Result<f64, &'static str> {
    let Some(value) = payload.get("timeout") else {
        return Ok(DEFAULT_PROXY_CONNECT_TIMEOUT_SECS);
    };
    let seconds = value
        .as_f64()
        .filter(|value| value.is_finite() && *value > 0.0)
        .ok_or("Invalid timeout value")?;
    Ok(seconds.clamp(
        MIN_PROXY_CONNECT_TIMEOUT_SECS,
        MAX_PROXY_CONNECT_TIMEOUT_SECS,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numeric_timeout_is_bounded_and_invalid_types_fail_closed() {
        assert_eq!(
            extract_connect_timeout_seconds(&json!({"timeout": 7})),
            Ok(7.0)
        );
        assert_eq!(
            extract_connect_timeout_seconds(&json!({"timeout": 0.1})),
            Ok(1.0)
        );
        assert_eq!(
            extract_connect_timeout_seconds(&json!({"timeout": 9999})),
            Ok(300.0)
        );
        for value in [json!(0), json!(-1), json!("7"), Value::Null] {
            assert!(extract_connect_timeout_seconds(&json!({"timeout": value})).is_err());
        }
    }
}
