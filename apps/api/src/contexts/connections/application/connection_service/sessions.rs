use super::*;

use chrono::DateTime;
use serde_json::json;

use crate::contexts::connections::infrastructure::persistence::repositories::connection_repository::SessionRuntimeScope;
use crate::integrations::proxy::ProxyMetricsSample;

enum RuntimeEndCause<'a> {
    ProxyReport {
        emitter: AuditEmitterKind,
        request_id: Option<&'a str>,
    },
    EmbeddedProxyRestart,
}

/// Best-effort: turn the proxy's trust-on-first-use observed keys into pins.
///
/// The proxy is the only reporter of the keys it learned at connect time; this
/// reads its metrics and forwards `observed_host_keys` to the pin store. Both a
/// metrics failure (the proxy is already gone or unreachable) and a persistence
/// failure are logged and swallowed: failing or blocking the disconnect because
/// a pin write failed would leave the session half-closed, and the next connect
/// simply re-observes the key.
pub(super) async fn persist_observed_host_keys<R, P>(
    repository: &R,
    proxy_client: &P,
    proxy_id: Uuid,
    proxy_route: &ConnectionProxyRoute,
) where
    R: ConnectionRepository + ?Sized,
    P: ProxyClient + ?Sized,
{
    let sample = match proxy_client
        .get_metrics(
            proxy_id,
            proxy_route.proxy_base_url.as_deref(),
            proxy_route.credential.as_ref(),
        )
        .await
    {
        Ok(sample) => sample,
        Err(error) => {
            log_event(
                LogLevel::Debug,
                "connection.host_key_pins.metrics_unavailable",
                EventFields::default()
                    .with_operation("disconnect_session")
                    .with_context("proxy_id", proxy_id.to_string())
                    .with_message(error.to_string()),
            );
            return;
        }
    };

    let lines = sample.metrics.observed_host_keys;
    if lines.is_empty() {
        return;
    }

    if let Err(error) = repository.persist_observed_host_key_lines(&lines).await {
        log_event(
            LogLevel::Warning,
            "connection.host_key_pins.persist_failed",
            EventFields::default()
                .with_operation("disconnect_session")
                .with_context("proxy_id", proxy_id.to_string())
                .with_message(error.to_string()),
        );
    }
}

impl<R, P, A, M, SR, SS> ConnectionService<R, P, A, M, SR, SS>
where
    R: ConnectionRepository,
    P: ProxyClient,
    A: AuditRecorder,
    M: TargetMaterializer,
    SR: SecretRepository,
    SS: SecretStore,
{
    pub async fn list_reconcilable_sessions(
        &self,
        after: Option<Uuid>,
        limit: u32,
    ) -> Result<Vec<ConnectionSession>, AppError> {
        self.repository
            .list_reconcilable_sessions(SessionRuntimeScope::Any, after, limit)
            .await
    }

    /// Called before serving in the singleton backend topology, where the prior embedded proxy has stopped.
    pub(crate) async fn reconcile_embedded_restart(
        &self,
        boot_at: DateTime<Utc>,
    ) -> Result<u64, AppError>
    where
        A: piping_inventory_domain::audit::application::AuditPostCommit,
    {
        const BATCH: u32 = 64;
        let mut after = None;
        let mut reconciled = 0;
        loop {
            let batch = self
                .repository
                .list_reconcilable_sessions(
                    SessionRuntimeScope::EmbeddedBefore(boot_at),
                    after,
                    BATCH,
                )
                .await?;
            for session in &batch {
                let changed = self
                    .persist_runtime_end(session, boot_at, RuntimeEndCause::EmbeddedProxyRestart)
                    .await?;
                reconciled += u64::from(changed);
            }
            if batch.len() < BATCH as usize {
                return Ok(reconciled);
            }
            after = batch.last().map(|session| session.id);
        }
    }

    pub async fn scan_session_candidates(
        &self,
        filter: ConnectionSessionFilter,
        after: Option<Uuid>,
        limit: u32,
    ) -> Result<Vec<ConnectionSession>, AppError> {
        self.repository
            .scan_session_candidates(filter, after, limit)
            .await
    }

    /// Reconcile only explicit proxy end evidence matching the immutable creation pin.
    pub async fn reconcile_runtime_end(
        &self,
        session: &ConnectionSession,
        runtime: &crate::integrations::proxy::ProxyRuntimePresence,
        emitter: AuditEmitterKind,
        request_id: Option<&str>,
    ) -> Result<bool, AppError>
    where
        A: piping_inventory_domain::audit::application::AuditPostCommit,
    {
        if runtime.state != "ended" || session.ended_at.is_some() || session.status.is_terminal() {
            return Ok(false);
        }
        let Some(ended_at) = runtime
            .ended_at
            .as_deref()
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            .map(|value| value.with_timezone(&Utc))
        else {
            return Ok(false);
        };
        if !session.matches_runtime_generation(runtime.generation.as_deref())
            || ended_at > Utc::now()
        {
            return Ok(false);
        }
        self.persist_runtime_end(
            session,
            ended_at,
            RuntimeEndCause::ProxyReport {
                emitter,
                request_id,
            },
        )
        .await
    }

    async fn persist_runtime_end(
        &self,
        session: &ConnectionSession,
        ended_at: DateTime<Utc>,
        cause: RuntimeEndCause<'_>,
    ) -> Result<bool, AppError>
    where
        A: piping_inventory_domain::audit::application::AuditPostCommit,
    {
        let (Some(proxy_id), Some(generation)) = (session.proxy_id, session.runtime_generation())
        else {
            return Ok(false);
        };
        let (scope, emitter, request_id, reason) = match cause {
            RuntimeEndCause::ProxyReport {
                emitter,
                request_id,
            } => (
                SessionRuntimeScope::Any,
                emitter,
                request_id,
                "runtime_ended",
            ),
            RuntimeEndCause::EmbeddedProxyRestart => (
                SessionRuntimeScope::EmbeddedBefore(ended_at),
                AuditEmitterKind::System,
                None,
                "embedded_proxy_restarted",
            ),
        };
        let mut ended_session = session.clone();
        ended_session.status = ConnectionStatus::Disconnected;
        let event = AuditEvent {
            id: Uuid::now_v7(),
            event_type: "connection.session.disconnected".to_string(),
            actor_id: None,
            actor_kind: "system".to_string(),
            target_type: Some("connection_session".to_string()),
            target_id: Some(session.id),
            metadata: json!({
                "target_id": session.target_id.to_string(),
                "session_owner_id": session.user_id.to_string(),
                "protocol": session.protocol.as_str(),
                "reason": reason,
            }),
            created_at: Utc::now(),
        }
        .with_context(session_audit_context(
            &ended_session,
            AuditOutcome::Unknown,
            emitter,
            request_id,
        ))?;
        let reconciled = self
            .repository
            .reconcile_runtime_end(scope, session.id, proxy_id, generation, ended_at, &event)
            .await?;
        if reconciled {
            self.audit_service.fanout_recorded_event(event);
            metrics::record_connection_session_event(ended_session.protocol.as_str(), "ended");
        }
        Ok(reconciled)
    }

    pub async fn disconnect_session(
        &self,
        session_id: Uuid,
        user_id: Uuid,
        request_id: Option<&str>,
    ) -> Result<ConnectionSession, AppError> {
        let span = operation_span(
            "disconnect_session",
            &[("session_id", session_id.to_string())],
        );
        instrument_span(span, async {
            let mut session = self
                .repository
                .get_session(session_id)
                .await?
                .ok_or_else(|| AppError::NotFound("Connection session not found".to_string()))?;

            if session.user_id != user_id {
                return Err(AppError::NotFound(
                    "Connection session not found".to_string(),
                ));
            }

            if matches!(
                session.status,
                ConnectionStatus::Terminated
                    | ConnectionStatus::Failed
                    | ConnectionStatus::Disconnected
            ) {
                self.forget_client_credentials(&session);
                log_connection_event(log_connection_event::Input {
                    event: "connection.session.disconnect_skipped",
                    session_id: Some(session.id.to_string()),
                    host_id: Some(session.target_id.to_string()),
                    user_id: Some(session.user_id.to_string()),
                    protocol: Some(format!("{:?}", session.protocol)),
                    status: Some(format!("{:?}", session.status)),
                    correlation_id: None,
                });
                return Ok(session);
            }

            Self::ensure_transition(&session.status, &ConnectionStatus::Disconnected)?;

            if let Some(proxy_id) = session.proxy_id {
                let proxy_route = self.resolve_session_proxy_route(&session).await?;
                // Read metrics before terminating: the live proxy is the only
                // reporter of the keys it learned during this session, and the
                // call never blocks or fails the disconnect.
                persist_observed_host_keys(
                    self.repository.as_ref(),
                    self.proxy_client.as_ref(),
                    proxy_id,
                    &proxy_route,
                )
                .await;
                let proxy_span =
                    proxy_call_span("disconnect_session", &[("proxy_id", proxy_id.to_string())]);
                instrument_span(
                    proxy_span,
                    self.proxy_client.terminate_connection(
                        proxy_id,
                        proxy_route.proxy_base_url.as_deref(),
                        proxy_route.credential.as_ref(),
                    ),
                )
                .await?;
            }

            let now = Utc::now();
            session.status = ConnectionStatus::Disconnected;
            session.ended_at = Some(now);
            session.last_activity = now;
            self.repository
                .update_status(session.id, session.status.clone(), session.ended_at)
                .await?;
            self.forget_client_credentials(&session);
            self.repository
                .update_last_activity(session.id, session.last_activity)
                .await?;

            let event = AuditEvent {
                id: Uuid::now_v7(),
                event_type: "connection.session.disconnected".to_string(),
                actor_id: Some(user_id),
                actor_kind: "user".to_string(),
                target_type: Some("connection_session".to_string()),
                target_id: Some(session.id),
                metadata: json!({
                    "target_id": session.target_id.to_string(),
                    "protocol": session.protocol.as_str(),
                    "session_owner_id": session.user_id.to_string(),
                    "reason": "user_disconnect",
                }),
                created_at: Utc::now(),
            }
            .with_context(session_audit_context(
                &session,
                AuditOutcome::Succeeded,
                AuditEmitterKind::Api,
                request_id,
            ))?;
            self.audit_service.record_event(event).await?;

            log_connection_event(log_connection_event::Input {
                event: "connection.session.disconnected",
                session_id: Some(session.id.to_string()),
                host_id: Some(session.target_id.to_string()),
                user_id: Some(session.user_id.to_string()),
                protocol: Some(format!("{:?}", session.protocol)),
                status: Some(format!("{:?}", session.status)),
                correlation_id: None,
            });
            log_event(
                LogLevel::Info,
                "connection.session.disconnected",
                EventFields::default()
                    .with_operation("disconnect_session")
                    .with_resource("connection", session.id.to_string())
                    .with_status(format!("{:?}", session.status)),
            );
            metrics::record_connection_session_event(session.protocol.as_str(), "ended");
            Ok(session)
        })
        .await
    }

    /// Get connection metrics from proxy for an active session.
    /// Returns None if session not found, has no proxy, or metrics unavailable.
    pub async fn get_connection_metrics(
        &self,
        session_id: Uuid,
    ) -> Result<Option<ProxyMetricsSample>, AppError> {
        let Some(session) = self.repository.get_session(session_id).await? else {
            return Ok(None);
        };
        self.get_loaded_session_metrics(&session).await
    }

    /// Proxy metrics for a persisted session.
    ///
    /// A session that already ended is never probed: the proxy releases the
    /// connection, and every later poll for it can only answer "not found" —
    /// a failed external call the caller cannot use. Live sessions keep asking
    /// their own node as before; a proxy failure stays an `Err` and never
    /// changes session state.
    pub async fn get_loaded_session_metrics(
        &self,
        session: &ConnectionSession,
    ) -> Result<Option<ProxyMetricsSample>, AppError> {
        if !session.runtime_probe_applies() {
            return Ok(None);
        }
        let Some(proxy_id) = session.proxy_id else {
            return Ok(None);
        };
        let proxy_route = self.resolve_session_proxy_route(session).await?;
        let payload = self
            .proxy_client
            .get_metrics(
                proxy_id,
                proxy_route.proxy_base_url.as_deref(),
                proxy_route.credential.as_ref(),
            )
            .await?;
        Ok(Some(payload))
    }
}
