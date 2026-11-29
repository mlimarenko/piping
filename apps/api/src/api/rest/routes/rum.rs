//! Public browser RUM relay.
//!
//! The SPA asks `GET /api/v1/rum/config` what this deployment allows and posts
//! Web Vitals, JS errors and product events to `POST /api/v1/rum/report`. These
//! handlers are the only browser-facing telemetry boundary: the browser never
//! receives collector credentials or an OTLP endpoint. Export is owned by the
//! backend's configured OTLP pipeline.
//!
//! Safeguards live here, not in the client:
//! - an operator switch (`observability.browser_telemetry_enabled`): a disabled
//!   relay records nothing at all — no metric series, no OTLP point, no log;
//! - a route-local body limit and a fixed maximum event count;
//! - a process-wide token bucket so one client cannot amplify into the scrape
//!   registry;
//! - closed vocabularies for metrics, error sources, routes, failure classes and
//!   product events;
//! - a release resolved only against the finite operator-approved set; a
//!   missing or unapproved browser build is `unknown`, never the backend's own
//!   release;
//! - browser stack text is never logged: a syntactically valid asset name
//!   does not prove membership in the browser build;
//! - every accepted JS failure logged with bounded attribution (`source`,
//!   `route`, `release`, closed `boundary`, `fault`), even without a stack.

use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use axum::{
    Json,
    extract::{DefaultBodyLimit, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use piping_inventory_domain::config;
use piping_inventory_domain::observability::metrics;
use piping_inventory_domain::observability::{EventFields, LogLevel, log_event};
use piping_inventory_domain::version::is_canonical_release;

/// Version of the browser payload contract. A different version is rejected
/// instead of guessed: the client and relay deploy together.
const PAYLOAD_VERSION: u8 = 1;
/// One report is a small batch; more than this is not a real browser.
const MAX_EVENTS: usize = 20;
/// Route-local body cap. A normal report is well under 2 KiB.
pub const MAX_REPORT_BYTES: usize = 8 * 1024;
const BUCKET_CAPACITY: f64 = 120.0;
const BUCKET_REFILL_PER_SECOND: f64 = 30.0;

/// The route is mounted with its own body limit so the global API limit stays
/// generous for inventory uploads.
pub fn route() -> axum::routing::MethodRouter<crate::app::AppState> {
    post(report_handler).layer(DefaultBodyLimit::max(MAX_REPORT_BYTES))
}

/// What the browser may do in this deployment.
///
/// `enabled` is the operator switch for the whole relay. `default_enabled` is
/// the default when the browser has no saved choice; a saved refusal always
/// wins in the browser, which is why the backend never sends a decision.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct RumConfig {
    pub enabled: bool,
    pub default_enabled: bool,
}

/// Public bootstrap for the browser telemetry client. No session and no
/// credentials: the answer is a fixed pair of booleans.
pub async fn config_handler(State(state): State<AppState>) -> Json<RumConfig> {
    Json(rum_config(&state.settings.observability))
}

fn rum_config(observability: &config::ObservabilityConfig) -> RumConfig {
    RumConfig {
        enabled: observability.browser_telemetry_enabled,
        default_enabled: observability.browser_telemetry_default_enabled,
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RumReport {
    pub version: u8,
    /// Browser build identity this tab claims. Absent or `null` is an explicit
    /// unknown; the relay never substitutes its own release.
    #[serde(default)]
    pub release: Option<String>,
    pub events: Vec<RumEvent>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RumEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    metric: Option<String>,
    #[serde(default)]
    value: Option<f64>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    route: Option<String>,
    #[serde(default)]
    stack: Option<String>,
    /// React boundary that caught the error: `app`, `page` or `workspace`.
    /// Log-only; an unapproved value is dropped.
    #[serde(default)]
    boundary: Option<String>,
    /// Failure kind: `module_load` for a chunk that never loaded, otherwise
    /// `exception`. Log-only; an unapproved value falls back to `exception`.
    #[serde(default)]
    fault: Option<String>,
    #[serde(default)]
    status: Option<u16>,
    #[serde(default)]
    event: Option<String>,
}

struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(now: Instant) -> Self {
        Self {
            tokens: BUCKET_CAPACITY,
            last_refill: now,
        }
    }

    fn try_acquire(&mut self, now: Instant) -> bool {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.tokens = (self.tokens + elapsed * BUCKET_REFILL_PER_SECOND).min(BUCKET_CAPACITY);
        self.last_refill = now;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

static REPORT_LIMITER: OnceLock<Mutex<TokenBucket>> = OnceLock::new();

fn limiter() -> &'static Mutex<TokenBucket> {
    REPORT_LIMITER.get_or_init(|| Mutex::new(TokenBucket::new(Instant::now())))
}

fn within_rate_limit() -> bool {
    #[expect(
        clippy::expect_used,
        reason = "the relay mutex has no panicking critical section; poisoning means a previous panic already aborted the request"
    )]
    let mut bucket = limiter().lock().expect("rum relay limiter lock");
    bucket.try_acquire(Instant::now())
}

async fn report_handler(State(state): State<AppState>, Json(report): Json<RumReport>) -> Response {
    let observability = &state.settings.observability;
    handle_report(
        report,
        observability.browser_telemetry_enabled,
        &observability.browser_telemetry_retained_releases,
    )
}

/// Resolve the claimed browser release to one `release` label value.
///
/// `Ok` is a value from the finite approved set — the running backend release or
/// one explicitly retained browser release — or [`metrics::UNKNOWN_RELEASE`]
/// when the claim is well formed but not approved. `Err` is a claim outside the
/// release grammar: the report is rejected rather than recorded under a
/// guessed label. An absent claim is `unknown`, never the backend release.
fn resolve_release<'a>(claimed: Option<&str>, retained: &'a [String]) -> Result<&'a str, ()> {
    let Some(claimed) = claimed else {
        return Ok(metrics::UNKNOWN_RELEASE);
    };
    if !is_canonical_release(claimed) {
        return Err(());
    }
    if claimed == piping_inventory_domain::PRODUCT_VERSION {
        return Ok(piping_inventory_domain::PRODUCT_VERSION);
    }
    Ok(retained
        .iter()
        .find(|release| release.as_str() == claimed)
        .map_or(metrics::UNKNOWN_RELEASE, String::as_str))
}

/// Closed React boundary names a browser may name. `boundary` is log-only: it
/// never becomes a metric label, so an app, page and workspace failure cannot
/// grow label cardinality.
const JS_ERROR_BOUNDARIES: [&str; 3] = ["app", "page", "workspace"];
/// Default failure kind. Present in every JS error log record so an operator
/// can tell an ordinary exception from a chunk that never loaded.
const JS_ERROR_FAULT_EXCEPTION: &str = "exception";
/// Closed failure kinds: a thrown exception or a `module_load` chunk failure.
const JS_ERROR_FAULTS: [&str; 2] = [JS_ERROR_FAULT_EXCEPTION, "module_load"];

/// Collapse a boundary claim to one closed value.
///
/// `None` when the report names no boundary or names something unapproved: an
/// arbitrary string never reaches a log record.
fn bounded_boundary(raw: Option<&str>) -> Option<&'static str> {
    raw.and_then(|claimed| {
        JS_ERROR_BOUNDARIES
            .iter()
            .copied()
            .find(|known| *known == claimed)
    })
}

/// Collapse a failure-kind claim to one closed value.
///
/// An absent, empty or unapproved claim is [`JS_ERROR_FAULT_EXCEPTION`]; the
/// supplied string is never echoed.
fn bounded_fault(raw: Option<&str>) -> &'static str {
    raw.and_then(|claimed| {
        JS_ERROR_FAULTS
            .iter()
            .copied()
            .find(|known| *known == claimed)
    })
    .unwrap_or(JS_ERROR_FAULT_EXCEPTION)
}

/// Report intake behind the operator switch.
///
/// A disabled deployment answers `404` and records nothing: the early return is
/// before the rate limiter, the recorders and the error log, so a report that
/// arrives anyway cannot create a metric series, an OTLP point or a log record.
/// Splitting this from the extractors keeps the contract testable without a
/// database-backed `AppState`.
fn handle_report(report: RumReport, enabled: bool, retained_releases: &[String]) -> Response {
    if !enabled {
        return (StatusCode::NOT_FOUND, "").into_response();
    }

    if !within_rate_limit() {
        metrics::record_report("rate_limited");
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, "1")],
            "telemetry rate limit exceeded",
        )
            .into_response();
    }

    if report.version != PAYLOAD_VERSION
        || report.events.is_empty()
        || report.events.len() > MAX_EVENTS
    {
        metrics::record_report("rejected");
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsupported telemetry report",
        )
            .into_response();
    }

    let release = match resolve_release(report.release.as_deref(), retained_releases) {
        Ok(release) => release,
        Err(()) => {
            metrics::record_report("rejected");
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                "unsupported telemetry report",
            )
                .into_response();
        }
    };

    let mut accepted = 0_usize;
    for event in report.events {
        match event.kind.as_str() {
            "vital" => {
                let (Some(metric), Some(value)) = (event.metric, event.value) else {
                    continue;
                };
                if metrics::VITAL_METRICS.contains(&metric.as_str())
                    && value.is_finite()
                    && value >= 0.0
                {
                    metrics::record_vital(release, &metric, value);
                    accepted += 1;
                }
            }
            "js_error" => {
                let Some(source) = event.source else {
                    continue;
                };
                if !metrics::JS_ERROR_SOURCES.contains(&source.as_str()) {
                    continue;
                }
                let route = metrics::bounded_route(event.route.as_deref().unwrap_or(""));
                metrics::record_js_error(release, &source, route);

                let has_stack = event
                    .stack
                    .as_deref()
                    .is_some_and(|stack| !stack.trim().is_empty());
                let mut fields = EventFields::anonymous()
                    .with_status("js_error")
                    .with_error("browser_js_error", "browser JavaScript failure")
                    .with_noise_key(source.as_str())
                    .with_context("source", source)
                    .with_context("route", route)
                    .with_context("release", release)
                    .with_context("fault", bounded_fault(event.fault.as_deref()))
                    .with_context("stack", if has_stack { "present" } else { "absent" });
                if let Some(boundary) = bounded_boundary(event.boundary.as_deref()) {
                    fields = fields.with_context("boundary", boundary);
                }
                log_event(LogLevel::Warning, "web_rum.js_error", fields);
                accepted += 1;
            }
            "api_failure" => {
                let (Some(route), Some(status)) = (event.route, event.status) else {
                    continue;
                };
                let Some(status_class) = metrics::classify_api_status(status) else {
                    continue;
                };
                let route = metrics::bounded_route(&route);
                metrics::record_api_failure(release, route, status_class);
                accepted += 1;
            }
            "product_event" => {
                let Some(name) = event.event else {
                    continue;
                };
                if metrics::PRODUCT_EVENTS
                    .iter()
                    .any(|(known, _)| *known == name.as_str())
                {
                    metrics::record_product_event(release, &name);
                    accepted += 1;
                }
            }
            _ => {}
        }
    }

    metrics::record_report(if accepted == 0 {
        "rejected"
    } else {
        "accepted"
    });
    (StatusCode::ACCEPTED, "").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn payload_rejects_unknown_fields_and_types() {
        assert!(
            serde_json::from_str::<RumReport>(
                r#"{"version":1,"events":[{"type":"vital","metric":"lcp","value":1}],"extra":true}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<RumReport>(
                r#"{"version":1,"events":[{"type":"vital","metric":"lcp","value":1,"secret":"x"}]}"#
            )
            .is_err()
        );
        // The event kind is a bounded string checked by the handler; an
        // unknown kind parses and is dropped without reaching a recorder.
        let report: RumReport =
            serde_json::from_str(r#"{"version":1,"events":[{"type":"click","route":"/x"}]}"#)
                .expect("unknown kind is dropped, not a parse failure");
        assert_eq!(report.events[0].kind, "click");
    }

    #[test]
    fn payload_accepts_the_contract() {
        let report: RumReport = serde_json::from_str(
            r#"{"version":1,"release":"0.9.0","events":[{"type":"vital","metric":"lcp","value":1234.5},{"type":"js_error","source":"uncaught","route":"/connections","stack":"at https://x/assets/a.js:1:2"},{"type":"api_failure","route":"/api/v1/connections/sessions","status":503},{"type":"product_event","event":"playbook_job_created"}]}"#,
        )
        .expect("valid report");
        assert_eq!(report.events.len(), 4);
        assert_eq!(report.release.as_deref(), Some("0.9.0"));

        let anonymous: RumReport = serde_json::from_str(
            r#"{"version":1,"release":null,"events":[{"type":"vital","metric":"lcp","value":1}]}"#,
        )
        .expect("an explicit null release is a valid unknown");
        assert_eq!(anonymous.release, None);
    }

    /// The claim resolves only against the finite approved set: the running
    /// release, an explicitly retained browser release, or `unknown`.
    #[test]
    fn release_resolves_only_against_the_approved_set() {
        let retained = vec!["0.9.0".to_string(), "0.8.4-rc.2".to_string()];
        assert_eq!(
            resolve_release(None, &retained),
            Ok(metrics::UNKNOWN_RELEASE)
        );
        assert_eq!(
            resolve_release(Some(piping_inventory_domain::PRODUCT_VERSION), &retained),
            Ok(piping_inventory_domain::PRODUCT_VERSION)
        );
        assert_eq!(resolve_release(Some("0.9.0"), &retained), Ok("0.9.0"));
        assert_eq!(
            resolve_release(Some("0.8.4-rc.2"), &retained),
            Ok("0.8.4-rc.2")
        );
        assert_eq!(
            resolve_release(Some("9.9.9"), &retained),
            Ok(metrics::UNKNOWN_RELEASE)
        );
        // Many well-formed but unapproved versions all collapse to one label.
        for minor in 0..50 {
            let claimed = format!("7.7.{minor}");
            assert_eq!(
                resolve_release(Some(&claimed), &retained),
                Ok(metrics::UNKNOWN_RELEASE),
                "{claimed}"
            );
        }
        // A claim outside the release grammar is rejected, not guessed.
        for malformed in ["", "1.0", "v1.0.0", "1.0.0-rc.01", "1.0.0+build", "1.0.0\n"] {
            assert_eq!(
                resolve_release(Some(malformed), &retained),
                Err(()),
                "{malformed:?}"
            );
        }
        let oversized = format!("1.0.0-rc.{}", "1".repeat(80));
        assert_eq!(resolve_release(Some(&oversized), &retained), Err(()));
    }

    /// An approved older browser release keeps its own label through a newer
    /// backend: the tab is attributed to the bundle it reported, not to the
    /// relay that received it.
    #[test]
    fn retained_older_release_is_recorded_under_its_own_label() {
        let retained = vec!["0.9.0".to_string()];
        let report: RumReport = serde_json::from_str(
            r#"{"version":1,"release":"0.9.0","events":[{"type":"vital","metric":"lcp","value":1200.0}]}"#,
        )
        .expect("old tab report");
        let response = handle_report(report, true, &retained);
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let releases = metrics::recorded_vital_releases("lcp");
        assert!(releases.contains("0.9.0"), "{releases:?}");
    }

    /// A report without a release is `unknown`: the relay never attributes an
    /// anonymous tab to the backend build.
    #[test]
    fn missing_release_records_unknown() {
        let report: RumReport = serde_json::from_str(
            r#"{"version":1,"events":[{"type":"vital","metric":"fcp","value":100.0}]}"#,
        )
        .expect("anonymous report");
        assert_eq!(
            handle_report(report, true, &[]).status(),
            StatusCode::ACCEPTED
        );
        assert_eq!(
            metrics::recorded_vital_releases("fcp"),
            std::collections::BTreeSet::from([metrics::UNKNOWN_RELEASE.to_string()])
        );
    }

    /// Many arbitrary well-formed versions cannot grow label cardinality: each
    /// unapproved claim lands on the single `unknown` label.
    #[test]
    fn unapproved_releases_collapse_to_one_label() {
        for minor in 0..5 {
            let body = format!(
                r#"{{"version":1,"release":"8.8.{minor}","events":[{{"type":"vital","metric":"ttfb","value":100.0}}]}}"#
            );
            let report: RumReport = serde_json::from_str(&body).expect("unapproved release");
            assert_eq!(
                handle_report(report, true, &[]).status(),
                StatusCode::ACCEPTED
            );
        }
        assert_eq!(
            metrics::recorded_vital_releases("ttfb"),
            std::collections::BTreeSet::from([metrics::UNKNOWN_RELEASE.to_string()])
        );
    }

    /// A claim outside the release grammar rejects the report before any event
    /// is recorded: a broken identity is not downgraded to `unknown`.
    #[test]
    fn malformed_release_rejects_the_report_without_recording() {
        let report: RumReport = serde_json::from_str(
            r#"{"version":1,"release":"not-a-release","events":[{"type":"vital","metric":"cls","value":0.05}]}"#,
        )
        .expect("the payload parses; the relay applies the release grammar");
        assert_eq!(
            handle_report(report, true, &[]).status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(metrics::recorded_vital_releases("cls").is_empty());
    }

    /// A browser that never got a response reports `status` 0 and is counted as
    /// a network failure; real server classes stay 4xx/5xx, and a success or
    /// redirect records nothing.
    #[test]
    fn api_failure_records_network_and_server_classes() {
        let report: RumReport = serde_json::from_str(
            r#"{"version":1,"release":"0.9.0","events":[{"type":"api_failure","route":"/api/v1/connections/sessions","status":0},{"type":"api_failure","route":"/api/v1/connections/sessions","status":503},{"type":"api_failure","route":"/api/v1/connections/sessions","status":404},{"type":"api_failure","route":"/api/v1/connections/sessions","status":200}]}"#,
        )
        .expect("api failure report");
        let response = handle_report(report, true, &["0.9.0".to_string()]);
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(
            metrics::recorded_api_failure_classes("connections"),
            std::collections::BTreeSet::from([
                "4xx".to_string(),
                "5xx".to_string(),
                "network".to_string(),
            ])
        );
    }

    #[test]
    fn limiter_refills_and_rejects_a_burst() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(start);
        for _ in 0..BUCKET_CAPACITY as usize {
            assert!(bucket.try_acquire(start));
        }
        assert!(!bucket.try_acquire(start));
        assert!(bucket.try_acquire(start + std::time::Duration::from_millis(40)));
    }

    /// The standalone defaults keep the relay available and keep the browser's
    /// own opt-in. A Compose preset sets both fields from one variable; the
    /// payload keeps `snake_case` because the browser reads the field names.
    #[test]
    fn config_payload_reports_the_operator_switches() {
        let standalone: config::ObservabilityConfig =
            serde_json::from_str("{}").expect("observability defaults");
        assert!(standalone.browser_telemetry_enabled);
        assert!(!standalone.browser_telemetry_default_enabled);
        assert_eq!(
            serde_json::to_string(&rum_config(&standalone)).expect("serialize config"),
            r#"{"enabled":true,"default_enabled":false}"#
        );

        let preset: config::ObservabilityConfig = serde_json::from_str(
            r#"{"browser_telemetry_enabled":true,"browser_telemetry_default_enabled":true}"#,
        )
        .expect("preset observability settings");
        assert_eq!(
            serde_json::to_string(&rum_config(&preset)).expect("serialize config"),
            r#"{"enabled":true,"default_enabled":true}"#
        );

        let disabled: config::ObservabilityConfig =
            serde_json::from_str(r#"{"browser_telemetry_enabled":false}"#)
                .expect("disabled observability settings");
        assert_eq!(
            serde_json::to_string(&rum_config(&disabled)).expect("serialize config"),
            r#"{"enabled":false,"default_enabled":false}"#
        );
    }

    /// Only the closed boundary vocabulary may reach a log record; an absent or
    /// unapproved claim is dropped rather than echoed.
    #[test]
    fn boundary_is_a_closed_log_vocabulary() {
        for approved in JS_ERROR_BOUNDARIES {
            assert_eq!(bounded_boundary(Some(approved)), Some(approved));
        }
        for rejected in [None, Some(""), Some("modal"), Some("app "), Some("App")] {
            assert_eq!(bounded_boundary(rejected), None, "{rejected:?}");
        }
    }

    /// `exception` is the default failure kind; `module_load` is the other
    /// closed value. An arbitrary claim never survives.
    #[test]
    fn fault_is_closed_and_defaults_to_exception() {
        assert_eq!(bounded_fault(None), JS_ERROR_FAULT_EXCEPTION);
        assert_eq!(bounded_fault(Some("module_load")), "module_load");
        assert_eq!(bounded_fault(Some("exception")), JS_ERROR_FAULT_EXCEPTION);
        for rejected in ["", "segfault", "Module_Load", "module-load", "module_load "] {
            assert_eq!(
                bounded_fault(Some(rejected)),
                JS_ERROR_FAULT_EXCEPTION,
                "{rejected:?}"
            );
        }
    }

    fn webhooks_error_report() -> RumReport {
        serde_json::from_str(
            r#"{"version":1,"events":[{"type":"js_error","source":"api","route":"/api/v1/webhooks","stack":"at /assets/app.js:1:2"}]}"#,
        )
        .expect("report scoped to an otherwise unused route")
    }

    /// Captured process logs for one call. The relay logs through `tracing`
    /// macros, so a thread-local JSON subscriber sees exactly what the process
    /// would write.
    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    struct CapturedWriter(CapturedLogs);

    impl std::io::Write for CapturedWriter {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0
                .0
                .lock()
                .expect("relay log buffer")
                .extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Run `body` under a thread-local JSON tracing subscriber and return its
    /// result together with everything the relay logged meanwhile.
    fn with_captured_logs<T>(body: impl FnOnce() -> T) -> (T, String) {
        use tracing_subscriber::layer::SubscriberExt;

        let captured = CapturedLogs::default();
        let writer = {
            let captured = captured.clone();
            move || CapturedWriter(captured.clone())
        };
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_ansi(false)
                .with_writer(writer),
        );
        let outcome = tracing::subscriber::with_default(subscriber, body);
        let logged = String::from_utf8(captured.0.lock().expect("relay log buffer").clone())
            .expect("relay logs are UTF-8");
        (outcome, logged)
    }

    /// Decoded payloads of the `web_rum.js_error` records in a captured log.
    fn js_error_payloads(log: &str) -> Vec<serde_json::Value> {
        log.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|record| record["fields"]["event"].as_str() == Some("web_rum.js_error"))
            .filter_map(|record| record["fields"]["payload"].as_str().map(str::to_string))
            .filter_map(|payload| serde_json::from_str(&payload).ok())
            .collect()
    }

    /// A JS failure with no parsable frame — a stackless route or module
    /// failure — is accepted and counted, so it must also reach the structured
    /// log. Otherwise the metric records the failure and the log an operator
    /// reads stays silent.
    #[test]
    fn stackless_js_error_is_logged_with_bounded_attribution() {
        let (response, log) = with_captured_logs(|| {
            handle_report(
                serde_json::from_str(
                    r#"{"version":1,"events":[{"type":"js_error","source":"uncaught","route":"/inventory/hosts"}]}"#,
                )
                .expect("stackless js error report"),
                true,
                &[],
            )
        });
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let payload = js_error_payloads(&log)
            .into_iter()
            .find(|payload| payload["context"]["route"] == "inventory")
            .unwrap_or_else(|| panic!("no stackless js_error record in: {log}"));
        assert_eq!(payload["context"]["source"], "uncaught");
        assert_eq!(payload["context"]["release"], metrics::UNKNOWN_RELEASE);
        assert_eq!(payload["context"]["fault"], "exception");
        assert_eq!(payload["context"]["stack"], "absent");
        assert!(
            payload.get("error_stack").is_none(),
            "a stackless event must not invent a stack: {payload}"
        );
        for identity in [
            "request_id",
            "correlation_id",
            "user_id",
            "session_id",
            "client_ip",
        ] {
            assert!(
                payload.get(identity).is_none(),
                "the anonymous js_error record carries request identity {identity}: {payload}"
            );
        }
    }

    #[test]
    fn shaped_but_unverified_frame_names_are_not_logged() {
        let (response, log) = with_captured_logs(|| {
            handle_report(
                serde_json::from_str(
                    r#"{"version":1,"events":[{"type":"js_error","source":"react","route":"/administration/users","stack":"Error: boom\n    at handleClick (https://app.example/assets/index-abc.js:10:20?marker=1#frag)\n    at /assets/192.0.2.77.js:1:2\n    at /assets/00000000-0000-4000-8000-000000000042.js:3:4"}]}"#,
                )
                .expect("stacked js error report"),
                true,
                &[],
            )
        });
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let payload = js_error_payloads(&log)
            .into_iter()
            .find(|payload| payload["context"]["route"] == "administration")
            .unwrap_or_else(|| panic!("no stacked js_error record in: {log}"));
        assert_eq!(payload["context"]["stack"], "present");
        assert_eq!(payload["context"]["source"], "react");
        assert!(
            payload.get("error_stack").is_none(),
            "unverified stack reached the log"
        );
        for rejected in [
            "marker=1",
            "handleClick",
            "index-abc",
            "192.0.2.77",
            "8000-000000000042",
        ] {
            assert!(
                !log.contains(rejected),
                "unverified frame data reached the log"
            );
        }
    }

    /// The new `boundary` and `fault` fields are log-only closed vocabularies:
    /// an approved value is written, an arbitrary one never reaches the record.
    #[test]
    fn js_error_log_keeps_only_approved_boundary_and_fault() {
        let (response, log) = with_captured_logs(|| {
            handle_report(
                serde_json::from_str(
                    r#"{"version":1,"events":[
                        {"type":"js_error","source":"react","route":"/user-settings","boundary":"workspace","fault":"module_load"},
                        {"type":"js_error","source":"uncaught","route":"/audit-logs","boundary":"customer-name-42","fault":"segfault"}
                    ]}"#,
                )
                .expect("attribution report"),
                true,
                &[],
            )
        });
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let payloads = js_error_payloads(&log);
        let approved = payloads
            .iter()
            .find(|payload| payload["context"]["route"] == "user-settings")
            .unwrap_or_else(|| panic!("no user-settings record in: {log}"));
        assert_eq!(approved["context"]["boundary"], "workspace");
        assert_eq!(approved["context"]["fault"], "module_load");

        let unapproved = payloads
            .iter()
            .find(|payload| payload["context"]["route"] == "audit-logs")
            .unwrap_or_else(|| panic!("no audit-logs record in: {log}"));
        assert!(
            unapproved["context"].get("boundary").is_none(),
            "an unapproved boundary reached the record: {unapproved}"
        );
        assert_eq!(unapproved["context"]["fault"], "exception");
        assert!(!log.contains("customer-name-42"));
        assert!(!log.contains("segfault"));
    }

    /// A disabled relay and an out-of-vocabulary event export neither a metric
    /// series nor a log record, whatever payload they carry.
    #[test]
    fn disabled_or_invalid_js_error_exports_nothing() {
        let valid = r#"{"version":1,"events":[{"type":"js_error","source":"uncaught","route":"/access-control/users","boundary":"app","fault":"module_load","stack":"at /assets/index.js:1:2"}]}"#;
        let (disabled, disabled_log) = with_captured_logs(|| {
            handle_report(
                serde_json::from_str(valid).expect("disabled report"),
                false,
                &[],
            )
        });
        assert_eq!(disabled.status(), StatusCode::NOT_FOUND);
        assert!(
            disabled_log.is_empty(),
            "a disabled relay wrote a log record: {disabled_log}"
        );
        assert!(metrics::recorded_js_error_sources("access-control").is_empty());

        let invalid = r#"{"version":1,"events":[{"type":"js_error","source":"intruder","route":"/observability/logs","boundary":"app","fault":"module_load","stack":"at /assets/index.js:1:2"}]}"#;
        let (response, log) = with_captured_logs(|| {
            handle_report(
                serde_json::from_str(invalid).expect("invalid report"),
                true,
                &[],
            )
        });
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(
            log.is_empty(),
            "an out-of-vocabulary event wrote a log record: {log}"
        );
        assert!(metrics::recorded_js_error_sources("observability").is_empty());
    }

    /// A disabled deployment answers, and its event reaches neither a metric nor
    /// a log; the same report through an enabled relay proves the series is what
    /// the disabled call did not create.
    #[test]
    fn disabled_relay_answers_but_records_nothing() {
        assert!(
            metrics::recorded_js_error_sources("webhooks").is_empty(),
            "the route is unused by every other test"
        );

        let disabled = handle_report(webhooks_error_report(), false, &[]);
        assert_eq!(disabled.status(), StatusCode::NOT_FOUND);
        assert!(
            metrics::recorded_js_error_sources("webhooks").is_empty(),
            "a disabled relay must not touch a recorder"
        );

        let enabled = handle_report(webhooks_error_report(), true, &[]);
        assert_eq!(enabled.status(), StatusCode::ACCEPTED);
        assert_eq!(
            metrics::recorded_js_error_sources("webhooks"),
            std::collections::BTreeSet::from(["api".to_string()])
        );
    }
}
