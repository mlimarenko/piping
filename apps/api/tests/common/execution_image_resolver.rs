//! Loopback execution-image resolver for suites that launch a playbook.
//!
//! A launch resolves the execution environment's configured image through the
//! runner's `POST /images/resolve` contract before it persists a run group. A
//! suite that proves API authorization therefore needs a reachable runner that
//! answers that one contract: without it every launch ends as an external error
//! before the assertion it is about.
//!
//! This fixture answers through the real `piping_contracts` types and checks its
//! own honest answer with [`ResolveImageResponse::validate_for`]. It models no
//! image store: nothing is pulled, no registry is contacted, and the manifest it
//! reports is either the digest the reference already pinned or a fixed fixture
//! digest for a tag reference. The bearer token, the runner protocol version and
//! the requested reference are the only inputs it honours, so a caller can also
//! prove which reference a launch resolved.
//!
//! The listener belongs to the fixture value: binding it before the loaded
//! settings are handed to the app points that app's runner client at the
//! loopback contract for the value's whole lifetime, and dropping the value
//! stops the listener.

#![allow(
    dead_code,
    reason = "the shared fixture is compiled into several integration binaries"
)]

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use piping_contracts::execution_image::{
    ImageSelector, ResolveImageRequest, ResolveImageResponse, parse_image_reference,
};
use piping_contracts::playbook_runner::RUNNER_CONTRACT_VERSION;
use piping_inventory_domain::config::Settings;

/// The bearer token the fixture answers. It is a fixture value, not a secret.
const RESOLVER_SHARED_SECRET: &str = "execution-image-resolver-fixture-secret";

#[derive(Default)]
struct ResolverState {
    requests: Vec<ResolveImageRequest>,
    manifest_digest: Option<String>,
    mismatch: bool,
    unavailable: bool,
}

/// A bound loopback resolver. Drop it to stop the listener.
pub(crate) struct ExecutionImageResolver {
    base_url: String,
    state: Arc<Mutex<ResolverState>>,
    serving: tokio::task::JoinHandle<()>,
}

impl ExecutionImageResolver {
    /// Bind a loopback listener that serves `POST /images/resolve`.
    pub(crate) async fn start() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        let state = Arc::new(Mutex::new(ResolverState::default()));
        let app = axum::Router::new()
            .route("/images/resolve", axum::routing::post(resolve))
            .with_state(state.clone());
        let serving = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("execution image resolver fixture");
        });
        Ok(Self {
            base_url,
            state,
            serving,
        })
    }

    /// Point a loaded settings value at this fixture: the app's runner client
    /// then resolves every execution image through the loopback contract with
    /// the bearer token this fixture answers.
    pub(crate) fn configure(&self, settings: &mut Settings) {
        settings.ansible_runner.base_url = self.base_url.clone();
        settings.ansible_runner.shared_secret = RESOLVER_SHARED_SECRET.to_string();
    }

    /// Root URL of the bound listener, for a client built directly.
    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The bearer token this fixture answers.
    pub(crate) fn shared_secret(&self) -> &'static str {
        RESOLVER_SHARED_SECRET
    }

    /// Requests this fixture answered, in arrival order.
    pub(crate) fn requests(&self) -> Vec<ResolveImageRequest> {
        self.lock().requests.clone()
    }

    /// How many requests reached the resolver.
    pub(crate) fn request_count(&self) -> usize {
        self.lock().requests.len()
    }

    /// Answer tag references with `digest` instead of the fixed fixture digest.
    pub(crate) fn set_manifest_digest(&self, digest: String) {
        let mut state = self.lock();
        state.manifest_digest = Some(digest);
    }

    /// Answer with a repository that does not match the request, so a caller
    /// can prove the contract rejects an untrusted answer.
    pub(crate) fn set_mismatch(&self, mismatch: bool) {
        let mut state = self.lock();
        state.mismatch = mismatch;
    }

    /// Fail the request the way an unavailable resolver does.
    pub(crate) fn set_unavailable(&self, unavailable: bool) {
        let mut state = self.lock();
        state.unavailable = unavailable;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ResolverState> {
        self.state.lock().expect("execution image resolver lock")
    }
}

impl Drop for ExecutionImageResolver {
    /// Stop the loopback listener with its owning fixture, so no test process
    /// keeps a resolver port after the suite that configured it.
    fn drop(&mut self) {
        self.serving.abort();
    }
}

async fn resolve(
    State(state): State<Arc<Mutex<ResolverState>>>,
    headers: HeaderMap,
    Json(request): Json<ResolveImageRequest>,
) -> Result<Json<ResolveImageResponse>, StatusCode> {
    if !bearer_matches(&headers) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if request.protocol_version != RUNNER_CONTRACT_VERSION {
        return Err(StatusCode::BAD_REQUEST);
    }
    let configured =
        parse_image_reference(&request.image).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    let (manifest_digest, mismatch, unavailable) = {
        let mut state = state.lock().expect("execution image resolver lock");
        state.requests.push(request.clone());
        let manifest_digest =
            state
                .manifest_digest
                .clone()
                .unwrap_or_else(|| match &configured.selector {
                    ImageSelector::Digest(digest) => digest.clone(),
                    ImageSelector::Tag(_) => format!("sha256:{}", "a".repeat(64)),
                });
        (manifest_digest, state.mismatch, state.unavailable)
    };
    if unavailable {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }

    let response = ResolveImageResponse {
        requested_image: request.image.clone(),
        image: if mismatch {
            "wrong.example/image".to_string()
        } else {
            configured.repository
        },
        image_digest: manifest_digest,
    };
    // Every honest answer satisfies the contract the runner client enforces on
    // the way back. The mismatch knob deliberately answers one that does not,
    // so a caller can prove the client refuses it.
    if !mismatch {
        response
            .validate_for(&request)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    }
    Ok(Json(response))
}

fn bearer_matches(headers: &HeaderMap) -> bool {
    let expected = format!("Bearer {RESOLVER_SHARED_SECRET}");
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == expected.as_str())
}
