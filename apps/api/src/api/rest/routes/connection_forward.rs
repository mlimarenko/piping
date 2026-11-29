//! Authorization-bound SSH forwarding tickets and WebSocket relay.
use std::time::Duration;

use axum::{
    Extension, Json,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use piping_contracts::ssh_forward::{
    Direction, FORWARD_TICKET_HEADER, ForwardTarget, Frame, MAX_DATA,
};
use serde::{Deserialize, Serialize};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        client::IntoClientRequest,
        protocol::{Message as ProxyMessage, WebSocketConfig},
    },
};
use uuid::Uuid;

use crate::{
    api::{
        access_control_helpers::build_policy_evaluation_service,
        connection_authz_attributes::{
            connection_target_authz_attributes, resolve_connection_target_facets,
        },
        middleware::{
            auth::{AuthContext, reauthenticate_observer},
            error::handle_app_error,
            request_id::RequestId,
        },
        rest::{
            envelope_extractors::{EnvelopeJson, Path, RequireAuthenticated},
            request_context::build_request_context,
        },
    },
    app::AppState,
    contexts::connections::domain::{ConnectionProtocol, ConnectionSession, ConnectionStatus},
    integrations::proxy::{
        build_client_ws_url,
        ws_token::{
            ForwardEvidence, ProxyWsMode, create_forward_ticket, create_proxy_forward_ws_token,
            validate_proxy_ws_token,
        },
    },
};
use piping_inventory_domain::{
    access_control::domain::{Action, ResourceType},
    audit::domain::{
        AuditContext, AuditCorrelation, AuditDecision, AuditEmitter, AuditEmitterKind, AuditEvent,
        AuditOutcome,
    },
    config::effective_proxy_base_url,
    errors::AppError,
    observability::{EventFields, LogLevel, log_event},
    secrets::infrastructure::crypto::{decrypt_secret, encrypt_secret},
    shared::request_context::ApiTokenScopeContext,
};

const TICKET_TTL: u64 = 60;
const CHECK_TIMEOUT: Duration = Duration::from_secs(3);
const CHECK_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ForwardTicketRequest {
    pub host: String,
    pub port: u16,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct ForwardTicketResponse {
    pub websocket_url: String,
    pub token: String,
    pub token_ttl_seconds: u64,
}

async fn audit(
    state: &AppState,
    session: Uuid,
    actor: Option<Uuid>,
    event: &'static str,
    reason: &'static str,
) -> Result<(), AppError> {
    let mut fields = EventFields::default()
        .with_operation("ssh_forward")
        .with_resource("connection_session", session.to_string())
        .with_context("reason", reason);
    if let Some(actor) = actor {
        fields = fields.with_user_id(actor.to_string());
    }
    let decision = if event.ends_with(".ticket_created") || event.ends_with(".started") {
        Some(AuditDecision::Allowed)
    } else {
        None
    };
    let outcome = if event.ends_with(".denied") {
        AuditOutcome::Denied
    } else if event.ends_with(".stopped") {
        AuditOutcome::NotApplicable
    } else {
        AuditOutcome::Unknown
    };
    let audit_event = AuditEvent {
        id: Uuid::now_v7(),
        event_type: event.into(),
        actor_id: actor,
        actor_kind: if actor.is_some() { "user" } else { "system" }.into(),
        target_type: Some("connection_session".into()),
        target_id: Some(session),
        metadata: serde_json::json!({"reason": reason}),
        created_at: chrono::Utc::now(),
    }
    .with_context(AuditContext {
        outcome,
        decision,
        emitter: Some(AuditEmitter {
            kind: AuditEmitterKind::Api,
            id: None,
        }),
        correlation: AuditCorrelation {
            session_id: Some(session),
            ..Default::default()
        },
        ..Default::default()
    })?;
    let result = tokio::time::timeout(
        CHECK_TIMEOUT,
        state.services.audit.record_event(audit_event),
    )
    .await;
    if !matches!(result, Ok(Ok(()))) {
        log_event(
            LogLevel::Warning,
            "connection.session.forward.audit_failed",
            EventFields::default()
                .with_operation("ssh_forward")
                .with_resource("connection_session", session.to_string()),
        );
        return Err(AppError::Internal("Forward audit unavailable".into()));
    }
    log_event(LogLevel::Info, event, fields);
    Ok(())
}

fn capture_evidence(
    state: &AppState,
    headers: &HeaderMap,
    auth_method: String,
    api_token_id: Option<String>,
) -> Result<ForwardEvidence, AppError> {
    if headers.get_all(header::AUTHORIZATION).iter().count() > 1 {
        return Err(AppError::Forbidden("Invalid credentials".into()));
    }
    let cookie = if auth_method == "api_token" {
        if api_token_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
            .is_none()
        {
            return Err(AppError::Forbidden("Invalid credentials".into()));
        }
        None
    } else {
        let name = &state.settings.auth.session_cookie_name;
        let mut result = None;
        for value in headers.get_all(header::COOKIE) {
            let value = value
                .to_str()
                .map_err(|_| AppError::Forbidden("Invalid credentials".into()))?;
            for part in value.split(';') {
                if let Some((key, val)) = part.trim().split_once('=') {
                    if key == name {
                        if result.is_some() {
                            return Err(AppError::Forbidden("Invalid credentials".into()));
                        }
                        if Uuid::parse_str(val).is_err() {
                            return Err(AppError::Forbidden("Invalid credentials".into()));
                        }
                        result = Some(format!("{name}={val}"));
                    }
                }
            }
        }
        result
    };
    if auth_method != "api_token" && cookie.is_none() {
        return Err(AppError::Forbidden("Authentication required".into()));
    }
    Ok(ForwardEvidence {
        cookie,
        auth_method,
        api_token_id,
    })
}

fn evidence_headers(evidence: &ForwardEvidence) -> Result<HeaderMap, AppError> {
    let mut headers = HeaderMap::new();
    if let Some(value) = &evidence.cookie {
        headers.insert(
            header::COOKIE,
            HeaderValue::from_str(value)
                .map_err(|_| AppError::Forbidden("Invalid credentials".into()))?,
        );
    }
    Ok(headers)
}

fn require_owned_ssh_session(session: &ConnectionSession, actor: Uuid) -> Result<(), AppError> {
    if session.user_id != actor
        || session.protocol != ConnectionProtocol::Ssh
        || !matches!(session.status, ConnectionStatus::Active)
        || session.ended_at.is_some()
        || session.proxy_id.is_none()
    {
        return Err(AppError::Forbidden("Forwarding unavailable".into()));
    }
    Ok(())
}

fn identity_matches(auth: &AuthContext, actor: Uuid, evidence: &ForwardEvidence) -> bool {
    auth.user_id == Some(actor)
        && auth.auth_method == evidence.auth_method
        && auth.api_token_id == evidence.api_token_id
}

async fn authorize(
    state: &AppState,
    session_id: Uuid,
    actor: Uuid,
    evidence: &ForwardEvidence,
    headers: &HeaderMap,
    request_id: &RequestId,
    expected_generation: Option<Uuid>,
) -> Result<(ConnectionSession, Uuid), AppError> {
    let auth = if evidence.auth_method == "api_token" {
        if !state.settings.auth.api_tokens.enabled {
            return Err(AppError::Forbidden("Authentication unavailable".into()));
        }
        let token_id = evidence
            .api_token_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| AppError::Forbidden("Invalid credentials".into()))?;
        let validated = state
            .services
            .user_api_tokens
            .ensure_current_by_id(token_id, actor, chrono::Utc::now())
            .await?;
        AuthContext {
            user_id: Some(validated.user_id),
            auth_method: "api_token".into(),
            oidc_groups: Vec::new(),
            api_token_id: Some(validated.token_id.to_string()),
            api_token_scopes: validated
                .scopes
                .iter()
                .map(ApiTokenScopeContext::from)
                .collect(),
            api_token_scope_resource_override: None,
            playbook_job_binding: None,
        }
    } else {
        reauthenticate_observer(state, &evidence_headers(evidence)?).await?
    };
    if !identity_matches(&auth, actor, evidence) {
        return Err(AppError::Forbidden("Identity changed".into()));
    }
    let context = build_request_context(request_id, Some(Extension(auth)), headers);
    let session = state
        .services
        .connection
        .require_session(session_id)
        .await?;
    require_owned_ssh_session(&session, actor)?;
    let facets = resolve_connection_target_facets(state, session.target_id)
        .await?
        .ok_or_else(|| AppError::Forbidden("Target unavailable".into()))?;
    let attributes = connection_target_authz_attributes(&facets, Some(session.protocol.as_str()));
    build_policy_evaluation_service(state)
        .ensure_access_with_attributes(
            &context,
            Action::Connect,
            ResourceType::ConnectionTarget,
            Some(&format!("connection_target:{}", session.target_id)),
            Some(attributes),
        )
        .await?;
    let runtime = state
        .services
        .connection
        .get_connection_metrics(session.id)
        .await?
        .and_then(|sample| sample.metrics.runtime)
        .ok_or_else(|| AppError::Forbidden("Runtime unavailable".into()))?;
    if !matches!(runtime.state.as_str(), "live" | "detached") {
        return Err(AppError::Forbidden("Runtime unavailable".into()));
    }
    let generation = runtime
        .generation
        .as_deref()
        .and_then(|v| Uuid::parse_str(v).ok())
        .ok_or_else(|| AppError::Forbidden("Runtime unavailable".into()))?;
    if session.runtime_generation() != Some(generation)
        || expected_generation.is_some_and(|g| g != generation)
    {
        return Err(AppError::Forbidden("Runtime changed".into()));
    }
    Ok((session, generation))
}

#[utoipa::path(
    post, path = "/api/v1/connections/sessions/{id}/port-forward-ticket", tag = "connections",
    params(("id" = String, Path, description = "Connection session ID")),
    request_body = ForwardTicketRequest,
    responses((status = 200, description = "The short-lived forwarding ticket and WebSocket URL for the authorized session", body = ForwardTicketResponse), (status = 403, description = "Forwarding denied"))
)]
pub async fn create_ticket(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth): RequireAuthenticated,
    headers: HeaderMap,
    Path(session_id): Path<Uuid>,
    EnvelopeJson(body): EnvelopeJson<ForwardTicketRequest>,
) -> Response {
    let result = async {
        let target = ForwardTarget {
            host: body.host,
            port: body.port,
        };
        target
            .validate()
            .map_err(|e| AppError::Validation(e.into()))?;
        let context = build_request_context(&request_id, Some(auth), &headers);
        let actor = context.require_authenticated_user_id()?;
        let evidence = capture_evidence(
            &state,
            &headers,
            context.auth_method.clone(),
            context.api_token_id.clone(),
        )?;
        let (session, generation) = tokio::time::timeout(
            CHECK_TIMEOUT,
            authorize(
                &state,
                session_id,
                actor,
                &evidence,
                &headers,
                &request_id,
                None,
            ),
        )
        .await
        .map_err(|_| AppError::Forbidden("Forwarding unavailable".into()))??;
        let credential = state.services.proxy_shared_secret_provider.get()?;
        let token = create_forward_ticket(
            &credential.secret,
            session.id,
            actor,
            generation,
            &target,
            &evidence,
        )?;
        // Proxy nodes know their shared secret; only the API knows this key.
        // The outer authenticated envelope prevents a proxy from minting
        // API grants using a known user and personal-token ID.
        let token = encrypt_secret(&token)?;
        audit(
            &state,
            session_id,
            Some(actor),
            "connection.session.forward.ticket_created",
            "authorized",
        )
        .await?;
        Ok::<_, AppError>(Json(ForwardTicketResponse {
            websocket_url: format!("/api/v1/ws/ssh/{session_id}/forward"),
            token,
            token_ttl_seconds: TICKET_TTL,
        }))
    }
    .await;
    match result {
        Ok(response) => {
            let mut response = response.into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(error) => {
            // Refusal remains in force even if the audit store is unavailable.
            let _ = audit(
                &state,
                session_id,
                None,
                "connection.session.forward.denied",
                "ticket_denied",
            )
            .await;
            handle_app_error(error)
        }
    }
}

#[utoipa::path(
    get, path = "/api/v1/ws/ssh/{session_id}/forward", tag = "connections",
    params(("session_id" = String, Path, description = "Connection session ID"), ("x-piping-forward-ticket" = String, Header, description = "Short-lived forwarding ticket")),
    responses((status = 101, description = "Forwarding WebSocket"), (status = 403, description = "Forwarding denied"))
)]
pub async fn ws_forward(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let checked = async {
        let credential = state.services.proxy_shared_secret_provider.get()?;
        let ticket = (headers.get_all(FORWARD_TICKET_HEADER).iter().count() == 1)
            .then(|| {
                headers
                    .get(FORWARD_TICKET_HEADER)
                    .and_then(|value| value.to_str().ok())
            })
            .flatten()
            .filter(|value| !value.is_empty() && value.len() <= 16384)
            .ok_or_else(|| AppError::Forbidden("Invalid forwarding ticket".into()))?;
        let inner = decrypt_secret(ticket)
            .map_err(|_| AppError::Forbidden("Invalid forwarding ticket".into()))?;
        let claims = validate_proxy_ws_token(&credential.secret, &inner, session_id, TICKET_TTL)?
            .filter(|claims| claims.mode == ProxyWsMode::ForwardTicket)
            .ok_or_else(|| AppError::Forbidden("Invalid forwarding ticket".into()))?;
        let target = claims
            .target
            .ok_or_else(|| AppError::Forbidden("Invalid forwarding ticket".into()))?;
        let generation = claims
            .generation
            .ok_or_else(|| AppError::Forbidden("Invalid forwarding ticket".into()))?;
        let evidence = claims
            .evidence
            .ok_or_else(|| AppError::Forbidden("Invalid forwarding ticket".into()))?;
        let (session, _) = tokio::time::timeout(
            CHECK_TIMEOUT,
            authorize(
                &state,
                session_id,
                claims.user_id,
                &evidence,
                &headers,
                &request_id,
                Some(generation),
            ),
        )
        .await
        .map_err(|_| AppError::Forbidden("Forwarding unavailable".into()))??;
        Ok::<_, AppError>((session, claims.user_id, generation, target, evidence))
    }
    .await;
    let (session, actor, generation, target, evidence) = match checked {
        Ok(value) => value,
        Err(error) => {
            // Refusal remains in force even if the audit store is unavailable.
            let _ = audit(
                &state,
                session_id,
                None,
                "connection.session.forward.denied",
                "upgrade_denied",
            )
            .await;
            return handle_app_error(error);
        }
    };
    ws.max_message_size(MAX_DATA + 5)
        .max_frame_size(MAX_DATA + 5)
        .on_upgrade(move |socket| async move {
            if audit(
                &state,
                session_id,
                Some(actor),
                "connection.session.forward.started",
                "authorized",
            )
            .await
            .is_err()
            {
                return;
            }
            let reason = relay(
                socket,
                RelayContext {
                    state: &state,
                    session: &session,
                    actor,
                    generation,
                    target: &target,
                    evidence: &evidence,
                    headers: &headers,
                    request_id: &request_id,
                },
            )
            .await;
            if reason == "authorization_revoked" {
                // The transport is already closing if recording the denial fails.
                let _ = audit(
                    &state,
                    session_id,
                    Some(actor),
                    "connection.session.forward.denied",
                    reason,
                )
                .await;
            }
            // The transport has already ended; audit failure cannot restore it.
            let _ = audit(
                &state,
                session_id,
                Some(actor),
                "connection.session.forward.stopped",
                reason,
            )
            .await;
        })
        .into_response()
}

struct RelayContext<'a> {
    state: &'a AppState,
    session: &'a ConnectionSession,
    actor: Uuid,
    generation: Uuid,
    target: &'a ForwardTarget,
    evidence: &'a ForwardEvidence,
    headers: &'a HeaderMap,
    request_id: &'a RequestId,
}

async fn relay(socket: WebSocket, context: RelayContext<'_>) -> &'static str {
    let RelayContext {
        state,
        session,
        actor,
        generation,
        target,
        evidence,
        headers,
        request_id,
    } = context;
    let Some(proxy_id) = session.proxy_id else {
        return "runtime_unavailable";
    };
    // Proxy diagnostics can include credentials or destinations; expose only
    // a fixed transport reason and close the bridge on every setup failure.
    let Ok(Ok(route)) = tokio::time::timeout(
        CHECK_TIMEOUT,
        state
            .services
            .connection
            .resolve_session_proxy_route(session),
    )
    .await
    else {
        return "proxy_unavailable";
    };
    let credential = match route.credential {
        Some(value) => value,
        None => match state.services.proxy_shared_secret_provider.get() {
            Ok(value) => value,
            Err(_) => return "proxy_unavailable",
        },
    };
    let Ok(token) =
        create_proxy_forward_ws_token(&credential.secret, proxy_id, actor, generation, target)
    else {
        return "proxy_unavailable";
    };
    let base = route
        .proxy_base_url
        .unwrap_or_else(|| effective_proxy_base_url(state.settings.as_ref()));
    let Ok(url) = build_client_ws_url(&base, &format!("/proxy/v1/ws/forward/{proxy_id}")) else {
        return "proxy_unavailable";
    };
    let Ok(mut request) = url.into_client_request() else {
        return "proxy_unavailable";
    };
    let Ok(ticket) = HeaderValue::from_str(&token) else {
        return "proxy_unavailable";
    };
    request.headers_mut().insert(FORWARD_TICKET_HEADER, ticket);
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_DATA + 5))
        .max_frame_size(Some(MAX_DATA + 5));
    let Ok(Ok((proxy, _))) = tokio::time::timeout(
        CHECK_TIMEOUT,
        connect_async_with_config(request, Some(config), false),
    )
    .await
    else {
        return "proxy_unavailable";
    };
    let valid = || async {
        matches!(tokio::time::timeout(CHECK_TIMEOUT, authorize(state, session.id, actor, evidence, headers, request_id, Some(generation))).await,
            Ok(Ok((current, _))) if current.target_id == session.target_id && current.proxy_id == session.proxy_id && current.proxy_node_id == session.proxy_node_id)
    };
    if !valid().await {
        return "authorization_revoked";
    }
    let (mut client_tx, mut client_rx) = socket.split();
    let (mut proxy_tx, mut proxy_rx) = proxy.split();
    let mut interval =
        tokio::time::interval_at(tokio::time::Instant::now() + CHECK_INTERVAL, CHECK_INTERVAL);
    let upstream = async {
        loop {
            let message = match client_rx.next().await {
                Some(Ok(Message::Binary(bytes)))
                    if Frame::decode(&bytes, Direction::ClientToServer).is_ok() =>
                {
                    ProxyMessage::Binary(bytes)
                }
                Some(Ok(Message::Ping(bytes))) => ProxyMessage::Ping(bytes),
                Some(Ok(Message::Pong(bytes))) => ProxyMessage::Pong(bytes),
                Some(Ok(Message::Close(_))) => {
                    // The bridge is closing even if its peer cannot receive the close frame.
                    let _ = tokio::time::timeout(
                        CHECK_TIMEOUT,
                        proxy_tx.send(ProxyMessage::Close(None)),
                    )
                    .await;
                    return "client_closed";
                }
                _ => return "client_closed_or_invalid",
            };
            if proxy_tx.send(message).await.is_err() {
                return "proxy_closed";
            }
            tokio::task::yield_now().await;
        }
    };
    let downstream = async {
        loop {
            let message = match proxy_rx.next().await {
                Some(Ok(ProxyMessage::Binary(bytes)))
                    if Frame::decode(&bytes, Direction::ServerToClient).is_ok() =>
                {
                    Message::Binary(bytes)
                }
                Some(Ok(ProxyMessage::Ping(bytes))) => Message::Ping(bytes),
                Some(Ok(ProxyMessage::Pong(bytes))) => Message::Pong(bytes),
                Some(Ok(ProxyMessage::Close(_))) => {
                    // The bridge is closing even if its peer cannot receive the close frame.
                    let _ =
                        tokio::time::timeout(CHECK_TIMEOUT, client_tx.send(Message::Close(None)))
                            .await;
                    return "proxy_closed";
                }
                _ => return "proxy_closed_or_invalid",
            };
            if client_tx.send(message).await.is_err() {
                return "client_closed";
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::pin!(upstream, downstream);
    loop {
        tokio::select! {
            biased;
            _ = interval.tick() => { if !valid().await { return "authorization_revoked"; } }
            reason = &mut upstream => return reason,
            reason = &mut downstream => return reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contexts::connections::domain::RoutingSource;

    #[test]
    fn reauthentication_evidence_rejects_invalid_headers() {
        let valid = ForwardEvidence {
            cookie: Some("session=example".into()),
            auth_method: "session".into(),
            api_token_id: None,
        };
        assert!(evidence_headers(&valid).is_ok());
        let invalid = ForwardEvidence {
            cookie: Some("bad\r\nvalue".into()),
            auth_method: "session".into(),
            api_token_id: None,
        };
        assert!(evidence_headers(&invalid).is_err());
    }

    #[test]
    fn identity_recheck_rejects_changed_user_method_and_token() {
        let actor = Uuid::new_v4();
        let mut auth = AuthContext::anonymous();
        auth.user_id = Some(actor);
        auth.auth_method = "api_token".into();
        auth.api_token_id = Some(Uuid::new_v4().to_string());
        let evidence = ForwardEvidence {
            cookie: None,
            auth_method: auth.auth_method.clone(),
            api_token_id: auth.api_token_id.clone(),
        };
        assert!(identity_matches(&auth, actor, &evidence));
        assert!(!identity_matches(&auth, Uuid::new_v4(), &evidence));
        auth.auth_method = "session".into();
        assert!(!identity_matches(&auth, actor, &evidence));
        auth.auth_method = "api_token".into();
        auth.api_token_id = Some(Uuid::new_v4().to_string());
        assert!(!identity_matches(&auth, actor, &evidence));
    }

    #[test]
    fn only_owner_of_active_ssh_session_with_proxy_can_forward() {
        let actor = Uuid::new_v4();
        let now = chrono::Utc::now();
        let mut session = ConnectionSession {
            id: Uuid::new_v4(),
            target_id: Uuid::new_v4(),
            user_id: actor,
            protocol: ConnectionProtocol::Ssh,
            status: ConnectionStatus::Active,
            proxy_id: Some(Uuid::new_v4()),
            proxy_node_id: None,
            routing_source: RoutingSource::EmbeddedDefault,
            client_ip: None,
            last_activity: now,
            session_metadata: serde_json::json!({}),
            started_at: now,
            ended_at: None,
        };
        assert!(require_owned_ssh_session(&session, actor).is_ok());
        assert!(require_owned_ssh_session(&session, Uuid::new_v4()).is_err());
        session.protocol = ConnectionProtocol::Rdp;
        assert!(require_owned_ssh_session(&session, actor).is_err());
        session.protocol = ConnectionProtocol::Ssh;
        session.proxy_id = None;
        assert!(require_owned_ssh_session(&session, actor).is_err());
        session.proxy_id = Some(Uuid::new_v4());
        session.ended_at = Some(now);
        assert!(require_owned_ssh_session(&session, actor).is_err());
        session.ended_at = None;
        session.status = ConnectionStatus::Pending;
        assert!(require_owned_ssh_session(&session, actor).is_err());
    }
}
