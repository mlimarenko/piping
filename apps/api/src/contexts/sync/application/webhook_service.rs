use std::sync::Arc;

use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use openssl::{hash::MessageDigest, memcmp, pkey::PKey, sign::Signer};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::commit_authorisation::{
    CommitPrincipal, PrincipalAuthority, PrincipalCommitAuthorisation,
};
use super::lock::DomainLease;
use crate::contexts::sync::domain::inventory_sync::normalize_netbox_id;
use crate::contexts::sync::domain::{
    ConflictMode, InboundWebhookEvent, InboundWebhookEventStatus, InventoryCommitAuthorisation,
    InventoryEntity, InventoryIdentity, LiveApplyOutcome, LiveEventAck, LocalInventoryCatalogView,
    MappingConfigDocument, MappingConfigurationStatus, MappingDirection, MappingTarget,
    SourceOperationalStatus, SourceRecord, SourceRuntimeErrorCode, live_entity_mapping,
};
use crate::contexts::sync::infrastructure::{
    MappingConfigurationRepository, ProviderRepository, SourceRuntimeRepository,
    WebhookEventRepository,
};
use piping_inventory_domain::audit::application::AuditRecorder;
use piping_inventory_domain::audit::domain::{AuditContext, AuditEvent, AuditOutcome};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::observability::{EventFields, LogLevel, log_event};
use redis::aio::ConnectionManager;

/// The default NetBox webhook body when no custom body template is configured.
#[derive(Debug, Deserialize)]
#[serde(transparent)]
pub struct NetboxWebhookPayload(NetboxWebhookWire);

impl utoipa::PartialSchema for NetboxWebhookPayload {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{
            AdditionalProperties, AllOfBuilder, AnyOfBuilder, ObjectBuilder,
        };

        let request_identity = ObjectBuilder::new().required("request").property(
            "request",
            ObjectBuilder::new()
                .additional_properties(Some(AdditionalProperties::FreeForm(true)))
                .required("id")
                .property("id", <String as utoipa::PartialSchema>::schema()),
        );
        let timestamp_identity = ObjectBuilder::new()
            .required("timestamp")
            .property("timestamp", <String as utoipa::PartialSchema>::schema());
        AllOfBuilder::new()
            .item(<NetboxWebhookWire as utoipa::PartialSchema>::schema())
            .item(
                AnyOfBuilder::new()
                    .item(request_identity)
                    .item(timestamp_identity),
            )
            .into()
    }
}

impl utoipa::ToSchema for NetboxWebhookPayload {
    fn schemas(
        schemas: &mut Vec<(
            String,
            utoipa::openapi::RefOr<utoipa::openapi::schema::Schema>,
        )>,
    ) {
        <NetboxWebhookWire as utoipa::ToSchema>::schemas(schemas);
    }
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct NetboxWebhookWire {
    pub event: String,
    /// Qualified NetBox object type, for example `dcim.site`.
    pub object_type: String,
    #[schema(additional_properties = true)]
    pub data: Map<String, Value>,
    pub request: Option<NetboxWebhookRequest>,
    /// Identifies the event together with its kind and object if there is no request ID.
    pub timestamp: Option<DateTime<Utc>>,
    pub snapshots: Option<Value>,
    /// Optional plugin context. It is not used for identity or authorization.
    pub context: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(transparent)]
pub struct NetboxWebhookRequest(NetboxWebhookRequestFields);

impl utoipa::PartialSchema for NetboxWebhookRequest {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::{
            RefOr,
            schema::{AdditionalProperties, Schema},
        };

        let RefOr::T(Schema::Object(mut schema)) =
            <NetboxWebhookRequestFields as utoipa::PartialSchema>::schema()
        else {
            unreachable!("NetboxWebhookRequestFields derives an object schema");
        };
        schema.additional_properties = Some(Box::new(AdditionalProperties::FreeForm(true)));
        RefOr::T(Schema::Object(schema))
    }
}

impl utoipa::ToSchema for NetboxWebhookRequest {}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
struct NetboxWebhookRequestFields {
    /// Upstream correlation only. The actor is the source's service principal.
    #[schema(pattern = r"\S")]
    pub id: Option<String>,
}

/// Reads the authoritative provider record for a live inbound event.
///
/// The event payload is not guaranteed to be the API representation, so
/// created/updated events read the record by id before any local write.
pub trait NetboxRecordReader: Send + Sync {
    fn read_record<'a>(
        &'a self,
        provider_id: Uuid,
        entity: InventoryEntity,
        external_id: &'a str,
    ) -> BoxFuture<
        'a,
        Result<
            Option<(
                SourceRecord,
                crate::integrations::netbox::registry::NetboxResourceDescriptor,
            )>,
            AppError,
        >,
    >;
}

pub struct WebhookService<RuntimeRepo, EventRepo, Catalog, Mappings, Reader, Audit>
where
    RuntimeRepo: SourceRuntimeRepository,
    EventRepo: WebhookEventRepository,
    Catalog: LocalInventoryCatalogView,
    Mappings: MappingConfigurationRepository,
    Reader: NetboxRecordReader,
    Audit: AuditRecorder,
{
    runtime: Arc<RuntimeRepo>,
    events: Arc<EventRepo>,
    catalog: Arc<Catalog>,
    mappings: Arc<Mappings>,
    reader: Arc<Reader>,
    audit: Arc<Audit>,
    redis: ConnectionManager,
}

impl<RuntimeRepo, EventRepo, Catalog, Mappings, Reader, Audit>
    WebhookService<RuntimeRepo, EventRepo, Catalog, Mappings, Reader, Audit>
where
    RuntimeRepo: SourceRuntimeRepository,
    EventRepo: WebhookEventRepository,
    Catalog: LocalInventoryCatalogView,
    Mappings: MappingConfigurationRepository,
    Reader: NetboxRecordReader,
    Audit: AuditRecorder,
{
    pub fn new(
        runtime: Arc<RuntimeRepo>,
        events: Arc<EventRepo>,
        catalog: Arc<Catalog>,
        mappings: Arc<Mappings>,
        reader: Arc<Reader>,
        audit: Arc<Audit>,
        redis: ConnectionManager,
    ) -> Self {
        Self {
            runtime,
            events,
            catalog,
            mappings,
            reader,
            audit,
            redis,
        }
    }

    pub fn verify_signature(
        &self,
        payload: &[u8],
        signature_header: &str,
        secret: &str,
    ) -> Result<(), AppError> {
        if secret.trim().is_empty() {
            return Err(AppError::Validation(
                "webhook_secret is required for NetBox webhook validation".to_string(),
            ));
        }
        let expected = compute_netbox_signature(payload, secret)?;
        let actual = signature_header.trim().to_ascii_lowercase();
        if expected.len() != actual.len() || !memcmp::eq(expected.as_bytes(), actual.as_bytes()) {
            return Err(AppError::Auth("Invalid webhook signature".to_string()));
        }
        Ok(())
    }

    /// Decode the signed bytes once for both echo detection and application.
    pub fn normalize_payload(
        &self,
        source_id: Uuid,
        raw_bytes: &[u8],
    ) -> Result<InboundWebhookEvent, AppError> {
        normalize_payload(source_id, raw_bytes)
    }

    pub async fn ingest_event<P: ProviderRepository>(
        &self,
        event: &InboundWebhookEvent,
        providers: &P,
        authority: Arc<dyn PrincipalAuthority>,
    ) -> Result<InboundWebhookEventStatus, AppError> {
        // Without a live mapping, journal the delivery without a writer lease.
        let Some(config) = self.live_mapping(event.source_id).await? else {
            return self.ingest_locked(event, None, providers, authority).await;
        };
        if config.source_domain_id.is_nil() {
            return Err(AppError::Validation(
                "webhook live mapping has no resolved source domain".into(),
            ));
        }
        // Contention is retryable and must not leave a durable dedup receipt.
        let lease = DomainLease::acquire(
            self.redis.clone(),
            config.source_domain_id,
            piping_inventory_domain::config::constants::SYNC_LOCK_TTL_SECONDS as usize,
        )
        .await?;
        lease
            .run(|lease| self.ingest_locked(event, Some((&config, lease)), providers, authority))
            .await
    }

    async fn ingest_locked<P: ProviderRepository>(
        &self,
        event: &InboundWebhookEvent,
        live: Option<(&MappingConfigDocument, Arc<DomainLease>)>,
        providers: &P,
        authority: Arc<dyn PrincipalAuthority>,
    ) -> Result<InboundWebhookEventStatus, AppError> {
        let receipt = match self
            .events
            .get_by_dedup_key(event.source_id, &event.dedup_key)
            .await?
        {
            Some(receipt) => Some(receipt),
            None => match self.events.create(event).await {
                Ok(()) => None,
                Err(AppError::Conflict(_)) => Some(
                    self.events
                        .get_by_dedup_key(event.source_id, &event.dedup_key)
                        .await?
                        .ok_or_else(|| {
                            AppError::Conflict("Webhook receipt changed during registration".into())
                        })?,
                ),
                Err(error) => return Err(error),
            },
        };
        let mut delivery = event.clone();
        if let Some(receipt) = receipt {
            if receipt.payload_hash != event.payload_hash {
                return Err(AppError::Conflict(
                    "Webhook deduplication key has a different payload".into(),
                ));
            }
            delivery.id = receipt.id;
            delivery.received_at = receipt.received_at;
            if matches!(
                receipt.status,
                InboundWebhookEventStatus::Applied
                    | InboundWebhookEventStatus::Ignored
                    | InboundWebhookEventStatus::Deduplicated
            ) {
                self.update_runtime_state(
                    event.source_id,
                    &InboundWebhookEventStatus::Deduplicated,
                    None,
                    None,
                )
                .await?;
                self.record_audit_event(
                    &delivery,
                    &InboundWebhookEventStatus::Deduplicated,
                    None,
                    None,
                )
                .await?;
                log_event(
                    LogLevel::Info,
                    "sync.webhook.inbound.deduplicated",
                    EventFields::default()
                        .with_operation("webhook_deduplicated")
                        .with_resource("provider", event.source_id.to_string())
                        .with_context("event_type", &event.event_type)
                        .with_context("model", &event.model),
                );
                return Ok(InboundWebhookEventStatus::Deduplicated);
            }
            // A journal row alone is not proof of application: lease loss or cancellation
            // can leave accepted/failed work whose inventory transaction rolled back.
            let stored = self
                .events
                .transition_status(
                    event.source_id,
                    delivery.id,
                    &[InboundWebhookEventStatus::Failed],
                    InboundWebhookEventStatus::Accepted,
                    None,
                )
                .await?;
            if matches!(
                stored,
                InboundWebhookEventStatus::Applied
                    | InboundWebhookEventStatus::Ignored
                    | InboundWebhookEventStatus::Deduplicated
            ) {
                return Ok(InboundWebhookEventStatus::Deduplicated);
            }
        }
        let event = &delivery;

        self.record_audit_event(event, &InboundWebhookEventStatus::Accepted, None, None)
            .await?;

        let apply = match self.apply_event(event, live, providers, authority).await {
            Ok(apply) => apply,
            Err(error) => {
                let error_message = error.to_string();
                let status = self
                    .events
                    .transition_status(
                        event.source_id,
                        event.id,
                        &[InboundWebhookEventStatus::Accepted],
                        InboundWebhookEventStatus::Failed,
                        Some(error_message.as_str()),
                    )
                    .await?;
                self.update_runtime_state(
                    event.source_id,
                    &status,
                    Some(SourceRuntimeErrorCode::WebhookApplyFailed),
                    Some(error_message.as_str()),
                )
                .await?;
                self.record_audit_event(event, &status, None, Some(error_message.as_str()))
                    .await?;
                log_event(
                    LogLevel::Error,
                    "sync.webhook.inbound.failed",
                    EventFields::default()
                        .with_operation("webhook_process")
                        .with_resource("provider", event.source_id.to_string())
                        .with_context("event_type", &event.event_type)
                        .with_context("model", &event.model)
                        .with_context("outcome", "failed")
                        .with_context("error", error_message),
                );
                if matches!(
                    status,
                    InboundWebhookEventStatus::Applied
                        | InboundWebhookEventStatus::Ignored
                        | InboundWebhookEventStatus::Deduplicated
                ) {
                    return Ok(status);
                }
                return Err(error);
            }
        };

        let (mut status, journal_committed, actor) = match apply {
            LiveApply::Applied(actor) => (InboundWebhookEventStatus::Applied, true, Some(actor)),
            LiveApply::Unacked(status) => (status, false, None),
            LiveApply::Terminal(status) => (status, true, None),
        };
        // The native effect transaction commits its own journal state; only
        // outcomes that never reached that transaction are written here.
        if !journal_committed {
            status = self
                .events
                .transition_status(
                    event.source_id,
                    event.id,
                    &[InboundWebhookEventStatus::Accepted],
                    status,
                    None,
                )
                .await?;
        }
        self.update_runtime_state(event.source_id, &status, None, None)
            .await?;
        self.record_audit_event(event, &status, actor, None).await?;
        log_event(
            LogLevel::Info,
            "sync.webhook.inbound.processed",
            EventFields::default()
                .with_operation("webhook_process")
                .with_resource("provider", event.source_id.to_string())
                .with_context("event_type", &event.event_type)
                .with_context("model", &event.model)
                .with_context("outcome", status_to_string(&status)),
        );

        Ok(status)
    }

    pub async fn mark_signature_failure(
        &self,
        source_id: Uuid,
        error: &str,
    ) -> Result<(), AppError> {
        self.update_runtime_state(
            source_id,
            &InboundWebhookEventStatus::Failed,
            Some(SourceRuntimeErrorCode::WebhookInvalidSignature),
            Some(error),
        )
        .await
    }

    async fn update_runtime_state(
        &self,
        source_id: Uuid,
        status: &InboundWebhookEventStatus,
        error_code: Option<SourceRuntimeErrorCode>,
        error: Option<&str>,
    ) -> Result<(), AppError> {
        let mut runtime = match self.runtime.get_by_source_id(source_id).await? {
            Some(runtime) => runtime,
            None => return Ok(()),
        };
        runtime.webhook_last_received_at = Some(Utc::now());
        if *status == InboundWebhookEventStatus::Failed {
            runtime.operational_status = SourceOperationalStatus::Degraded;
            runtime.last_error_code =
                Some(error_code.unwrap_or(SourceRuntimeErrorCode::WebhookApplyFailed));
            runtime.last_error_message = error.map(ToString::to_string);
        } else {
            if runtime.operational_status == SourceOperationalStatus::Degraded {
                runtime.operational_status = SourceOperationalStatus::Ready;
            }
            runtime.last_error_code = None;
            runtime.last_error_message = None;
        }
        runtime.updated_at = Utc::now();
        self.runtime.upsert(&runtime).await
    }

    async fn record_audit_event(
        &self,
        event: &InboundWebhookEvent,
        status: &InboundWebhookEventStatus,
        actor: Option<Uuid>,
        error: Option<&str>,
    ) -> Result<(), AppError> {
        let outcome = match status {
            InboundWebhookEventStatus::Applied => AuditOutcome::Succeeded,
            InboundWebhookEventStatus::Failed => AuditOutcome::Failed,
            InboundWebhookEventStatus::Ignored | InboundWebhookEventStatus::Deduplicated => {
                AuditOutcome::NotApplicable
            }
            InboundWebhookEventStatus::Accepted => AuditOutcome::Unknown,
        };
        let mut context = AuditContext::api(outcome, None);
        context.correlation.causation_id = Some(event.id);
        let audit_event = AuditEvent {
            id: Uuid::now_v7(),
            event_type: format!("sync.webhook.inbound.{}", status_to_string(status)),
            actor_id: actor,
            actor_kind: if actor.is_some() {
                "service_principal"
            } else {
                "webhook"
            }
            .into(),
            target_type: Some("sync_provider".to_string()),
            target_id: Some(event.source_id),
            metadata: json!({
                "source_id": event.source_id.to_string(),
                "inbound_event_id": event.id.to_string(),
                "dedup_key": event.dedup_key,
                "event_type": event.event_type,
                "model": event.model,
                "request_id": event.request_id,
                "status": status_to_string(status),
                "error": error,
            }),
            created_at: Utc::now(),
        }
        .with_context(context)?;
        self.audit.record_event(audit_event).await
    }

    async fn apply_event<P: ProviderRepository>(
        &self,
        event: &InboundWebhookEvent,
        live: Option<(&MappingConfigDocument, Arc<DomainLease>)>,
        providers: &P,
        authority: Arc<dyn PrincipalAuthority>,
    ) -> Result<LiveApply, AppError> {
        if !matches!(event.event_type.as_str(), "created" | "updated" | "deleted") {
            return Ok(LiveApply::Unacked(InboundWebhookEventStatus::Ignored));
        }
        let Some((config, lease)) = live else {
            return Ok(LiveApply::Unacked(InboundWebhookEventStatus::Ignored));
        };
        let Some((entity, _mapping)) = live_entity_mapping(config, &event.model) else {
            return Ok(LiveApply::Unacked(InboundWebhookEventStatus::Ignored));
        };
        if config.conflict_mode != ConflictMode::SourceWins {
            return Err(AppError::Validation(format!(
                "live inbound events require source_wins conflict mode; the active mapping uses {}",
                config.conflict_mode.as_str()
            )));
        }
        let identity = InventoryIdentity {
            domain_id: config.source_domain_id,
            entity,
            external_id: event.external_id.clone().ok_or_else(|| {
                AppError::Validation("NetBox id must be a positive integer".into())
            })?,
        };
        let service_principal_id = providers
            .domain_principal(event.source_id, config.source_domain_id, Some(true))
            .await?
            .ok_or_else(|| {
                AppError::Forbidden(
                    "Enabled provider has no principal for the mapping domain".into(),
                )
            })?;
        let authorisation: Arc<dyn InventoryCommitAuthorisation> =
            Arc::new(PrincipalCommitAuthorisation::new(
                lease,
                authority,
                CommitPrincipal::InventorySource {
                    service_principal_id,
                    domain_id: config.source_domain_id,
                },
            ));
        authorisation.ensure_owned().await?;
        let ack = LiveEventAck {
            event_id: event.id,
            source_id: event.source_id,
        };
        let outcome = if event.event_type == "deleted" {
            self.catalog
                .delete_live_record(config, &identity, authorisation, ack)
                .await?
        } else {
            let loaded = self
                .reader
                .read_record(event.source_id, entity, &identity.external_id)
                .await?
                .ok_or_else(|| {
                    AppError::NotFound(format!(
                        "NetBox {} {} is not available for live apply",
                        entity.source_key(),
                        identity.external_id
                    ))
                })?;
            let (record, schema) = loaded;
            self.catalog
                .apply_live_record(config, &record, &schema, authorisation, ack)
                .await?
        };
        match outcome {
            LiveApplyOutcome::Applied => Ok(LiveApply::Applied(service_principal_id)),
            LiveApplyOutcome::Absent => Ok(LiveApply::Terminal(InboundWebhookEventStatus::Ignored)),
            LiveApplyOutcome::Terminal(status) => Ok(LiveApply::Terminal(status)),
            LiveApplyOutcome::Held { conflict_id } => Err(AppError::Conflict(format!(
                "live_conflict_requires_resolution:{conflict_id}"
            ))),
        }
    }

    /// The active bidirectional local-inventory mapping of the provider.
    ///
    /// An event outside such a mapping has no live contract and is ignored;
    /// a pull-only source keeps its existing read-only semantics.
    async fn live_mapping(
        &self,
        provider_id: Uuid,
    ) -> Result<Option<MappingConfigDocument>, AppError> {
        let active = self
            .mappings
            .get_active_for_provider_pair(provider_id, MappingTarget::LocalInventory)
            .await?
            .filter(|config| {
                config.status == MappingConfigurationStatus::Active
                    && config.direction == MappingDirection::Bidirectional
            });
        let Some(active) = active else {
            return Ok(None);
        };
        let document = self
            .mappings
            .get_document(active.logical_id, active.version_id)
            .await?
            .ok_or_else(|| {
                AppError::NotFound("mapping configuration document not found".to_string())
            })?;
        Ok(Some(document))
    }
}

fn normalize_payload(source_id: Uuid, raw_bytes: &[u8]) -> Result<InboundWebhookEvent, AppError> {
    let NetboxWebhookPayload(wire) =
        serde_json::from_slice(raw_bytes).map_err(AppError::ValidationJson)?;
    let model = wire.object_type;
    if !model
        .split_once('.')
        .is_some_and(|(app, name)| !app.is_empty() && !name.is_empty() && !name.contains('.'))
    {
        return Err(AppError::Validation(
            "NetBox object_type must be a qualified app_label.model".into(),
        ));
    }
    let event_type = wire.event;
    let request_id = wire.request.and_then(|request| request.0.id);
    // An unsupported event can be journalled without an inventory identity.
    // Only a canonical NetBox ID can acknowledge an echo or enter live apply.
    let external_id = wire
        .data
        .get("id")
        .and_then(|id| normalize_netbox_id(id).ok());
    let resource_id = external_id.as_deref().unwrap_or("none");
    let dedup_key = if let Some(id) = request_id.as_deref() {
        if id.trim().is_empty() {
            return Err(AppError::Validation("Empty NetBox request id".into()));
        }
        format!("{id}:{event_type}:{model}:{resource_id}")
    } else {
        let timestamp = wire.timestamp.ok_or_else(|| {
            AppError::Validation("NetBox delivery needs request.id or timestamp".into())
        })?;
        // Use the upstream event stamp, not time of receipt or a data digest:
        // changed contents under the same identity must still conflict.
        let stamped = serde_json::to_vec(&(timestamp, &event_type, &model, &resource_id))
            .map_err(AppError::ValidationJson)?;
        format!("stamped@{}", sha256_hex(&stamped))
    };
    Ok(InboundWebhookEvent {
        id: Uuid::now_v7(),
        source_id,
        dedup_key,
        event_type,
        model,
        request_id,
        status: InboundWebhookEventStatus::Accepted,
        payload_hash: sha256_hex(raw_bytes),
        external_id,
        received_at: Utc::now(),
        processed_at: None,
        last_error: None,
    })
}

fn compute_netbox_signature(payload: &[u8], secret: &str) -> Result<String, AppError> {
    let key = PKey::hmac(secret.as_bytes())
        .map_err(|error| AppError::Auth(format!("Invalid webhook secret: {}", error)))?;
    let mut signer = Signer::new(MessageDigest::sha512(), &key).map_err(|error| {
        AppError::Auth(format!(
            "Failed to initialize signature verifier: {}",
            error
        ))
    })?;
    signer
        .update(payload)
        .map_err(|error| AppError::Auth(format!("Failed to process webhook payload: {}", error)))?;
    let signature = signer.sign_to_vec().map_err(|error| {
        AppError::Auth(format!("Failed to compute webhook signature: {}", error))
    })?;
    Ok(signature
        .iter()
        .map(|byte| format!("{:02x}", byte))
        .collect())
}

/// Whether the inbound journal state was already committed by the native effect
/// transaction or still needs this service to write it.
enum LiveApply {
    Applied(Uuid),
    Unacked(InboundWebhookEventStatus),
    Terminal(InboundWebhookEventStatus),
}

fn status_to_string(status: &InboundWebhookEventStatus) -> &'static str {
    status.as_str()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_hex_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn default_netbox_payload_uses_qualified_type_and_nested_request() {
        let raw = br#"{
            "event":"created","object_type":"ipam.prefix","data":{"id":1},
            "request":{"id":"bc1a0676-ee6f-4db7-87b1-9c6e90e5fdd6","method":"POST","GET":{}},
            "timestamp":"2026-02-11T12:00:00Z","snapshots":{},"context":{"plugin":true}
        }"#;
        let source_id = Uuid::now_v7();
        let event = normalize_payload(source_id, raw).expect("default NetBox envelope");
        assert_eq!(event.source_id, source_id);
        assert_eq!(event.event_type, "created");
        assert_eq!(event.model, "ipam.prefix");
        assert_eq!(event.external_id.as_deref(), Some("1"));
        assert_eq!(
            event.request_id.as_deref(),
            Some("bc1a0676-ee6f-4db7-87b1-9c6e90e5fdd6")
        );
        assert_eq!(
            event.dedup_key,
            "bc1a0676-ee6f-4db7-87b1-9c6e90e5fdd6:created:ipam.prefix:1"
        );
        assert_eq!(event.payload_hash, sha256_hex(raw));
    }

    #[test]
    fn requestless_deliveries_use_the_upstream_stamp_not_a_fabricated_request() {
        let raw = json!({"event":"updated","object_type":"dcim.site","data":{"id":12},
            "timestamp":"2026-02-11T12:00:00Z"});
        let source = Uuid::now_v7();
        let decode = |body: &Value| {
            normalize_payload(
                source,
                &serde_json::to_vec(body).expect("serialize webhook"),
            )
        };
        let original = decode(&raw).expect("requestless delivery");
        assert_eq!(original.request_id, None);
        assert_eq!(
            decode(&raw).expect("redelivery").dedup_key,
            original.dedup_key
        );
        let mut changed = raw;
        changed["request"] = json!({ "id": null });
        changed["data"]["id"] = json!("012");
        changed["timestamp"] = json!("2026-02-11T13:00:00+01:00");
        let conflicting = decode(&changed).expect("same event identity");
        assert_eq!(conflicting.request_id, None);
        assert_eq!(conflicting.external_id, original.external_id);
        assert_eq!(conflicting.dedup_key, original.dedup_key);
        assert_ne!(conflicting.payload_hash, original.payload_hash);
        changed["timestamp"] = json!("2026-02-11T12:00:01Z");
        assert_ne!(
            decode(&changed).expect("later event").dedup_key,
            original.dedup_key
        );
        changed
            .as_object_mut()
            .expect("JSON object")
            .remove("timestamp");
        assert!(decode(&changed).is_err());
    }

    #[test]
    fn webhook_does_not_guess_an_object_namespace() {
        let source = Uuid::now_v7();
        for raw in [
            br#"{"event":"created","model":"dcim.site","data":{"id":1}}"#.as_slice(),
            br#"{"event":"created","object_type":"site","data":{"id":1}}"#,
            br#"{"event":"created","object_type":"ipam.prefix","model":"dcim.site","data":{"id":1}}"#,
            br#"{"event":"created","object_type":"dcim.site","request_id":"old","data":{"id":1}}"#,
        ] {
            assert!(normalize_payload(source, raw).is_err());
        }
    }

    #[test]
    fn payload_hash_is_of_raw_bytes_not_re_serialised_json() {
        let raw_with_space =
            br#"{ "event": "updated", "object_type": "dcim.site", "request":{"id":"b448861e-cdc4-4236-b505-dab369feee18"}, "data": {"id":2,"name":"y"} }"#;
        let parsed: Value =
            serde_json::from_slice(raw_with_space).expect("fixture payload should parse");

        let event =
            normalize_payload(Uuid::now_v7(), raw_with_space).expect("payload should normalize");

        let hash_of_raw = sha256_hex(raw_with_space);
        let hash_of_reserialised = sha256_hex(parsed.to_string().as_bytes());
        assert_eq!(event.payload_hash, hash_of_raw);
        assert_ne!(
            hash_of_raw, hash_of_reserialised,
            "raw-byte hash and re-serialised hash should differ for non-canonical JSON"
        );
    }
}
