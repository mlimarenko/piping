//! Resolved provider endpoint vocabulary: the connection descriptor produced
//! by source resolution and consumed by every provider HTTP client.

use std::collections::HashMap;
use std::net::SocketAddr;

use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct LatestMetricSourceInfo {
    pub name: Option<String>,
    pub source_type: Option<String>,
    pub configured_from: String,
    pub query_url: String,
    pub credential_ref: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ResolvedMetricQuerySource {
    pub source_type: String,
    pub query_url: String,
    pub query_source_id: Option<Uuid>,
    pub token: Option<String>,
    pub info: LatestMetricSourceInfo,
    pub timeout_ms: u64,
    pub options: Value,
    pub pinned_resolution: Option<PinnedMonitoringResolution>,
}

#[derive(Debug, Clone)]
pub struct PinnedMonitoringResolution {
    pub host: String,
    pub addrs: Vec<SocketAddr>,
}

/// One verified native ping sample for a host.
///
/// `observed_at` is the sample's own clock, never the fetch or query time, and
/// `expires_at` is `observed_at + max_age`. `reachable` is true for any reply
/// (`0 <= loss < 1`); a total loss (`loss == 1`) is false.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativePingSample {
    pub observed_at: chrono::DateTime<chrono::Utc>,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub reachable: bool,
}

impl NativePingSample {
    /// Combine two series for one correlation key: the newest sample clock wins,
    /// and at the same clock any reply wins over a total loss.
    #[must_use]
    pub fn merge_newest(self, other: Self) -> Self {
        use std::cmp::Ordering;
        match other.observed_at.cmp(&self.observed_at) {
            Ordering::Greater => other,
            Ordering::Less => self,
            Ordering::Equal if other.reachable && !self.reachable => other,
            Ordering::Equal => self,
        }
    }
}

/// Select one verified sample from a matrix series `values` array.
///
/// Values are `[nativeTimestamp, "loss"]` pairs. A sample is usable only when
/// the timestamp is a finite positive instant no later than `now`, its
/// `timestamp + max_age` is still in the future, and the loss ratio is a finite
/// `0..=1`. Anything malformed or expired is skipped; the caller never
/// substitutes the query time.
#[must_use]
pub fn select_native_ping_sample(
    values: &[Value],
    max_age_seconds: u64,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<NativePingSample> {
    let max_age = chrono::Duration::seconds(i64::try_from(max_age_seconds).ok()?);
    values
        .iter()
        .filter_map(|value| native_ping_sample_from_value(value, max_age, now))
        .reduce(NativePingSample::merge_newest)
}

fn native_ping_sample_from_value(
    value: &Value,
    max_age: chrono::Duration,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<NativePingSample> {
    let sample = value.as_array()?;
    if sample.len() != 2 {
        return None;
    }
    let timestamp = sample[0].as_f64()?;
    if !timestamp.is_finite() || timestamp <= 0.0 || timestamp > i64::MAX as f64 {
        return None;
    }
    let observed_at = chrono::DateTime::from_timestamp(
        timestamp.trunc() as i64,
        (timestamp.fract() * 1_000_000_000.0) as u32,
    )?;
    if observed_at > now {
        return None;
    }
    let expires_at = observed_at.checked_add_signed(max_age)?;
    if expires_at <= now {
        return None;
    }
    let loss = sample[1].as_str()?.parse::<f64>().ok()?;
    if !loss.is_finite() || !(0.0..=1.0).contains(&loss) {
        return None;
    }
    Some(NativePingSample {
        observed_at,
        expires_at,
        reachable: loss < 1.0,
    })
}

/// Parse a Prometheus-compatible range matrix into one newest verified sample
/// per correlation key.
///
/// `None` means the response is not an authoritative successful `matrix`; the
/// caller must retain whatever it had. `Some(map)` is authoritative even when
/// the map is empty: series without a usable correlation label or with only
/// malformed, missing or expired samples contribute no sample. Duplicate series
/// for one key are resolved by [`NativePingSample::merge_newest`], never by
/// iteration order.
#[must_use]
pub fn parse_native_ping_matrix(
    response: &Value,
    correlation_label: &str,
    max_age_seconds: u64,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<HashMap<String, NativePingSample>> {
    let mut samples = HashMap::new();
    if response.get("status").and_then(Value::as_str) != Some("success")
        || response.pointer("/data/resultType").and_then(Value::as_str) != Some("matrix")
    {
        return None;
    }
    let series = response.pointer("/data/result").and_then(Value::as_array)?;
    for item in series {
        let Some(key) = item
            .get("metric")
            .and_then(|metric| metric.get(correlation_label))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let Some(values) = item.get("values").and_then(Value::as_array) else {
            continue;
        };
        let Some(sample) = select_native_ping_sample(values, max_age_seconds, now) else {
            continue;
        };
        samples
            .entry(key.to_string())
            .and_modify(|current: &mut NativePingSample| {
                *current = current.merge_newest(sample);
            })
            .or_insert(sample);
    }
    Some(samples)
}

/// Maximum age of a Zabbix current sample, shared by live reads and the poller.
pub fn zabbix_max_age_seconds(options: &Value) -> Result<u64, String> {
    let Some(value) = options.get("max_age_seconds") else {
        return Ok(300);
    };
    value
        .as_u64()
        .filter(|seconds| (30..=86_400).contains(seconds))
        .ok_or_else(|| "max_age_seconds must be an integer between 30 and 86400".to_string())
}

/// Native observation and source-owned expiry from a Zabbix current-value
/// envelope.
///
/// `None` means the envelope carries no usable native clock (missing, zero,
/// non-integer, non-string value or future) or the sample is already expired
/// at `now`: callers must report the observation as unknown and never fall
/// back to the fetch time. `ttl` is the source's freshness window, so a sample
/// is expired when `observed_at + ttl <= now`, the same boundary the poller's
/// scalar projection and the current-value provider check apply.
pub fn zabbix_envelope_sample_times(
    envelope: &Value,
    ttl: chrono::Duration,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)> {
    if envelope.get("provider")?.as_str()? != "zabbix" || envelope.get("value")?.as_str().is_none()
    {
        return None;
    }
    let clock = envelope.get("clock")?.as_str()?.parse::<i64>().ok()?;
    if clock <= 0 {
        return None;
    }
    let observed_at = chrono::DateTime::from_timestamp(clock, 0)?;
    let expires_at = observed_at.checked_add_signed(ttl)?;
    if observed_at > now || expires_at <= now {
        return None;
    }
    Some((observed_at, expires_at))
}

pub fn validate_zabbix_source_options(options: &Value) -> Result<(), String> {
    if !options.is_object() {
        return Err("Zabbix source options must be an object".to_string());
    }
    zabbix_max_age_seconds(options)?;
    if ["token", "api_token", "password", "auth", "authorization"]
        .iter()
        .any(|field| options.get(field).is_some())
    {
        return Err(
            "Zabbix credentials must use the named-secret binding, not options".to_string(),
        );
    }
    for (field, allowed) in [
        ("auth_mode", &["bearer"][..]),
        ("host_match", &["host_name", "host_address", "host_id"][..]),
    ] {
        if let Some(value) = options.get(field)
            && !value.as_str().is_some_and(|value| allowed.contains(&value))
        {
            return Err(format!("{field} must be one of {}", allowed.join(", ")));
        }
    }
    if let Some(value) = options.get("monitored_only")
        && !value.is_boolean()
    {
        return Err("monitored_only must be a boolean".to_string());
    }
    for field in ["zabbix_host", "zabbix_hostid"] {
        if let Some(value) = options.get(field)
            && !value.as_str().is_some_and(|value| !value.trim().is_empty())
        {
            return Err(format!("{field} must be a non-empty string"));
        }
    }
    if let Some(value) = options.get("zabbix_groupids")
        && !value.as_array().is_some_and(|values| {
            values.iter().all(|value| {
                value
                    .as_str()
                    .and_then(|id| id.parse::<u64>().ok())
                    .is_some_and(|id| id > 0)
            })
        })
    {
        return Err("zabbix_groupids must be an array of positive ID strings".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(seconds: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(seconds, 0).unwrap()
    }

    #[test]
    fn native_ping_selects_the_newest_sample_and_prefers_a_reply_at_equal_clock() {
        let now = at(1_000);
        let values = vec![
            json!([900, "0"]),
            json!([990, "0"]),
            json!([990, "1"]),
            json!([980, "0.5"]),
        ];

        let sample = select_native_ping_sample(&values, 30, now).expect("newest sample");

        assert_eq!(sample.observed_at, at(990));
        assert_eq!(sample.expires_at, at(1_020));
        assert!(
            sample.reachable,
            "at one clock any reply wins over a total loss"
        );
    }

    #[test]
    fn native_ping_newer_total_loss_beats_an_older_reply() {
        let now = at(1_000);
        let older_reply =
            select_native_ping_sample(&[json!([980, "0"]), json!([990, "1"])], 30, now)
                .expect("sample");
        let newer_reply =
            select_native_ping_sample(&[json!([980, "1"]), json!([990, "0"])], 30, now)
                .expect("sample");

        assert!(!older_reply.reachable);
        assert!(newer_reply.reachable);
    }

    #[test]
    fn native_ping_rejects_expired_future_zero_and_malformed_samples() {
        let now = at(1_000);
        for values in [
            vec![json!([900, "1"])],
            vec![json!([970, "1"])],
            vec![json!([1_001, "1"])],
            vec![json!([0, "1"])],
            vec![json!([-1, "1"])],
            vec![json!([980, "1.5"])],
            vec![json!([980, "-0.1"])],
            vec![json!([980, "NaN"])],
            vec![json!([980, 0])],
            vec![json!([980])],
            vec![json!([980, "1", "extra"])],
            vec![json!("not-a-sample")],
        ] {
            assert!(
                select_native_ping_sample(&values, 30, now).is_none(),
                "{values:?}"
            );
        }
        // `observed_at + max_age == now` is already expired, `+1` is not.
        assert!(select_native_ping_sample(&[json!([971, "1"])], 29, now).is_none());
        assert!(select_native_ping_sample(&[json!([971, "1"])], 30, now).is_some());
    }

    #[test]
    fn native_ping_matrix_merges_duplicate_series_by_measured_reachability() {
        let now = at(1_000);
        let key = "00000000-0000-4000-8000-000000000001";
        let response = json!({
            "status": "success",
            "data": {
                "resultType": "matrix",
                "result": [
                    {
                        "metric": {"piping_target_id": key},
                        "values": [[980, "0"]],
                    },
                    {
                        "metric": {"piping_target_id": key},
                        "values": [[990, "0"]],
                    },
                ],
            },
        });

        let samples = parse_native_ping_matrix(&response, "piping_target_id", 30, now)
            .expect("authoritative matrix");

        let sample = samples.get(key).expect("merged sample");
        assert_eq!(sample.observed_at, at(990));
        assert!(sample.reachable, "the newer reply wins");
    }

    #[test]
    fn native_ping_matrix_distinguishes_non_matrix_from_an_authoritative_empty_result() {
        let now = at(1_000);
        for response in [
            json!({"status": "error"}),
            json!({"status": "success", "data": {"resultType": "vector", "result": []}}),
            json!({"status": "success", "data": {"resultType": "matrix"}}),
        ] {
            assert!(
                parse_native_ping_matrix(&response, "piping_target_id", 30, now).is_none(),
                "{response}"
            );
        }

        for response in [
            json!({"status": "success", "data": {"resultType": "matrix", "result": [{}]}}),
            json!({
                "status": "success",
                "data": {
                    "resultType": "matrix",
                    "result": [{
                        "metric": {"piping_target_id": "00000000-0000-4000-8000-000000000001"},
                        "values": [[980]],
                    }],
                },
            }),
            json!({"status": "success", "data": {"resultType": "matrix", "result": []}}),
        ] {
            let samples = parse_native_ping_matrix(&response, "piping_target_id", 30, now)
                .expect("a successful matrix is authoritative");
            assert!(samples.is_empty(), "{response}");
        }
    }

    #[test]
    fn zabbix_envelope_sample_times_use_native_clock_and_configured_window() {
        let now = at(1_700_000_100);
        let value = json!({"provider": "zabbix", "clock": "1700000000", "value": "0"});
        let (observed, expires) =
            zabbix_envelope_sample_times(&value, chrono::Duration::seconds(600), now).unwrap();
        assert_eq!(observed, at(1_700_000_000));
        assert_eq!(expires, at(1_700_000_600));
        let (_, default_expires) =
            zabbix_envelope_sample_times(&value, chrono::Duration::seconds(300), now).unwrap();
        assert_eq!(default_expires, at(1_700_000_300));
        // `observed_at + ttl == now` is already expired, matching the poller.
        assert!(
            zabbix_envelope_sample_times(&value, chrono::Duration::seconds(100), now).is_none()
        );
        assert!(
            zabbix_envelope_sample_times(&value, chrono::Duration::seconds(101), now).is_some()
        );
    }

    #[test]
    fn zabbix_envelope_sample_times_reject_missing_invalid_and_future_clocks() {
        let now = at(1_700_000_100);
        let ttl = chrono::Duration::seconds(300);
        for value in [
            json!({}),
            json!({"provider": "zabbix", "clock": "0", "value": "0"}),
            json!({"provider": "zabbix", "clock": "bad", "value": "0"}),
            json!({"provider": "zabbix", "clock": "1700000101", "value": "0"}),
            json!({"provider": "zabbix", "clock": "1700000000"}),
            json!({"provider": "zabbix", "clock": "1700000000", "value": 5}),
            json!({"provider": "other", "clock": "1700000000", "value": "0"}),
        ] {
            assert!(zabbix_envelope_sample_times(&value, ttl, now).is_none());
        }
    }

    #[test]
    fn zabbix_freshness_has_a_bounded_default_and_rejects_invalid_limits() {
        assert_eq!(zabbix_max_age_seconds(&json!({})), Ok(300));
        assert_eq!(
            zabbix_max_age_seconds(&json!({"max_age_seconds": 30})),
            Ok(30)
        );
        assert_eq!(
            zabbix_max_age_seconds(&json!({"max_age_seconds": 86400})),
            Ok(86400)
        );
        for limit in [
            json!(0),
            json!(29),
            json!(86401),
            json!(-1),
            json!("300"),
            json!(30.5),
        ] {
            assert!(zabbix_max_age_seconds(&json!({"max_age_seconds": limit})).is_err());
        }
    }

    #[test]
    fn zabbix_options_reject_mistyped_mapping_and_authentication() {
        for options in [
            Value::Null,
            json!({"auth_mode": "password"}),
            json!({"auth_mode": "auth_param"}),
            json!({"host_match": "anything"}),
            json!({"monitored_only": "false"}),
            json!({"zabbix_host": ""}),
            json!({"zabbix_groupids": ["0"]}),
            json!({"zabbix_groupids": [1]}),
            json!({"auth": {}}),
        ] {
            assert!(validate_zabbix_source_options(&options).is_err());
        }
        assert!(
            validate_zabbix_source_options(&json!({
                "auth_mode": "bearer",
                "host_match": "host_name",
                "zabbix_host": "$host",
                "zabbix_groupids": ["1", "2"],
                "monitored_only": true
            }))
            .is_ok()
        );
    }
}
