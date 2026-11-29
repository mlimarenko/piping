//! Extractors that keep extractor-level rejections inside the documented API
//! error envelope.
//!
//! Axum's stock `Json`/`Query` extractors answer malformed input with a
//! `text/plain` body, which breaks the OpenAPI contract promise that every 4XX
//! carries an [`crate::api::rest::error_mapping::ApiErrorResponse`]. The
//! wrappers here forward to the stock extractors and convert their rejections
//! through the same [`AppError`] mapping every handler-level error takes.
//!
//! [`RequireAuthenticated`] additionally lets a handler run its
//! caller-is-authenticated check during the extraction phase — i.e. BEFORE a
//! following body/query extractor touches the payload — so an anonymous caller
//! receives the standard 403 envelope instead of body-shape diagnostics.

use axum::{
    Extension,
    extract::{
        FromRef, FromRequest, FromRequestParts, Json, Path as AxumPath, Query as AxumQuery,
        Request,
        rejection::{BytesRejection, FailedToBufferBody, JsonRejection},
    },
    http::request::Parts,
    response::Response,
};
use serde::de::DeserializeOwned;

use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use piping_inventory_domain::errors::AppError;

/// JSON body extractor whose rejection is the standard API error envelope.
pub struct EnvelopeJson<T>(pub T);

impl<S, T> FromRequest<S> for EnvelopeJson<T>
where
    S: Send + Sync,
    crate::app::AppState: FromRef<S>,
    T: DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request(mut req: Request, state: &S) -> Result<Self, Self::Rejection> {
        if !req.uri().path().starts_with("/api/v1/inventory/") {
            return extract_json(req, state).await;
        }
        // Keep the original typed JSON extraction (including duplicate-field
        // rejection and content-type checks). Buffer with Axum's native body
        // limit, retaining any route-specific override such as backup imports.
        let body = std::mem::replace(req.body_mut(), axum::body::Body::empty());
        let mut buffered = Request::new(body);
        *buffered.extensions_mut() = req.extensions().clone();
        let bytes = axum::body::Bytes::from_request(buffered, state)
            .await
            .map_err(|error| handle_app_error(AppError::Validation(error.body_text())))?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|error| handle_app_error(AppError::Validation(error.to_string())))?;
        piping_inventory_domain::inventory::application::tag_authorization::retain_supplied_memberships(
            &value,
        )
        .map_err(handle_app_error)?;
        *req.body_mut() = axum::body::Body::from(bytes);
        extract_json(req, state).await
    }
}

async fn extract_json<S: Send + Sync, T: DeserializeOwned>(
    req: Request,
    state: &S,
) -> Result<EnvelopeJson<T>, Response> {
    match Json::<T>::from_request(req, state).await {
        Ok(Json(value)) => Ok(EnvelopeJson(value)),
        Err(rejection) => Err(handle_app_error(map_json_rejection(rejection))),
    }
}

/// Maps a body-buffering rejection in the JSON extractor chain.
///
/// A body over the route's limit is an oversized payload (`413`), not a
/// malformed field (`400`). Reporting it as a validation error would tell a
/// caller their JSON was wrong when the handler in fact never ran, so no
/// credential check and no audit write happened for that request.
fn map_json_rejection(rejection: JsonRejection) -> AppError {
    match rejection {
        JsonRejection::BytesRejection(BytesRejection::FailedToBufferBody(
            FailedToBufferBody::LengthLimitError(_),
        )) => AppError::PayloadTooLarge(
            "Request body is larger than this endpoint accepts".to_string(),
        ),
        other => AppError::Validation(other.body_text()),
    }
}

/// Query-string extractor whose rejection is the standard API error envelope.
///
/// Deliberately named `Query` (shadowing `axum::extract::Query` at the call
/// site): utoipa's `axum_extras` feature resolves `parameter_in` for
/// `#[utoipa::path]` by matching the LAST SEGMENT of the extractor's type
/// name against `"Query"`/`"Path"`. Any other name silently flips every
/// derived parameter to `in: path` in the generated OpenAPI document (the
/// `committed_openapi_is_generated_from_rest_annotations` gate catches this).
/// `EnvelopeJson` keeps its distinct name because request bodies are always
/// declared explicitly via `request_body` and axum's `Json` stays in scope
/// for building responses.
pub struct Query<T>(pub T);

impl<S, T> FromRequestParts<S> for Query<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match AxumQuery::<T>::from_request_parts(parts, state).await {
            Ok(AxumQuery(value)) => Ok(Self(value)),
            Err(rejection) => Err(handle_app_error(AppError::Validation(
                rejection.body_text(),
            ))),
        }
    }
}

/// Path-parameter extractor whose rejection is the standard API error
/// envelope.
///
/// Deliberately named `Path` (shadowing `axum::extract::Path` at the call
/// site) for the same utoipa `axum_extras` reason as [`Query`] above: the
/// LAST SEGMENT of the extractor's type name decides `parameter_in`.
///
/// `Path<String>` extraction is infallible, so for the majority of handlers
/// this is behaviorally identical to axum's extractor. It exists for the
/// typed parameters (`Path<Uuid>`, tuples with `i32`), whose parse failure
/// used to answer with axum's `text/plain` 400 instead of the documented
/// envelope. All route modules import this one — enforced by
/// `compliance_envelope_path_extractor` — so the fallible/infallible
/// distinction never has to be re-litigated per call site.
pub struct Path<T>(pub T);

impl<S, T> FromRequestParts<S> for Path<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Send,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match AxumPath::<T>::from_request_parts(parts, state).await {
            Ok(AxumPath(value)) => Ok(Self(value)),
            Err(rejection) => Err(handle_app_error(AppError::Validation(
                rejection.body_text(),
            ))),
        }
    }
}

/// Auth method of a local or OIDC browser session. These are the only two
/// values [`account_session_allowed`] accepts.
pub(crate) const AUTH_METHOD_SESSION: &str = "session";
pub(crate) const AUTH_METHOD_OIDC: &str = "oidc";

/// Canonical auth-method vocabulary for the account-credential plane.
///
/// True only for an interactive browser session (`session` or `oidc`). Network
/// credentials — `api_token` and `playbook_job_token` — are excluded even when
/// they carry a `user_id` and even when the user's live rights would allow the
/// operation. The account plane (personal API-token management, own credential
/// sets, own password) is reachable only by the human in front of the browser;
/// a token minted there must never edit the plane that can mint or revoke it.
///
/// One predicate owns this vocabulary so every consumer (the
/// [`RequireAccountSession`] extractor and the secret-field owner check) agrees
/// on which auth methods are account sessions.
#[must_use]
pub(crate) fn account_session_allowed(auth_method: &str) -> bool {
    matches!(auth_method, AUTH_METHOD_SESSION | AUTH_METHOD_OIDC)
}

/// Authentication gate that rejects anonymous callers with the standard 403
/// envelope during extraction, before any body/query extractor that follows it
/// in the handler signature. Fine-grained per-target RBAC still runs in the
/// handler prologue; this only fixes the rejection ORDER for anonymous calls.
///
/// # Why "not anonymous" and not "has a user session"
///
/// The safe form of an extraction-phase pre-gate rejects only a *subset* of
/// what the handler's own authorization rejects — otherwise it would deny a
/// caller the handler would have served. Every non-public REST module already
/// denies anonymous callers (deny-by-default RBAC, enforced by the
/// `compliance_handler_authz` gate), so a gate that rejects *only* the
/// anonymous principal never changes an outcome the handler wouldn't have
/// reached anyway.
///
/// A `user_id`-only check would be narrower than that: a **playbook job token**
/// (see `auth_middleware`) is a legitimate authenticated principal that carries
/// an `api_token_id` but no `user_id`, and it is the auth method for the entire
/// `/api/v1/inventory/*` surface. Gating those routes on `user_id` would 403 a
/// valid job token. This gate therefore keys off "not anonymous"
/// (`user_id.is_some() || api_token_id.is_some()`) — the coarse authentication
/// boundary — leaving any principal-specific decision to the handler prologue.
///
/// This is intentionally distinct from the `require_authenticated_user` helper
/// used inside some handlers, which is `user_id`-based: that helper is a
/// handler-level authorization choice, whereas this extractor is only the
/// coarse "some authenticated principal reached us" pre-gate.
///
/// The auth middleware always inserts an [`AuthContext`] (anonymous for
/// unauthenticated requests) on routes it guards, so the gate keys off the
/// principal fields rather than the extension's presence. A missing extension
/// (an auth-skipped endpoint, e.g. the monitoring-token or playbook job-token
/// callbacks) is treated as anonymous and rejected — such endpoints must not
/// use this gate. The wrapped value is exposed as `Extension<AuthContext>` so
/// call sites can hand it to
/// [`crate::api::rest::request_context::build_request_context`] unchanged.
pub struct RequireAuthenticated(pub Extension<AuthContext>);

impl<S> FromRequestParts<S> for RequireAuthenticated
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        match parts.extensions.get::<AuthContext>() {
            Some(context) if context.user_id.is_some() || context.api_token_id.is_some() => {
                Ok(Self(Extension(context.clone())))
            }
            // 401, not 403: this gate fires when NO authenticated principal
            // reached us, which is "who are you?", not "you may not do that".
            // The handler-level `require_authenticated_user` helper has always
            // answered 401 for the same condition, so a caller's status
            // depended on which of the two a route happened to use.
            _ => Err(handle_app_error(AppError::Auth(
                "Authentication required".to_string(),
            ))),
        }
    }
}

/// Authentication gate for the account-credential plane: admits only an
/// interactive browser session.
///
/// Runs during extraction, before any body/query/path extractor and before the
/// handler can read or write account metadata, issue a token or revoke one.
/// Denial does not evaluate RBAC: a personal API token or playbook job token is
/// refused even when its user would otherwise be entitled, because minting,
/// listing, revoking and self-service credential changes must stay on the human
/// session path.
///
/// Status choice: an unauthenticated caller gets `401` (who are you?), while a
/// recognised network credential gets `403` (this credential class may not use
/// this endpoint). The latter is what makes a narrow PAT unable to mint a
/// broader one.
pub struct RequireAccountSession(pub Extension<AuthContext>);

impl<S> FromRequestParts<S> for RequireAccountSession
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        match parts.extensions.get::<AuthContext>() {
            Some(context)
                if context.user_id.is_some()
                    && context.api_token_id.is_none()
                    && account_session_allowed(context.auth_method.as_str()) =>
            {
                Ok(Self(Extension(context.clone())))
            }
            Some(context) if context.user_id.is_some() || context.api_token_id.is_some() => {
                Err(handle_app_error(AppError::Forbidden(
                    "ACCOUNT_SESSION_REQUIRED: this endpoint accepts only an interactive account session"
                        .to_string(),
                )))
            }
            _ => Err(handle_app_error(AppError::Auth(
                "Authentication required".to_string(),
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::extract::{FromRequestParts, Request};
    use axum::http::request::Parts;
    use axum::http::{StatusCode, header::CONTENT_TYPE};
    use axum::response::Response;
    use serde::Deserialize;
    use serde_json::Value;

    use super::{EnvelopeJson, Query, RequireAccountSession, RequireAuthenticated, extract_json};
    use crate::api::middleware::auth::AuthContext;

    #[derive(Debug, Deserialize)]
    struct BodyProbe {
        name: String,
    }

    #[derive(Debug, Deserialize)]
    struct QueryProbe {
        count: u32,
    }

    async fn envelope_of(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("rejection body should be readable");
        let payload: Value = serde_json::from_slice(&bytes)
            .expect("extractor rejection must be a JSON error envelope, not text/plain");
        (status, payload)
    }

    fn parts_with(context: Option<AuthContext>) -> Parts {
        let request = Request::builder()
            .body(Body::empty())
            .expect("request builds");
        let (mut parts, _body) = request.into_parts();
        if let Some(context) = context {
            parts.extensions.insert(context);
        }
        parts
    }

    #[tokio::test]
    async fn malformed_json_body_rejects_with_error_envelope() {
        let request = Request::builder()
            .method("POST")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from("{ definitely not valid json"))
            .expect("request builds");

        let rejection = extract_json::<_, BodyProbe>(request, &())
            .await
            .err()
            .expect("malformed JSON must be rejected");

        let (status, payload) = envelope_of(rejection).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(payload["code"], "VALIDATION_ERROR");
        assert_eq!(payload["reason_code"], "VALIDATION_ERROR");
        assert!(payload["message"].is_string());
    }

    #[tokio::test]
    async fn missing_required_field_rejects_with_error_envelope() {
        let request = Request::builder()
            .method("POST")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .expect("request builds");

        let rejection = extract_json::<_, BodyProbe>(request, &())
            .await
            .err()
            .expect("a body missing a required field must be rejected");

        let (status, payload) = envelope_of(rejection).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(payload["code"], "VALIDATION_ERROR");
    }

    #[tokio::test]
    async fn malformed_query_rejects_with_error_envelope() {
        let request = Request::builder()
            .uri("/?count=not-a-number")
            .body(Body::empty())
            .expect("request builds");
        let (mut parts, _body) = request.into_parts();

        let rejection = Query::<QueryProbe>::from_request_parts(&mut parts, &())
            .await
            .err()
            .expect("a query that fails to deserialize must be rejected");

        let (status, payload) = envelope_of(rejection).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(payload["code"], "VALIDATION_ERROR");
    }

    #[tokio::test]
    async fn well_formed_body_deserializes_through_envelope() {
        let request = Request::builder()
            .method("POST")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"name":"probe"}"#))
            .expect("request builds");

        let EnvelopeJson(probe) = extract_json::<_, BodyProbe>(request, &())
            .await
            .expect("a well-formed body must deserialize");
        assert_eq!(probe.name, "probe");
    }

    #[tokio::test]
    async fn well_formed_query_deserializes_through_envelope() {
        let request = Request::builder()
            .uri("/?count=3")
            .body(Body::empty())
            .expect("request builds");
        let (mut parts, _body) = request.into_parts();

        let Query(probe) = Query::<QueryProbe>::from_request_parts(&mut parts, &())
            .await
            .expect("a well-formed query must deserialize");
        assert_eq!(probe.count, 3);
    }

    #[tokio::test]
    async fn require_authenticated_rejects_absent_context() {
        let mut parts = parts_with(None);
        let rejection = RequireAuthenticated::from_request_parts(&mut parts, &())
            .await
            .err()
            .expect("a request with no auth context must be rejected");
        assert_eq!(rejection.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn require_authenticated_rejects_anonymous_context() {
        let mut parts = parts_with(Some(AuthContext::anonymous()));
        let rejection = RequireAuthenticated::from_request_parts(&mut parts, &())
            .await
            .err()
            .expect("an anonymous auth context must be rejected");
        assert_eq!(rejection.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn require_authenticated_admits_session_user() {
        let context = AuthContext {
            user_id: Some(uuid::Uuid::nil()),
            auth_method: "session".to_string(),
            ..AuthContext::anonymous()
        };
        let mut parts = parts_with(Some(context));
        RequireAuthenticated::from_request_parts(&mut parts, &())
            .await
            .expect("a session-authenticated caller must be admitted");
    }

    #[tokio::test]
    async fn require_authenticated_admits_job_token_without_user_id() {
        // A playbook job token is authenticated but carries no user_id. This is
        // the regression guard: a user_id-only gate would 403 the entire
        // /api/v1/inventory/* surface. "Not anonymous" must admit it.
        let context = AuthContext {
            user_id: None,
            auth_method: "playbook_job_token".to_string(),
            api_token_id: Some("job-token-1".to_string()),
            ..AuthContext::anonymous()
        };
        let mut parts = parts_with(Some(context));
        RequireAuthenticated::from_request_parts(&mut parts, &())
            .await
            .expect("an authenticated machine principal (job token) must be admitted");
    }

    #[test]
    fn account_session_predicate_accepts_only_browser_sessions() {
        assert!(super::account_session_allowed("session"));
        assert!(super::account_session_allowed("oidc"));
        assert!(!super::account_session_allowed("api_token"));
        assert!(!super::account_session_allowed("playbook_job_token"));
        assert!(!super::account_session_allowed("none"));
    }

    #[tokio::test]
    async fn require_account_session_rejects_absent_and_anonymous_contexts() {
        for context in [None, Some(AuthContext::anonymous())] {
            let mut parts = parts_with(context);
            let rejection = RequireAccountSession::from_request_parts(&mut parts, &())
                .await
                .err()
                .expect("an unauthenticated caller must be rejected");
            assert_eq!(rejection.status(), StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test]
    async fn require_account_session_rejects_personal_api_token_with_full_user_rights() {
        // The security boundary: a valid PAT carries a real user id and would
        // pass every RBAC check the issuer passed. It must still not reach the
        // account plane.
        let context = AuthContext {
            user_id: Some(uuid::Uuid::nil()),
            auth_method: "api_token".to_string(),
            api_token_id: Some("token-1".to_string()),
            ..AuthContext::anonymous()
        };
        let mut parts = parts_with(Some(context));
        let rejection = RequireAccountSession::from_request_parts(&mut parts, &())
            .await
            .err()
            .expect("a personal API token must be refused");
        assert_eq!(rejection.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn require_account_session_rejects_playbook_job_token() {
        let context = AuthContext {
            user_id: None,
            auth_method: "playbook_job_token".to_string(),
            api_token_id: Some("job-token-1".to_string()),
            ..AuthContext::anonymous()
        };
        let mut parts = parts_with(Some(context));
        let rejection = RequireAccountSession::from_request_parts(&mut parts, &())
            .await
            .err()
            .expect("a playbook job token must be refused");
        assert_eq!(rejection.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn require_account_session_admits_local_and_oidc_sessions() {
        for method in ["session", "oidc"] {
            let context = AuthContext {
                user_id: Some(uuid::Uuid::nil()),
                auth_method: method.to_string(),
                ..AuthContext::anonymous()
            };
            let mut parts = parts_with(Some(context));
            RequireAccountSession::from_request_parts(&mut parts, &())
                .await
                .unwrap_or_else(|_| panic!("a {method} browser session must be admitted"));
        }
    }
}
