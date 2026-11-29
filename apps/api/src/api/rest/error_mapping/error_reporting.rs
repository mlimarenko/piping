use std::{
    env,
    ffi::OsStr,
    net::SocketAddr,
    sync::{Arc, OnceLock},
    time::Duration,
};

use governor::{DefaultDirectRateLimiter, Quota, RateLimiter};
use hickory_resolver::TokioResolver;
use piping_inventory_domain::{errors::AppError, observability::current_trace_and_span_ids};
use reqwest::{
    Client,
    dns::{Addrs, Name, Resolve, Resolving},
    header::HeaderValue,
};
use sentry_types::{
    Dsn,
    protocol::v7::{Envelope, Event, Exception},
};
use tokio::sync::mpsc;

const ENABLED: &str = "PIPING_ERROR_REPORTING_ENABLED";
const DSN: &str = "PIPING_ERROR_REPORTING_DSN";
const REVISION: Option<&str> = option_env!("PIPING_GIT_REVISION");
const SERVICE: &str = "piping-backend";
const TIMEOUT: Duration = Duration::from_secs(2);
const CAPACITY: usize = 16;
static REPORTER: OnceLock<Option<Reporter>> = OnceLock::new();

struct Reporter {
    queue: mpsc::Sender<Option<String>>,
    limit: DefaultDirectRateLimiter,
}

/// Where an accepted DSN delivers and how much event context it may carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Visibility {
    /// The PIP-759 in-cluster `.svc` receiver, which keeps the trace tag.
    Private,
    /// An external HTTPS GlitchTip/Sentry endpoint, which gets no trace context.
    External,
}

struct Destination {
    url: reqwest::Url,
    auth: HeaderValue,
    visibility: Visibility,
}

impl Reporter {
    fn from_env() -> Option<Self> {
        let enabled = env::var_os(ENABLED);
        let dsn = env::var_os(DSN);
        let destination = destination_for(REVISION, enabled.as_deref(), dsn.as_deref())?;
        let revision = REVISION?;
        let client = client()?;
        Some(Self::new(revision, destination, client))
    }

    fn new(revision: &'static str, destination: Destination, client: Client) -> Self {
        let (queue, mut receive) = mpsc::channel(CAPACITY);
        tokio::spawn(async move {
            while let Some(trace_id) = receive.recv().await {
                send_one(&client, &destination, revision, trace_id).await;
            }
        });
        Self {
            queue,
            limit: RateLimiter::direct(
                Quota::with_period(Duration::from_secs(6)).expect("nonzero"),
            ),
        }
    }

    fn report(&self, error: &AppError) {
        if !matches!(error, AppError::Internal(_)) || self.limit.check().is_err() {
            return;
        }
        // A full or closed queue drops the event rather than delaying a product response.
        let _ = self.queue.try_send(current_trace_and_span_ids().0);
    }
}

struct SystemDns(Arc<TokioResolver>);

impl Resolve for SystemDns {
    fn resolve(&self, name: Name) -> Resolving {
        let resolver = Arc::clone(&self.0);
        Box::pin(async move {
            let addresses = resolver.lookup_ip(name.as_str()).await?;
            let addresses: Addrs = Box::new(
                addresses
                    .iter()
                    .map(|ip| SocketAddr::new(ip, 0))
                    .collect::<Vec<_>>()
                    .into_iter(),
            );
            Ok(addresses)
        })
    }
}

fn client() -> Option<Client> {
    let resolver = TokioResolver::builder_tokio().ok()?.build().ok()?;
    Client::builder()
        .dns_resolver(Arc::new(SystemDns(Arc::new(resolver))))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connection_verbose(false)
        .timeout(TIMEOUT)
        .build()
        .ok()
}

fn event(destination: &Destination, revision: &str, trace_id: Option<String>) -> Event<'static> {
    let mut event = Event {
        platform: "rust".into(),
        release: Some(revision.to_owned().into()),
        ..Event::default()
    };
    if destination.visibility == Visibility::Private {
        event.environment = Some("dev".into());
        if let Some(trace_id) = trace_id {
            event.tags.insert("trace_id".into(), trace_id);
        }
    }
    event.tags.insert("service".into(), SERVICE.into());
    event.exception.values.push(Exception {
        ty: "PipingInternalError".into(),
        value: Some("Internal application error".into()),
        ..Exception::default()
    });
    event
}

fn envelope(
    destination: &Destination,
    revision: &str,
    trace_id: Option<String>,
) -> Option<Vec<u8>> {
    let mut envelope = Envelope::new();
    envelope.add_item(event(destination, revision, trace_id));
    let mut body = Vec::new();
    envelope.to_writer(&mut body).ok()?;
    Some(body)
}

async fn send_one(
    client: &Client,
    destination: &Destination,
    revision: &str,
    trace_id: Option<String>,
) {
    let Some(body) = envelope(destination, revision, trace_id) else {
        return;
    };
    // Delivery is best effort: neither errors nor receiver bodies enter application logs.
    let _ = client
        .post(destination.url.clone())
        .header("x-sentry-auth", destination.auth.clone())
        .header("content-type", "application/x-sentry-envelope")
        .body(body)
        .send()
        .await;
}

pub(crate) fn report_internal(error: &AppError) {
    if matches!(error, AppError::Internal(_))
        && tokio::runtime::Handle::try_current().is_ok()
        && let Some(reporter) = REPORTER.get_or_init(Reporter::from_env)
    {
        reporter.report(error);
    }
}

fn destination_for(
    revision: Option<&str>,
    enabled: Option<&OsStr>,
    dsn: Option<&OsStr>,
) -> Option<Destination> {
    let revision = revision?;
    if !reporting_enabled(enabled) {
        return None;
    }
    parse_destination(dsn?.to_str()?, revision)
}

/// An absent switch keeps the current opt-in default; only the literal `true`
/// re-enables a configured DSN.
fn reporting_enabled(raw: Option<&OsStr>) -> bool {
    match raw {
        None => true,
        Some(value) => value == OsStr::new("true"),
    }
}

fn parse_destination(raw: &str, revision: &str) -> Option<Destination> {
    if !valid_revision(revision) {
        return None;
    }
    if raw.starts_with("http://") {
        private_destination(raw)
    } else {
        https_destination(raw)
    }
}

/// The exact PIP-759 in-cluster grammar: `http://key@a.b.svc:port/project`.
fn private_destination(raw: &str) -> Option<Destination> {
    let (authority, project) = raw.strip_prefix("http://")?.split_once('/')?;
    if !valid_project(project) {
        return None;
    }
    let (key, host_port) = authority.split_once('@')?;
    if !valid_key(key) {
        return None;
    }
    let (host, port) = host_port.split_once(':')?;
    if !valid_private_host(host) || !valid_port(port) {
        return None;
    }
    let dsn: Dsn = raw.parse().ok()?;
    destination(dsn, key, Visibility::Private)
}

/// A public GlitchTip/Sentry DSN over verified TLS:
/// `https://key@host[:port][/base/path]/project`.
fn https_destination(raw: &str) -> Option<Destination> {
    let (authority, path) = raw.strip_prefix("https://")?.split_once('/')?;
    let (key, host_port) = authority.split_once('@')?;
    if !valid_key(key) {
        return None;
    }
    let (host, port) = match host_port.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (host_port, None),
    };
    if !valid_public_host(host) || port.is_some_and(|port| !valid_port(port)) {
        return None;
    }
    let project = valid_https_path(path)?;
    let dsn: Dsn = raw.parse().ok()?;
    // Reject any parser disagreement rather than send to a normalized path.
    if dsn.project_id().value() != project {
        return None;
    }
    let target = destination(dsn, key, Visibility::External)?;
    target
        .url
        .domain()
        .is_some_and(|domain| domain.eq_ignore_ascii_case(host))
        .then_some(target)
}

fn destination(dsn: Dsn, key: &str, visibility: Visibility) -> Option<Destination> {
    let mut auth =
        HeaderValue::from_str(&format!("Sentry sentry_version=7, sentry_key={key}")).ok()?;
    auth.set_sensitive(true);
    Some(Destination {
        url: dsn.envelope_api_url(),
        auth,
        visibility,
    })
}

fn valid_revision(revision: &str) -> bool {
    revision.len() == 40
        && revision
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn valid_project(project: &str) -> bool {
    !project.is_empty()
        && project.bytes().all(|b| b.is_ascii_digit())
        && project.parse::<u64>().is_ok_and(|id| id > 0)
}

fn valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|port| port > 0)
}

fn valid_private_host(host: &str) -> bool {
    let labels: Vec<_> = host.split('.').collect();
    labels.len() == 3
        && labels[2] == "svc"
        && !host.bytes().any(|b| b.is_ascii_uppercase())
        && labels.iter().all(|label| valid_dns_label(label))
}

fn valid_dns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && label.as_bytes()[0].is_ascii_alphanumeric()
        && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn valid_public_host(host: &str) -> bool {
    let labels: Vec<_> = host.split('.').collect();
    labels.iter().all(|label| valid_dns_label(label))
        && labels
            .last()
            .is_some_and(|last| last.bytes().any(|b| b.is_ascii_alphabetic()))
}

fn valid_https_path(path: &str) -> Option<&str> {
    let segments: Vec<_> = path.split('/').collect();
    if !segments.iter().all(|segment| valid_path_segment(segment)) {
        return None;
    }
    let project = *segments.last()?;
    valid_project(project).then_some(project)
}

/// Unreserved ASCII only. This rejects traversal segments and any
/// percent-encoded separator before `Url` can normalize them.
fn valid_path_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Bytes, extract::State, http::HeaderMap, routing::post};
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;
    use std::{
        ffi::OsStr,
        io::{self, Write},
        sync::{Arc, Mutex},
    };
    use tokio::{net::TcpListener, time::timeout};
    use tracing::instrument::WithSubscriber;

    const SHA: &str = "0cf9ff09cb23f71818d6fae0621aeff92b8078e9";
    const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    const PRIVATE: &str = "http://synthetickey@receiver.monitoring.svc:8000/1";
    const EXTERNAL: &str = "https://synthetickey@glitchtip.example.com/base/42";

    fn decoded_event(body: &[u8]) -> serde_json::Value {
        let text = std::str::from_utf8(body).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        let mut event: serde_json::Value = serde_json::from_str(lines[2]).unwrap();
        let fields = event.as_object_mut().unwrap();
        assert!(fields.remove("event_id").is_some());
        assert!(fields.remove("timestamp").is_some());
        event
    }

    #[test]
    fn reporting_switch_is_opt_in() {
        let dsn = Some(OsStr::new(PRIVATE));
        assert!(destination_for(Some(SHA), None, dsn).is_some());
        assert!(destination_for(Some(SHA), Some(OsStr::new("true")), dsn).is_some());
        assert!(destination_for(Some(SHA), Some(OsStr::new("false")), dsn).is_none());
        for disabled in ["", "TRUE", "True", "1", "yes", " true", "true "] {
            assert!(
                destination_for(Some(SHA), Some(OsStr::new(disabled)), dsn).is_none(),
                "{disabled:?}"
            );
        }
        #[cfg(unix)]
        assert!(destination_for(Some(SHA), Some(OsStr::from_bytes(b"\xff")), dsn).is_none());
    }

    #[test]
    fn malformed_configuration_sends_nothing() {
        let dsn = Some(OsStr::new(PRIVATE));
        assert!(destination_for(None, None, dsn).is_none());
        for revision in [
            "",
            "bad",
            "0CF9FF09CB23F71818D6FAE0621AEFF92B8078E9",
            "0cf9ff09cb23f71818d6fae0621aeff92b8078e",
        ] {
            assert!(
                destination_for(Some(revision), None, dsn).is_none(),
                "{revision:?}"
            );
        }
        assert!(destination_for(Some(SHA), None, None).is_none());
        assert!(destination_for(Some(SHA), None, Some(OsStr::new(""))).is_none());
        assert!(destination_for(Some(SHA), None, Some(OsStr::new("nonsense"))).is_none());
        #[cfg(unix)]
        assert!(destination_for(Some(SHA), None, Some(OsStr::from_bytes(b"\xff"))).is_none());
    }

    #[test]
    fn private_destination_keeps_pip_759_grammar() {
        let destination = parse_destination(PRIVATE, SHA).unwrap();
        assert_eq!(destination.visibility, Visibility::Private);
        assert_eq!(destination.url.scheme(), "http");
        assert_eq!(destination.url.path(), "/api/1/envelope/");
        assert!(destination.auth.is_sensitive());
        assert!(!format!("{:?}", destination.auth).contains("synthetickey"));

        for raw in [
            "",
            "http://synthetickey@receiver.monitoring.svc:8000/other/../1",
            "http://synthetickey:secret@receiver.monitoring.svc:8000/1",
            "http://synthetickey@receiver.monitoring.svc/1",
            "http://synthetickey@receiver.monitoring.svc:0/1",
            "http://synthetickey@receiver.monitoring.svc:8000/0",
            "http://synthetickey@receiver.monitoring.svc:8000/1?query=x",
            "http://synthetickey@receiver.monitoring.svc:8000",
            "http://@receiver.monitoring.svc:8000/1",
            "http://synthetickey@receiver.monitoring.example:8000/1",
            "http://synthetickey@127.0.0.1:8000/1",
        ] {
            assert!(parse_destination(raw, SHA).is_none(), "{raw}");
        }
        assert!(parse_destination(PRIVATE, &SHA.to_uppercase()).is_none());
        assert!(parse_destination(PRIVATE, "bad").is_none());
    }

    #[test]
    fn public_destination_requires_well_formed_https() {
        for raw in [
            "https://synthetickey@glitchtip.example.com/42",
            "https://synthetickey@glitchtip.example.com:8443/42",
            "https://synthetickey@glitchtip.example.com/sentry/42",
            "https://synthetickey@glitchtip.example.com/one/two/42",
            "https://synthetickey@localhost/42",
            "https://synthetickey@GlitchTip.Example.com/42",
        ] {
            let destination =
                parse_destination(raw, SHA).unwrap_or_else(|| panic!("rejected {raw}"));
            assert_eq!(destination.visibility, Visibility::External);
            assert_eq!(destination.url.scheme(), "https");
            assert!(destination.url.path().ends_with("/api/42/envelope/"));
            assert!(destination.url.query().is_none());
            assert!(destination.url.fragment().is_none());
        }
        assert_eq!(
            parse_destination("https://synthetickey@glitchtip.example.com:8443/42", SHA)
                .unwrap()
                .url
                .port(),
            Some(8443)
        );
        assert_eq!(
            parse_destination("https://synthetickey@glitchtip.example.com/one/two/42", SHA)
                .unwrap()
                .url
                .path(),
            "/one/two/api/42/envelope/"
        );

        for raw in [
            "",
            "https://synthetickey@glitchtip.example.com/0",
            "https://synthetickey@glitchtip.example.com/abc",
            "https://synthetickey@glitchtip.example.com/",
            "https://synthetickey@glitchtip.example.com/42/",
            "https://synthetickey@glitchtip.example.com//42",
            "https://synthetickey@glitchtip.example.com/base/../42",
            "https://synthetickey@glitchtip.example.com/42/../43",
            "https://synthetickey@glitchtip.example.com/base/%2e%2e/42",
            "https://synthetickey@glitchtip.example.com/base%2f42",
            "https://synthetickey@glitchtip.example.com/42?query=x",
            "https://synthetickey@glitchtip.example.com/42#fragment",
            "https://synthetickey:secret@glitchtip.example.com/42",
            "https://@glitchtip.example.com/42",
            "https://synthetickey@10.0.0.1/42",
            "https://synthetickey@127.0.0.1:8443/42",
            "https://synthetickey@0x7f000001/42",
            "https://synthetickey@glitchtip.example.com:0/42",
            "https://synthetickey@glitchtip.example.com:port/42",
            "https://synthetickey@glitchtip.example.com:8443:8443/42",
            "https://synthetickey@glitchtip..example.com/42",
            "https://synthetickey@-glitchtip.example.com/42",
            "http://synthetickey@glitchtip.example.com/42",
            "ftp://synthetickey@glitchtip.example.com/42",
        ] {
            assert!(parse_destination(raw, SHA).is_none(), "{raw}");
        }
    }

    #[test]
    fn private_envelope_keeps_trace_and_dev_external_omits_them() {
        let private = parse_destination(PRIVATE, SHA).unwrap();
        let external = parse_destination(EXTERNAL, SHA).unwrap();

        assert_eq!(
            decoded_event(&envelope(&private, SHA, Some(TRACE.into())).unwrap()),
            serde_json::json!({
                "platform":"rust", "release":SHA, "environment":"dev",
                "tags":{"service":"piping-backend", "trace_id":TRACE},
                "exception":{"values":[{"type":"PipingInternalError","value":"Internal application error"}]}
            })
        );
        assert_eq!(
            decoded_event(&envelope(&external, SHA, Some(TRACE.into())).unwrap()),
            serde_json::json!({
                "platform":"rust", "release":SHA,
                "tags":{"service":"piping-backend"},
                "exception":{"values":[{"type":"PipingInternalError","value":"Internal application error"}]}
            })
        );
    }

    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn delivery_is_bounded_and_redacted() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel::<(HeaderMap, Bytes)>();
        let app = Router::new()
            .route(
                "/api/1/envelope/",
                post(
                    |State(tx): State<mpsc::UnboundedSender<(HeaderMap, Bytes)>>,
                     headers: HeaderMap,
                     body: Bytes| async move {
                        tx.send((headers, body)).unwrap();
                    },
                ),
            )
            .route(
                "/stall",
                post(|| async { std::future::pending::<()>().await }),
            )
            .with_state(tx);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut destination = parse_destination(PRIVATE, SHA).unwrap();
        destination.url = format!("http://{address}/api/1/envelope/").parse().unwrap();

        let logs = Capture(Arc::new(Mutex::new(Vec::new())));
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        send_one(&client().unwrap(), &destination, SHA, Some(TRACE.into()))
            .with_subscriber(subscriber)
            .await;
        let (headers, body) = timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            headers["x-sentry-auth"],
            "Sentry sentry_version=7, sentry_key=synthetickey"
        );
        assert_eq!(headers["content-type"], "application/x-sentry-envelope");
        let event = decoded_event(&body);
        assert_eq!(event["tags"]["trace_id"].as_str(), Some(TRACE));
        let log = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        for private in ["synthetickey", TRACE, "Internal application error"] {
            assert!(!log.contains(private));
        }

        let mut stalled = parse_destination(PRIVATE, SHA).unwrap();
        stalled.url = format!("http://{address}/stall").parse().unwrap();
        timeout(
            Duration::from_secs(3),
            send_one(&client().unwrap(), &stalled, SHA, None),
        )
        .await
        .expect("the stalled request is cancelled by the client timeout");

        let enabled = Reporter::new(SHA, destination, client().unwrap());
        enabled.report(&AppError::Validation("synthetic-private-marker".into()));
        enabled.report(&AppError::Internal("synthetic-private-marker".into()));
        let (_, body) = timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            !std::str::from_utf8(&body)
                .unwrap()
                .contains("synthetic-private-marker")
        );
        assert!(rx.try_recv().is_err());

        let (queue, mut queued) = mpsc::channel(1);
        queue.try_send(None).unwrap();
        let reporter = Reporter {
            queue,
            limit: RateLimiter::direct(Quota::with_period(Duration::from_secs(6)).unwrap()),
        };
        reporter.report(&AppError::Internal("synthetic-private-marker".into()));
        assert_eq!(queued.try_recv().unwrap(), None);
        assert!(queued.try_recv().is_err());
        server.abort();
    }
}
