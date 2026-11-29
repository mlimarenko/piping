//! Outbound webhook delivery on domain events.
//!
//! The dispatcher is the fan-out target of the audit sink: for every recorded
//! [`AuditEvent`] it finds enabled subscriptions matching the event's
//! `event_type`, evaluates each subscription's optional condition set against
//! the projected event payload, and delivers a signed POST to matching targets.
//!
//! Delivery is best-effort: it runs in a spawned task off the audit/request
//! path, applies an SSRF guard with the validated DNS answers pinned to the HTTP
//! client, bounded retries, and records the final outcome via the repository. A
//! failure here never propagates back to audit recording.
//!
//! The delivered body is an explicit projection, not `AuditEvent`'s
//! serialization: webhook rights are not audit-read rights, so metadata goes
//! through the canonical audit read projection and conditions are evaluated
//! against the same projected payload.

use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Value, json};
use uuid::Uuid;

use piping_inventory_domain::audit::application::AuditEventFanout;
use piping_inventory_domain::audit::domain::AuditEvent;
use piping_inventory_domain::audit::domain::safe_projection::project_metadata;
use piping_inventory_domain::shared::ssrf::check_ssrf_and_pin;
use crate::contexts::sync::application::webhook_conditions::ConditionSet;
use crate::contexts::sync::application::webhook_subscription_service::{
    compute_hmac_sha256, pinned_ssrf_safe_client,
};
use crate::contexts::sync::infrastructure::persistence::repositories::webhook_subscription_repository::{
    SqlxWebhookSubscriptionRepository, UpdateWebhookFired, WebhookSubscription,
};
use piping_inventory_domain::observability::{EventFields, log_error_event};
use piping_inventory_domain::observability::metrics::{self, ExternalTarget};

const DELIVERY_TIMEOUT_SECS: u64 = 10;
const MAX_ATTEMPTS: u32 = 3;
const BASE_BACKOFF_MS: u64 = 200;

const DISPATCH_EVENT: &str = "sync.webhook.dispatch";
const DELIVERY_EVENT: &str = "sync.webhook.delivery";

/// Delivers outbound webhooks for domain events.
#[derive(Clone)]
pub struct WebhookDispatcher {
    repository: SqlxWebhookSubscriptionRepository,
}

impl WebhookDispatcher {
    #[must_use]
    pub fn new(repository: SqlxWebhookSubscriptionRepository) -> Self {
        Self { repository }
    }

    /// Best-effort fan-out for a single domain event.
    ///
    /// Fetches enabled subscriptions matching `event.event_type`, filters by
    /// each subscription's condition set, and delivers to matching targets.
    /// All errors are logged, never returned, so audit recording is never
    /// affected.
    async fn dispatch(&self, event: &AuditEvent) {
        let subscriptions = match self
            .repository
            .list_enabled_for_event_type(&event.event_type)
            .await
        {
            Ok(subs) => subs,
            Err(error) => {
                log_error_event(
                    DISPATCH_EVENT,
                    "webhook_subscription_lookup_failed",
                    error.to_string(),
                    EventFields::default().with_operation(event.event_type.clone()),
                );
                return;
            }
        };
        if subscriptions.is_empty() {
            return;
        }

        let payload = outbound_event_payload(event);

        for subscription in subscriptions {
            if !condition_matches(&subscription, &payload) {
                continue;
            }
            let repository = self.repository.clone();
            let payload = payload.clone();
            tokio::spawn(async move {
                deliver_with_retries(&repository, subscription, payload).await;
            });
        }
    }
}

#[async_trait]
impl AuditEventFanout for WebhookDispatcher {
    async fn on_event(&self, event: &AuditEvent) {
        self.dispatch(event).await;
    }
}

/// The outbound body for one audit event.
///
/// This is the delivered envelope, built explicitly rather than by serializing
/// [`AuditEvent`]: `metadata` is replaced by the canonical audit read projection
/// so a webhook receiver sees exactly what an `AUDIT_EVENT` reader may see.
/// Webhook rights are not audit-read rights, so raw metadata must never leave
/// through this path. A field added to `AuditEvent` later is not forwarded until
/// it is deliberately added here.
fn outbound_event_payload(event: &AuditEvent) -> Value {
    json!({
        "id": event.id,
        "event_type": event.event_type,
        "actor_id": event.actor_id,
        "actor_kind": event.actor_kind,
        "target_type": event.target_type,
        "target_id": event.target_id,
        "metadata": project_metadata(&event.event_type, &event.metadata),
        "created_at": event.created_at,
    })
}

/// Evaluate a subscription's condition set against the event JSON.
/// No conditions (`None`) always matches. Malformed stored conditions are
/// treated as "do not match" and logged (validation should have rejected them
/// on write, so this is defensive only).
///
/// `payload` is the projected payload, so conditions can only observe fields
/// the receiver is allowed to see.
fn condition_matches(subscription: &WebhookSubscription, payload: &Value) -> bool {
    let Some(raw) = &subscription.conditions else {
        return true;
    };
    match ConditionSet::parse(raw) {
        Ok(set) => set.evaluate(payload),
        Err(error) => {
            log_error_event(
                DISPATCH_EVENT,
                "webhook_conditions_invalid",
                error.to_string(),
                EventFields::default().with_resource("webhook", subscription.id.to_string()),
            );
            false
        }
    }
}

async fn deliver_with_retries(
    repository: &SqlxWebhookSubscriptionRepository,
    subscription: WebhookSubscription,
    payload: Value,
) {
    // SSRF guard before any network call: resolve once, verify every answer,
    // and keep that resolution for the client below. Blocking operates on the
    // pinned addresses, so a second DNS answer cannot bypass it.
    let (pinned_host, pinned_addrs) = match check_ssrf_and_pin(&subscription.target_url).await {
        Ok(resolution) => resolution,
        Err(error) => {
            record_outcome(repository, subscription.id, 0, Some(error.to_string())).await;
            return;
        }
    };

    let body_str = match serde_json::to_string(&payload) {
        Ok(s) => s,
        Err(error) => {
            record_outcome(repository, subscription.id, 0, Some(error.to_string())).await;
            return;
        }
    };

    let client = match pinned_ssrf_safe_client(DELIVERY_TIMEOUT_SECS, &pinned_host, &pinned_addrs) {
        Ok(client) => client,
        Err(error) => {
            record_outcome(repository, subscription.id, 0, Some(error.to_string())).await;
            return;
        }
    };
    let mut last_status: u16 = 0;
    let mut last_error: Option<String> = Some("not attempted".to_string());

    for attempt in 1..=MAX_ATTEMPTS {
        let (status, error) = deliver_once(&client, &subscription, &body_str).await;
        last_status = status;
        last_error = error;

        if last_error.is_none() {
            break;
        }
        if attempt < MAX_ATTEMPTS {
            // Linear-ish backoff: BASE * attempt.
            tokio::time::sleep(Duration::from_millis(BASE_BACKOFF_MS * u64::from(attempt))).await;
        }
    }

    if let Some(err) = &last_error {
        log_error_event(
            DELIVERY_EVENT,
            "webhook_delivery_failed",
            err.clone(),
            EventFields::default()
                .with_resource("webhook", subscription.id.to_string())
                .with_status(last_status.to_string()),
        );
    }

    record_outcome(repository, subscription.id, last_status, last_error).await;
}

/// Perform a single signed POST. Returns `(http_status, error)` where a `None`
/// error means a 2xx response.
async fn deliver_once(
    client: &reqwest::Client,
    subscription: &WebhookSubscription,
    body_str: &str,
) -> (u16, Option<String>) {
    let mut call = metrics::start_external_call(ExternalTarget::Webhook, "deliver");
    let timestamp_unix = Utc::now().timestamp();
    let nonce = Uuid::now_v7();
    let mut request = client
        .post(&subscription.target_url)
        .header("Content-Type", "application/json")
        .header("X-Piping-Timestamp", timestamp_unix.to_string())
        .header("X-Piping-Nonce", nonce.to_string())
        .body(body_str.as_bytes().to_vec());

    if let Some(secret) = &subscription.secret {
        // Signing string format: "<unix_seconds>.<body>" (matches test-fire).
        let signing_string = format!("{timestamp_unix}.{body_str}");
        let signature = compute_hmac_sha256(secret, signing_string.as_bytes());
        request = request.header("X-Piping-Signature", format!("sha256={signature}"));
    }

    match request.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            if (200..300).contains(&status) {
                call.succeeded();
                (status, None)
            } else {
                (status, Some(format!("HTTP {status}")))
            }
        }
        Err(error) => (0, Some(error.to_string())),
    }
}

async fn record_outcome(
    repository: &SqlxWebhookSubscriptionRepository,
    id: Uuid,
    status: u16,
    error: Option<String>,
) {
    if let Err(err) = repository
        .update_fired(
            id,
            &UpdateWebhookFired {
                last_status: i32::from(status),
                last_error: error,
                last_fired_at: Utc::now(),
            },
        )
        .await
    {
        log_error_event(
            DELIVERY_EVENT,
            "webhook_outcome_persist_failed",
            err.to_string(),
            EventFields::default().with_resource("webhook", id.to_string()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event_with_metadata(metadata: Value) -> AuditEvent {
        AuditEvent {
            id: Uuid::nil(),
            event_type: "connection.session.created".to_string(),
            actor_id: Some(Uuid::nil()),
            actor_kind: "user".to_string(),
            target_type: Some("connection_session".to_string()),
            target_id: Some(Uuid::nil()),
            metadata,
            created_at: Utc::now(),
        }
    }

    fn subscription(conditions: Option<Value>) -> WebhookSubscription {
        WebhookSubscription {
            id: Uuid::nil(),
            name: "test".to_string(),
            target_url: "https://example.com/hook".to_string(),
            secret: None,
            event_types: vec!["connection.session.created".to_string()],
            enabled: true,
            conditions,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            last_fired_at: None,
            last_status: None,
            last_error: None,
        }
    }

    #[test]
    fn outbound_payload_keeps_the_event_envelope() {
        let payload = outbound_event_payload(&event_with_metadata(Value::Null));
        let mut keys: Vec<&str> = payload
            .as_object()
            .expect("envelope is a JSON object")
            .keys()
            .map(|key| key.as_str())
            .collect();
        keys.sort_unstable();

        assert_eq!(
            keys,
            [
                "actor_id",
                "actor_kind",
                "created_at",
                "event_type",
                "id",
                "metadata",
                "target_id",
                "target_type",
            ]
        );
        assert_eq!(payload["event_type"], "connection.session.created");
        assert_eq!(payload["metadata"], json!({ "_omitted": false }));
    }

    #[test]
    fn outbound_payload_projects_metadata_instead_of_exporting_it_raw() {
        let raw = "raw-credential-material";
        let event = event_with_metadata(json!({
            "protocol": "ssh",
            "password": raw,
            "nested": { "credential": raw },
        }));

        let payload = outbound_event_payload(&event);
        let body = serde_json::to_string(&payload).expect("payload serializes");

        assert!(!body.contains(raw));
        assert!(!body.contains("password"));
        assert_eq!(
            payload["metadata"],
            json!({ "protocol": "ssh", "_omitted": true })
        );
    }

    #[test]
    fn conditions_observe_only_the_projected_payload() {
        let payload = outbound_event_payload(&event_with_metadata(json!({
            "name": "prod-tenant",
        })));

        let raw_metadata_condition = subscription(Some(json!({
            "and": [{ "attr": "metadata.name", "op": "eq", "value": "prod-tenant" }]
        })));
        assert!(!condition_matches(&raw_metadata_condition, &payload));

        let projected_condition = subscription(Some(json!({
            "and": [{ "attr": "event_type", "op": "eq", "value": "connection.session.created" }]
        })));
        assert!(condition_matches(&projected_condition, &payload));
    }
}
