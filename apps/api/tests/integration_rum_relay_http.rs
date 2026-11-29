//! HTTP intake and metrics through the production router and DB-backed AppState.
//!
//! The destructive shared fixture requires dedicated loopback endpoints. Reports
//! exercise release-label bounds and structural frame sanitization. The server
//! does not authenticate a browser manifest: a forged well-formed asset path
//! remains a bounded token, not proof that it belongs to the claimed release.

mod common;

use std::io::Write;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use reqwest::Client;
use serde_json::{Value, json};
use tracing_subscriber::layer::SubscriberExt;

/// Browser build the operator still retains beside the running backend.
const RETAINED_BROWSER_RELEASE: &str = "0.4.0";
const UNKNOWN_RELEASE: &str = "unknown";
const REPORT_PATH: &str = "/api/v1/rum/report";
const METRICS_TOKEN: &str = "pip229-rum-metrics-token";

/// Services the destructive fixture is allowed to touch. The shared fixture
/// truncates runtime tables, so the endpoints must be named explicitly and must
/// be the task-owned loopback pair; nothing here may fall back to a shared or
/// default database.
const DATABASE_URL_ENV: &str = "PIPING_DATABASE__URL";
const REDIS_URL_ENV: &str = "PIPING_REDIS__URL";
const LOOPBACK_HOST: &str = "127.0.0.1";
const TASK_DATABASE_PATH: &str = "/pip229_rum_http_test";

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Why an endpoint was refused. It deliberately carries only the variable name
/// and the rule: a connection URL holds generated credentials, so a diagnostic
/// must never echo the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndpointRejection {
    Missing(&'static str),
    Unparsable(&'static str),
    WrongScheme(&'static str),
    NotLiteralLoopback(&'static str),
    MissingPort(&'static str),
    ZeroPort(&'static str),
    HasQuery(&'static str),
    HasFragment(&'static str),
    WrongDatabase(&'static str),
    RedisDatabaseNotZero(&'static str),
}

impl std::fmt::Display for EndpointRejection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(variable) => write!(
                formatter,
                "{variable} must be set explicitly for the task-owned fixture"
            ),
            Self::Unparsable(variable) => {
                write!(formatter, "{variable} is not an absolute URL")
            }
            Self::WrongScheme(variable) => {
                write!(formatter, "{variable} uses an unsupported scheme")
            }
            Self::NotLiteralLoopback(variable) => write!(
                formatter,
                "{variable} must use the literal loopback host {LOOPBACK_HOST}"
            ),
            Self::MissingPort(variable) => {
                write!(formatter, "{variable} must carry an explicit port")
            }
            Self::ZeroPort(variable) => write!(formatter, "{variable} must not use port 0"),
            Self::HasQuery(variable) => {
                write!(formatter, "{variable} must not carry a query string")
            }
            Self::HasFragment(variable) => {
                write!(formatter, "{variable} must not carry a fragment")
            }
            Self::WrongDatabase(variable) => write!(
                formatter,
                "{variable} must name the dedicated database {TASK_DATABASE_PATH}"
            ),
            Self::RedisDatabaseNotZero(variable) => {
                write!(formatter, "{variable} must select logical database 0")
            }
        }
    }
}

impl std::error::Error for EndpointRejection {}

/// Shared shape of the two service URLs: literal loopback, explicit non-zero
/// port, no query and no fragment.
fn parse_guarded_endpoint(
    raw: &str,
    variable: &'static str,
    schemes: &[&str],
) -> Result<url::Url, EndpointRejection> {
    if raw.trim().is_empty() {
        return Err(EndpointRejection::Missing(variable));
    }
    let url = url::Url::parse(raw).map_err(|_| EndpointRejection::Unparsable(variable))?;
    if !schemes.contains(&url.scheme()) {
        return Err(EndpointRejection::WrongScheme(variable));
    }
    if url.host_str() != Some(LOOPBACK_HOST) {
        return Err(EndpointRejection::NotLiteralLoopback(variable));
    }
    match url.port() {
        None => return Err(EndpointRejection::MissingPort(variable)),
        Some(0) => return Err(EndpointRejection::ZeroPort(variable)),
        Some(_) => {}
    }
    if url.query().is_some() {
        return Err(EndpointRejection::HasQuery(variable));
    }
    if url.fragment().is_some() {
        return Err(EndpointRejection::HasFragment(variable));
    }
    Ok(url)
}

fn validate_database_url(raw: &str) -> Result<(), EndpointRejection> {
    let url = parse_guarded_endpoint(raw, DATABASE_URL_ENV, &["postgres", "postgresql"])?;
    if url.path() != TASK_DATABASE_PATH {
        return Err(EndpointRejection::WrongDatabase(DATABASE_URL_ENV));
    }
    Ok(())
}

fn validate_redis_url(raw: &str) -> Result<(), EndpointRejection> {
    let url = parse_guarded_endpoint(raw, REDIS_URL_ENV, &["redis"])?;
    // An empty path, `/` and `/0` all select logical database 0.
    if !matches!(url.path(), "" | "/" | "/0") {
        return Err(EndpointRejection::RedisDatabaseNotZero(REDIS_URL_ENV));
    }
    Ok(())
}

/// Endpoints the destructive fixture may use. No `Debug`: the values carry
/// generated credentials.
struct GuardedEndpoints {
    database_url: String,
    redis_url: String,
}

/// Read and validate the explicit environment before the shared fixture
/// truncates anything. A missing, hostname, query-bearing or default-database
/// URL fails here, so the generic `piping_selfhost` target cannot be reached by
/// running this test with an inherited environment.
fn guarded_endpoints() -> Result<GuardedEndpoints, EndpointRejection> {
    let database_url = std::env::var(DATABASE_URL_ENV)
        .map_err(|_| EndpointRejection::Missing(DATABASE_URL_ENV))?;
    let redis_url =
        std::env::var(REDIS_URL_ENV).map_err(|_| EndpointRejection::Missing(REDIS_URL_ENV))?;
    validate_database_url(&database_url)?;
    validate_redis_url(&redis_url)?;
    Ok(GuardedEndpoints {
        database_url,
        redis_url,
    })
}

struct RelayFixture {
    client: Client,
    base: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for RelayFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl RelayFixture {
    async fn start() -> TestResult<Self> {
        // Fail closed before `build_test_app_state_with` truncates runtime
        // tables in whatever database the environment names.
        let endpoints = guarded_endpoints()?;
        let state = common::build_test_app_state_with(move |settings| {
            // The helper fills these fields from the environment only when they
            // are empty; pin the already-validated pair so this destructive
            // fixture cannot reach an inherited shared default instead.
            settings.database.url = endpoints.database_url;
            settings.redis.url = endpoints.redis_url;
            settings.monitoring.metrics_token = Some(METRICS_TOKEN.to_string());
            settings.observability.browser_telemetry_enabled = true;
            settings.observability.browser_telemetry_retained_releases =
                vec![RETAINED_BROWSER_RELEASE.to_string()];
            settings.observability.otel_enabled = false;
            settings.observability.otel_exporter_otlp_endpoint = String::new();
        })
        .await?;
        let app = piping_backend::app::build_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("telemetry HTTP fixture");
        });
        Ok(Self {
            client: Client::new(),
            base,
            server,
        })
    }

    /// Post one raw report body; the relay's own body limit and extractors apply.
    async fn report_raw(&self, body: String) -> TestResult<(StatusCode, String)> {
        let response = self
            .client
            .post(format!("{}{}", self.base, REPORT_PATH))
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await?;
        let status = response.status();
        let text = response.text().await?;
        assert!(
            text.len() < 1_024,
            "the relay must not answer with an unbounded body: {text}"
        );
        Ok((status, text))
    }

    async fn report(&self, body: Value) -> TestResult<StatusCode> {
        Ok(self.report_raw(body.to_string()).await?.0)
    }

    /// Scrape the authenticated metrics endpoint exactly as the collector does.
    async fn metrics(&self) -> TestResult<String> {
        let response = self
            .client
            .get(format!("{}/metrics", self.base))
            .header("x-piping-monitoring-token", METRICS_TOKEN)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "monitoring scrape");
        let text = response.text().await?;
        assert!(
            text.contains("piping_web_reports_total"),
            "the scrape must carry the relay families"
        );
        Ok(text)
    }
}

fn vital(metric: &str, value: f64) -> Value {
    json!({"type": "vital", "metric": metric, "value": value})
}

/// Value of the sample whose family and label pairs match exactly, whatever the
/// label order the exporter chose.
fn sample(scrape: &str, family: &str, labels: &[(&str, &str)]) -> Option<f64> {
    scrape.lines().find_map(|line| {
        let (series, value) = line.rsplit_once(' ')?;
        let (name, rest) = series.split_once('{')?;
        if name != family {
            return None;
        }
        let rest = rest.strip_suffix('}')?;
        let mut matched = 0;
        for pair in rest.split(',') {
            let (key, raw) = pair.split_once('=')?;
            let raw = raw.trim_matches('"');
            if labels
                .iter()
                .any(|(want_key, want)| *want_key == key && *want == raw)
            {
                matched += 1;
            } else {
                return None;
            }
        }
        (matched == labels.len())
            .then(|| value.parse::<f64>().ok())
            .flatten()
    })
}

/// Every `release="..."` value in the scrape, bounded by construction.
fn release_labels(scrape: &str) -> std::collections::BTreeSet<String> {
    scrape
        .split("release=\"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .map(str::to_string)
        .collect()
}

#[derive(Clone)]
struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The guard is the only thing between this destructive fixture and a shared
/// database, so its rules are pinned without any service.
#[test]
fn guard_accepts_only_the_task_owned_loopback_pair() {
    assert!(
        validate_database_url(
            "postgres://pipeline:placeholder@127.0.0.1:55433/pip229_rum_http_test"
        )
        .is_ok()
    );
    assert!(
        validate_database_url(
            "postgresql://pipeline:placeholder@127.0.0.1:55433/pip229_rum_http_test"
        )
        .is_ok()
    );
    assert!(validate_redis_url("redis://:placeholder@127.0.0.1:56380/0").is_ok());
    assert!(validate_redis_url("redis://127.0.0.1:56380").is_ok());
}

#[test]
fn guard_rejects_hostnames_ports_paths_and_extra_parts() {
    let rejected_databases = [
        "",
        "not a url",
        "mysql://pipeline:placeholder@127.0.0.1:55433/pip229_rum_http_test",
        "postgres://pipeline:placeholder@localhost:55433/pip229_rum_http_test",
        "postgres://pipeline:placeholder@db.internal:55433/pip229_rum_http_test",
        "postgres://pipeline:placeholder@127.0.0.1/pip229_rum_http_test",
        "postgres://pipeline:placeholder@127.0.0.1:0/pip229_rum_http_test",
        "postgres://pipeline:placeholder@127.0.0.1:55433/piping_selfhost",
        "postgres://pipeline:placeholder@127.0.0.1:55433/",
        "postgres://pipeline:placeholder@127.0.0.1:55433/pip229_rum_http_test?sslmode=disable",
        "postgres://pipeline:placeholder@127.0.0.1:55433/pip229_rum_http_test#fragment",
    ];
    for (index, candidate) in rejected_databases.iter().enumerate() {
        assert!(
            validate_database_url(candidate).is_err(),
            "database case {index} must be refused"
        );
    }

    let rejected_redis = [
        "",
        "redis://localhost:56380/0",
        "redis://127.0.0.1/0",
        "redis://127.0.0.1:0/0",
        "redis://127.0.0.1:56380/1",
        "redis://127.0.0.1:56380/0?timeout=1",
        "redis://127.0.0.1:56380/0#fragment",
    ];
    for (index, candidate) in rejected_redis.iter().enumerate() {
        assert!(
            validate_redis_url(candidate).is_err(),
            "redis case {index} must be refused"
        );
    }
}

/// Real HTTP intake over the real application state: release labels stay closed
/// and hostile stack frames leave the process bounded.
#[tokio::test]
#[ignore = "requires the explicitly isolated PostgreSQL/Redis test stack"]
async fn relay_http_intake_keeps_release_labels_closed_and_drops_unverified_frames() -> TestResult {
    let http = RelayFixture::start().await?;
    let current_release = piping_inventory_domain::PRODUCT_VERSION;

    // An approved older browser build keeps its own label through this backend.
    let old_tab = json!({
        "version": 1,
        "release": RETAINED_BROWSER_RELEASE,
        "events": [
            vital("lcp", 1_200.0),
            {"type": "product_event", "event": "app_opened"}
        ]
    });
    assert_eq!(http.report(old_tab).await?, StatusCode::ACCEPTED);

    // A report without a claim, and one with an explicit null, are both unknown.
    assert_eq!(
        http.report(json!({"version": 1, "events": [vital("fcp", 900.0)]}))
            .await?,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        http.report(json!({"version": 1, "release": null, "events": [vital("ttfb", 300.0)]}))
            .await?,
        StatusCode::ACCEPTED
    );

    // The running backend release is accepted when the browser actually claims it.
    assert_eq!(
        http.report(json!({
            "version": 1,
            "release": current_release,
            "events": [vital("inp", 150.0)]
        }))
        .await?,
        StatusCode::ACCEPTED
    );

    // A claim outside the canonical release grammar rejects the whole report
    // before any event reaches a recorder.
    let oversized = format!("1.0.0-rc.{}", "9".repeat(120));
    for malformed in ["1.0", "v1.0.0", "1.0.0-rc.01", oversized.as_str()] {
        assert_eq!(
            http.report(json!({
                "version": 1,
                "release": malformed,
                "events": [vital("cls", 0.05)]
            }))
            .await?,
            StatusCode::UNPROCESSABLE_ENTITY,
            "release {malformed:?} must be rejected"
        );
    }

    // Many canonical but unapproved versions cannot grow the label set.
    for minor in 0..12 {
        let release = format!("7.7.{minor}");
        assert_eq!(
            http.report(json!({
                "version": 1,
                "release": release,
                "events": [vital("lcp", 1_100.0)]
            }))
            .await?,
            StatusCode::ACCEPTED
        );
    }

    // The relay cannot verify asset names against a build manifest.
    let captured = Arc::new(Mutex::new(Vec::new()));
    let writer = {
        let captured = Arc::clone(&captured);
        move || SharedWriter(Arc::clone(&captured))
    };
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_ansi(false)
                .with_writer(writer),
        ),
    )
    .expect("the telemetry fixture installs the process log subscriber");
    let hostile_stack = concat!(
        "Error: marker-message text\n",
        "    at markerFunction (https://user:marker-userinfo@app.example/assets/index-abc.js:10:20?marker-query=1#marker-fragment)\n",
        "    at /src/marker-source.ts:1:2\n",
        "    at /assets/../marker-traversal.js:3:4\n",
        "    at /assets/marker-nested/chunk.js:5:6\n",
        "    at /assets/192.0.2.77.js:1:2\n",
        "    at /assets/00000000-0000-4000-8000-000000000042.js:3:4",
    );
    assert_eq!(
        http.report(json!({
            "version": 1,
            "release": RETAINED_BROWSER_RELEASE,
            "events": [{
                "type": "js_error",
                "source": "uncaught",
                "route": "/api/v1/connections/sessions",
                "stack": hostile_stack
            }]
        }))
        .await?,
        StatusCode::ACCEPTED
    );

    // Network failure, server failure and creation events in one report.
    assert_eq!(
        http.report(json!({
            "version": 1,
            "events": [
                {"type": "api_failure", "route": "/api/v1/connections/sessions", "status": 0},
                {"type": "api_failure", "route": "/api/v1/connections/sessions", "status": 503},
                {"type": "api_failure", "route": "/api/v1/connections/sessions", "status": 404},
                {"type": "api_failure", "route": "/api/v1/connections/sessions", "status": 200},
                {"type": "product_event", "event": "connection_session_created"},
                {"type": "product_event", "event": "playbook_job_created"}
            ]
        }))
        .await?,
        StatusCode::ACCEPTED
    );

    // Payload shape is enforced at the route boundary, not only in unit tests.
    assert_eq!(
        http.report(json!({
            "version": 1,
            "events": [vital("lcp", 1.0)],
            "extra": true
        }))
        .await?,
        StatusCode::UNPROCESSABLE_ENTITY,
        "an unknown top-level field is a data error"
    );
    assert_eq!(
        http.report_raw("x".repeat(16 * 1_024)).await?.0,
        StatusCode::PAYLOAD_TOO_LARGE,
        "the route keeps its own body limit"
    );

    // A stackless failure on a real audit route is exactly the diagnostic the
    // metric alone cannot show: it must still reach the structured log with
    // bounded attribution.
    assert_eq!(
        http.report(json!({
            "version": 1,
            "events": [{
                "type": "js_error",
                "source": "uncaught",
                "route": "/audit-logs?page=2",
                "boundary": "page",
                "fault": "module_load"
            }]
        }))
        .await?,
        StatusCode::ACCEPTED
    );

    // An out-of-vocabulary source and stack export nothing, even though the
    // report itself is accepted and counted as rejected work.
    assert_eq!(
        http.report(json!({
            "version": 1,
            "events": [{
                "type": "js_error",
                "source": "intruder",
                "route": "/audit-logs",
                "boundary": "app",
                "fault": "module_load",
                "stack": "at /assets/forged-marker.js:1:2"
            }]
        }))
        .await?,
        StatusCode::ACCEPTED
    );

    let scrape = http.metrics().await?;

    // Release cardinality: exactly the running release, the retained browser
    // release and `unknown` — nothing a client claimed.
    let approved = std::collections::BTreeSet::from([
        current_release.to_string(),
        RETAINED_BROWSER_RELEASE.to_string(),
        UNKNOWN_RELEASE.to_string(),
    ]);
    assert_eq!(
        release_labels(&scrape),
        approved,
        "the scrape carries a release label outside the approved set"
    );

    // The old tab is attributed to its own build, not to this backend.
    assert!(
        sample(
            &scrape,
            "piping_web_vitals_ms_count",
            &[
                ("release", RETAINED_BROWSER_RELEASE),
                ("metric", "lcp"),
                ("rating", "good"),
            ]
        )
        .is_some_and(|count| count >= 1.0),
        "the retained release must keep its own series"
    );
    // An anonymous report is unknown — never the backend release.
    assert!(
        sample(
            &scrape,
            "piping_web_vitals_ms_count",
            &[
                ("release", UNKNOWN_RELEASE),
                ("metric", "fcp"),
                ("rating", "good"),
            ]
        )
        .is_some_and(|count| count >= 1.0)
    );
    assert!(
        sample(
            &scrape,
            "piping_web_vitals_ms_count",
            &[
                ("release", current_release),
                ("metric", "fcp"),
                ("rating", "good")
            ]
        )
        .is_none(),
        "an anonymous report must not be attributed to the backend release"
    );

    // Rejected claims recorded no event at all.
    assert!(
        !scrape.contains("metric=\"cls\""),
        "a rejected report must not reach the vitals recorder"
    );
    // Unapproved versions never became a series of their own.
    for minor in 0..12 {
        assert!(
            !scrape.contains(&format!("release=\"7.7.{minor}\"")),
            "unapproved release {minor} created a label"
        );
    }

    // Failure classes: network is the status-0 contract, 5xx/4xx are retained,
    // and a reported success records nothing.
    for class in ["network", "5xx", "4xx"] {
        assert!(
            sample(
                &scrape,
                "piping_web_api_failures_total",
                &[
                    ("release", UNKNOWN_RELEASE),
                    ("route", "connections"),
                    ("status_class", class),
                ]
            )
            .is_some_and(|count| count >= 1.0),
            "missing browser API failure class {class}"
        );
    }

    // Creation events use the current vocabulary; the funnel is stage grouping.
    assert!(
        sample(
            &scrape,
            "piping_web_events_total",
            &[
                ("release", UNKNOWN_RELEASE),
                ("event", "connection_session_created"),
                ("funnel", "activation"),
            ]
        )
        .is_some_and(|count| count >= 1.0)
    );
    assert!(
        sample(
            &scrape,
            "piping_web_events_total",
            &[
                ("release", UNKNOWN_RELEASE),
                ("event", "playbook_job_created"),
                ("funnel", "automation"),
            ]
        )
        .is_some_and(|count| count >= 1.0)
    );
    assert!(!scrape.contains("event=\"connection_session_started\""));
    assert!(!scrape.contains("event=\"playbook_run_started\""));

    // Relay outcomes are accounted for on the real route.
    assert!(
        sample(
            &scrape,
            "piping_web_reports_total",
            &[("outcome", "accepted")]
        )
        .is_some_and(|count| count >= 18.0)
    );
    assert!(
        sample(
            &scrape,
            "piping_web_reports_total",
            &[("outcome", "rejected")]
        )
        .is_some_and(|count| count >= 4.0)
    );

    // A stackless failure is still counted, and an out-of-vocabulary source
    // never becomes a series.
    assert!(
        sample(
            &scrape,
            "piping_web_js_errors_total",
            &[
                ("release", UNKNOWN_RELEASE),
                ("route", "audit-logs"),
                ("source", "uncaught"),
            ]
        )
        .is_some_and(|count| count >= 1.0),
        "the stackless audit-logs failure must still be counted"
    );
    assert!(
        !scrape.contains("source=\"intruder\""),
        "an out-of-vocabulary source created a series"
    );

    // The report is counted without copying its stack into either sink.
    assert!(
        !scrape.contains("marker-"),
        "stack content leaked into the scrape"
    );
    let log = String::from_utf8(captured.lock().expect("log buffer").clone())?;
    let payloads: Vec<Value> = log
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| record["fields"]["event"].as_str() == Some("web_rum.js_error"))
        .filter_map(|record| record["fields"]["payload"].as_str().map(str::to_string))
        .filter_map(|payload| serde_json::from_str(&payload).ok())
        .collect();
    let stacked = payloads
        .iter()
        .find(|payload| payload["context"]["route"] == "connections")
        .ok_or_else(|| format!("no stacked js_error record in: {log}"))?;
    assert!(stacked.get("error_stack").is_none());
    assert_eq!(
        stacked["context"]["release"], RETAINED_BROWSER_RELEASE,
        "the log record names the browser build, not the backend release"
    );
    assert_eq!(stacked["context"]["stack"], "present");
    let stackless = payloads
        .iter()
        .find(|payload| payload["context"]["route"] == "audit-logs")
        .ok_or_else(|| format!("no stackless js_error record in: {log}"))?;
    assert_eq!(stackless["context"]["source"], "uncaught");
    assert_eq!(stackless["context"]["boundary"], "page");
    assert_eq!(stackless["context"]["fault"], "module_load");
    assert_eq!(stackless["context"]["stack"], "absent");
    assert!(
        stackless.get("error_stack").is_none(),
        "a stackless failure must not invent a stack: {stackless}"
    );
    assert!(
        !log.contains("marker-"),
        "a frame fragment, function name or message reached the log record"
    );
    for value in ["index-abc", "192.0.2.77", "8000-000000000042"] {
        assert!(
            !log.contains(value),
            "unverified frame data reached the log"
        );
    }
    assert!(
        !log.contains("intruder") && !log.contains("forged-marker.js"),
        "an out-of-vocabulary event exported its payload: {log}"
    );

    Ok(())
}
