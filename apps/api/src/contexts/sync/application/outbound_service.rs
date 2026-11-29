use super::conflict_resolution::site_keep_local_for_event;
use super::lock::{DomainLease, DomainLeaseError};
use super::{CommitPrincipal, PrincipalAuthority, PrincipalCommitAuthorisation};
use redis::aio::ConnectionManager;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::contexts::sync::domain::capture::{CaptureDestination, CapturedChange};
use crate::contexts::sync::domain::live_decision::{
    Baseline, LiveRecordPlan, Presence, RecordDecision, field_fingerprint, observations_equal,
    observe_mapped_fields, plan_mapped_record,
};
use crate::contexts::sync::domain::{
    AccessGrant, CapabilityGrant, InventoryBinding, InventoryCommitAuthorisation,
    InventoryCommitOperation, InventoryEntity, InventoryIdentity, LiveProjection,
    LocalInventoryCatalogView, MappingConfigDocument, MappingRef, OutboundBindingChange,
    OutboundEvent, OutboundEventCounters, OutboundEventStatus, Provider, ProviderType,
    RemoteLiveProjection, SYNC_PROVIDER_CONSUMER_TYPE, SourceEntity, SourceOperation,
    SourceOperationalStatus, SourceRecord, SourceRuntimeErrorCode, credential_grant_for,
};
use crate::contexts::sync::infrastructure::persistence::MappingConfigurationRepository;
use crate::contexts::sync::infrastructure::persistence::capture::pending_native_modified_at;
use crate::contexts::sync::infrastructure::persistence::live_state;
use crate::contexts::sync::infrastructure::persistence::local_inventory_target::{
    begin_domain_transaction, bound_object_attributes, captured_delete_attributes, find_binding,
    live_projection, lock_live_configuration,
};
use crate::contexts::sync::infrastructure::providers::{
    catalogue_from_registry, record_from_value,
};
use crate::contexts::sync::infrastructure::{
    OutboundEventRepository, ProviderRepository, SourceRuntimeRepository,
};
use crate::integrations::netbox::{
    NetboxClient, NetboxPrecondition, NetboxRepository, NetboxRequestError, NetboxResourceRegistry,
    NetboxSchemaProvider,
};
use piping_inventory_domain::access_control::domain::Action;
use piping_inventory_domain::config::NetboxConfig;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::observability::{EventFields, LogLevel, log_event};
use piping_inventory_domain::secrets::domain::ResolvedCredential;
use piping_inventory_domain::secrets::infrastructure::SecretRepository;
use sqlx::Row;

/// Worker tuning for [`OutboundService`]: batch size and retry policy.
pub struct OutboundWorkerConfig {
    pub worker_batch_size: usize,
    pub retry_max_attempts: i32,
    pub retry_backoff_ms: i64,
}

enum CaptureDispatch {
    Dispatched,
    Retained,
    HandledElsewhere,
}

#[derive(Serialize, Deserialize)]
struct SiteDeletePreimage {
    tenant_id: Option<Uuid>,
    status: String,
}

#[derive(Serialize, Deserialize)]
struct CapturedSiteDelete {
    external_id: String,
    preimage: SiteDeletePreimage,
}

const SITE_UPDATE_RECONCILIATION_REQUIRED: &str =
    "SITE_UPDATE_RECONCILIATION_REQUIRED: a conditional PATCH may have been attempted";

pub struct OutboundServiceDeps<PRepo, EventRepo, RuntimeRepo, SecretRepo> {
    pub providers: Arc<PRepo>,
    pub outbox: Arc<EventRepo>,
    pub runtime: Arc<RuntimeRepo>,
    pub secret_repository: Arc<SecretRepo>,
    pub catalog: Arc<dyn LocalInventoryCatalogView>,
    pub capture:
        Arc<crate::contexts::sync::infrastructure::persistence::SqlxCapturedChangeRepository>,
    pub mappings:
        Arc<crate::contexts::sync::infrastructure::persistence::SqlxMappingConfigurationRepository>,
    pub pool: sqlx::PgPool,
    pub redis: ConnectionManager,
    pub principal_authority: Arc<dyn PrincipalAuthority>,
}

pub struct OutboundService<PRepo, EventRepo, RuntimeRepo, SecretRepo>
where
    PRepo: ProviderRepository,
    EventRepo: OutboundEventRepository,
    RuntimeRepo: SourceRuntimeRepository,
    SecretRepo: SecretRepository,
{
    providers: Arc<PRepo>,
    outbox: Arc<EventRepo>,
    runtime: Arc<RuntimeRepo>,
    secret_repository: Arc<SecretRepo>,
    worker_batch_size: usize,
    retry_max_attempts: i32,
    retry_backoff_ms: i64,
    catalog: Arc<dyn LocalInventoryCatalogView>,
    capture: Arc<crate::contexts::sync::infrastructure::persistence::SqlxCapturedChangeRepository>,
    mappings:
        Arc<crate::contexts::sync::infrastructure::persistence::SqlxMappingConfigurationRepository>,
    pool: sqlx::PgPool,
    redis: ConnectionManager,
    principal_authority: Arc<dyn PrincipalAuthority>,
}

impl<PRepo, EventRepo, RuntimeRepo, SecretRepo>
    OutboundService<PRepo, EventRepo, RuntimeRepo, SecretRepo>
where
    PRepo: ProviderRepository,
    EventRepo: OutboundEventRepository,
    RuntimeRepo: SourceRuntimeRepository,
    SecretRepo: SecretRepository,
{
    pub fn new(
        deps: OutboundServiceDeps<PRepo, EventRepo, RuntimeRepo, SecretRepo>,
        config: OutboundWorkerConfig,
    ) -> Self {
        Self {
            providers: deps.providers,
            outbox: deps.outbox,
            runtime: deps.runtime,
            secret_repository: deps.secret_repository,
            worker_batch_size: config.worker_batch_size.max(1),
            retry_max_attempts: config.retry_max_attempts.max(1),
            retry_backoff_ms: config.retry_backoff_ms.max(1),
            catalog: deps.catalog,
            capture: deps.capture,
            mappings: deps.mappings,
            pool: deps.pool,
            redis: deps.redis,
            principal_authority: deps.principal_authority,
        }
    }

    pub async fn enqueue(&self, event: &OutboundEvent) -> Result<(), AppError> {
        self.outbox.enqueue(event).await
    }

    /// Turn captured native CREATE/UPDATE changes into pinned outbound signals.
    /// Each capture commits its outbox row, durable generation/time and capture
    /// acknowledgement in one domain-locked transaction. DELETE captures are
    /// left to the guarded pending-deletion lifecycle.
    pub async fn dispatch_capture_batch(&self, limit: usize) -> Result<usize, AppError> {
        let limit = if limit == 0 {
            self.worker_batch_size
        } else {
            limit.min(self.worker_batch_size)
        };
        let candidates = {
            let mut connection = self.pool.acquire().await?;
            self.capture
                .list_dispatch_candidates(&mut connection, limit as i64, &[])
                .await?
        };
        let mut dispatched = 0usize;
        for candidate in candidates {
            match self.dispatch_captured_change(&candidate).await? {
                CaptureDispatch::Dispatched => dispatched += 1,
                CaptureDispatch::Retained | CaptureDispatch::HandledElsewhere => {}
            }
        }
        Ok(dispatched)
    }

    async fn dispatch_captured_change(
        &self,
        candidate: &CapturedChange,
    ) -> Result<CaptureDispatch, AppError> {
        let Some(entity) = candidate.entity() else {
            return Ok(CaptureDispatch::Retained);
        };
        if !candidate.is_relevant() || entity.meta().is_none() {
            return Ok(CaptureDispatch::Retained);
        }
        let destination = self
            .probe_capture_destination(entity, candidate.local_id)
            .await?;
        let CaptureDestination::Ready {
            provider_id,
            mapping,
        } = destination
        else {
            return Ok(CaptureDispatch::Retained);
        };
        let provider = match self.providers.get_by_id(provider_id).await? {
            Some(provider) => provider,
            None => return Ok(CaptureDispatch::Retained),
        };
        let mut transaction = begin_domain_transaction(&self.pool, provider.domain_id).await?;
        let result = self
            .pin_captured_change(&mut transaction, candidate.id, entity, &provider, &mapping)
            .await;
        match result {
            Ok(outcome) => {
                transaction.commit().await?;
                Ok(outcome)
            }
            Err(error) => {
                transaction.rollback().await?;
                Err(error)
            }
        }
    }

    async fn probe_capture_destination(
        &self,
        entity: InventoryEntity,
        local_id: Uuid,
    ) -> Result<CaptureDestination, AppError> {
        let mut probe = self.pool.begin().await?;
        let destination = self
            .capture
            .resolve_destination(&mut probe, entity, local_id)
            .await;
        probe.rollback().await?;
        destination
    }

    async fn pin_captured_change(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        capture_id: Uuid,
        entity: InventoryEntity,
        provider: &Provider,
        expected_mapping: &MappingRef,
    ) -> Result<CaptureDispatch, AppError> {
        let Some(captured) = self
            .capture
            .lock_dispatch_candidate(transaction, capture_id)
            .await?
        else {
            return Ok(CaptureDispatch::HandledElsewhere);
        };
        if !captured.is_relevant() || captured.entity() != Some(entity) {
            return Ok(CaptureDispatch::Retained);
        }
        let destination = self
            .capture
            .resolve_destination(transaction, entity, captured.local_id)
            .await?;
        let CaptureDestination::Ready {
            provider_id: rechecked_provider,
            mapping,
        } = destination
        else {
            return Ok(CaptureDispatch::Retained);
        };
        if rechecked_provider != provider.id || &mapping != expected_mapping {
            return Ok(CaptureDispatch::Retained);
        }
        let Some(config) = self
            .mappings
            .get_document(mapping.logical_id, mapping.version_id)
            .await?
        else {
            return Ok(CaptureDispatch::Retained);
        };
        if config.reference != mapping
            || config.source_provider_id != provider.id
            || config.source_domain_id != provider.domain_id
            || config.status != crate::contexts::sync::domain::MappingConfigurationStatus::Active
            || config.direction != crate::contexts::sync::domain::MappingDirection::Bidirectional
            || config.target != crate::contexts::sync::domain::MappingTarget::LocalInventory
        {
            return Ok(CaptureDispatch::Retained);
        }
        let binding: Option<InventoryBinding> = {
            let row = sqlx::query("SELECT domain_id, external_id FROM sync_inventory_binding WHERE domain_id=$1 AND source_entity=$2 AND target_entity=$3 AND local_id=$4")
                .bind(provider.domain_id)
                .bind(entity.source_key())
                .bind(entity.target_key())
                .bind(captured.local_id)
                .fetch_optional(&mut **transaction)
                .await?;
            row.map(|row| {
                Ok::<_, AppError>(crate::contexts::sync::domain::InventoryBinding {
                    identity: crate::contexts::sync::domain::InventoryIdentity {
                        domain_id: row.try_get("domain_id")?,
                        entity,
                        external_id: row.try_get("external_id")?,
                    },
                    local_id: captured.local_id,
                })
            })
            .transpose()?
        };
        if !captured.is_delete()
            && !live_state::local_row_exists(transaction, entity, captured.local_id).await?
        {
            self.capture
                .delete_processed(transaction, &[captured.id])
                .await?;
            return Ok(CaptureDispatch::Dispatched);
        }
        let key = live_state::LiveKey {
            identity: live_state::LiveIdentity {
                domain_id: provider.domain_id,
                entity,
                external_id: binding
                    .as_ref()
                    .map(|binding| binding.identity.external_id.clone()),
            },
            local_id: captured.local_id,
        };
        if captured.is_delete() {
            let Some(binding) = binding.as_ref() else {
                return Ok(CaptureDispatch::Retained);
            };
            if key.identity.external_id.as_deref() != Some(binding.identity.external_id.as_str()) {
                return Ok(CaptureDispatch::Retained);
            }
            let delete = captured.first_preimage.and_then(|preimage| {
                if entity != InventoryEntity::Site
                    || captured.origin != "native"
                    || preimage.get("tenant_id").is_none()
                    || preimage["id"]
                        .as_str()
                        .and_then(|id| Uuid::parse_str(id).ok())
                        != Some(captured.local_id)
                {
                    return None;
                }
                let preimage = serde_json::from_value(preimage).ok()?;
                Some(CapturedSiteDelete {
                    external_id: binding.identity.external_id.clone(),
                    preimage,
                })
            });
            let Some(state) = live_state::lock_snapshot(transaction, &key, &config).await? else {
                return Ok(CaptureDispatch::Retained);
            };
            if !matches!(state.lifecycle.as_str(), "active" | "delete_pending")
                || state.mapping_fingerprint != live_state::mapping_fingerprint(&key, &config)?
            {
                return Ok(CaptureDispatch::Retained);
            }
            live_state::mark_delete_pending(transaction, &key, &config).await?;
            let event = OutboundEvent {
                id: captured.id,
                source_id: provider.id,
                resource_type: captured.source_entity.clone(),
                operation: "delete".into(),
                payload: serde_json::json!({
                    "local_id": captured.local_id,
                    "mapping_version": mapping.to_wire(),
                    "captured_delete": delete,
                }),
                status: OutboundEventStatus::Pending,
                attempts: 0,
                claim_id: None,
                claim_generation: 0,
                recovered: false,
                next_attempt_at: None,
                processed_at: None,
                correlation_id: None,
                last_error: None,
                created_at: captured.coalesced_at,
            };
            self.outbox
                .enqueue_in_transaction(transaction, &event)
                .await?;
            self.capture
                .delete_processed(transaction, &[captured.id])
                .await?;
            return Ok(CaptureDispatch::Dispatched);
        }
        if !self
            .ensure_capture_state(transaction, &key, &config)
            .await?
        {
            return Ok(CaptureDispatch::Retained);
        }
        let operation = if binding.is_some() {
            "update"
        } else {
            "create"
        };
        let event = OutboundEvent {
            id: captured.id,
            source_id: provider.id,
            resource_type: captured.source_entity.clone(),
            operation: operation.into(),
            payload: serde_json::json!({
                "local_id": captured.local_id,
                "mapping_version": mapping.to_wire(),
            }),
            status: OutboundEventStatus::Pending,
            attempts: 0,
            claim_id: None,
            claim_generation: 0,
            recovered: false,
            next_attempt_at: None,
            processed_at: None,
            correlation_id: None,
            last_error: None,
            created_at: captured.coalesced_at,
        };
        self.outbox
            .enqueue_in_transaction(transaction, &event)
            .await?;
        live_state::record_capture_observation(
            transaction,
            provider.domain_id,
            entity,
            captured.local_id,
            captured.coalesced_at,
        )
        .await?;
        self.capture
            .delete_processed(transaction, &[captured.id])
            .await?;
        Ok(CaptureDispatch::Dispatched)
    }

    async fn ensure_capture_state(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        key: &live_state::LiveKey,
        config: &crate::contexts::sync::domain::MappingConfigDocument,
    ) -> Result<bool, AppError> {
        let fingerprint = live_state::mapping_fingerprint(key, config)?;
        let existing = live_state::lock_snapshot(transaction, key, config).await?;
        if let Some(snapshot) = existing {
            if snapshot.lifecycle == "retired" {
                live_state::initialize(transaction, key, config, &fingerprint).await?;
                return Ok(true);
            }
            return Ok(
                snapshot.lifecycle == "active" && snapshot.mapping_fingerprint == fingerprint
            );
        }
        live_state::initialize(transaction, key, config, &fingerprint).await?;
        Ok(true)
    }

    pub async fn process_batch(&self, limit: usize) -> Result<usize, AppError> {
        let limit = if limit == 0 {
            self.worker_batch_size
        } else {
            limit.min(self.worker_batch_size)
        };
        let events = self.outbox.list_pending(limit).await?;
        let mut processed = 0usize;

        for event in events {
            // The transport row is the only owner of the durable domain. An
            // orphaned signal cannot name a writer lock, so it stays pending
            // instead of falling back to the transport UUID.
            let provider = match self.providers.get_by_id(event.source_id).await {
                Ok(Some(provider)) => provider,
                Ok(None) => {
                    log_event(
                        LogLevel::Warning,
                        "sync.outbound.event.source_missing",
                        EventFields::default()
                            .with_operation("outbound_process_event")
                            .with_resource("provider", event.source_id.to_string())
                            .with_context("event_id", event.id.to_string())
                            .with_context("outcome", "retained"),
                    );
                    continue;
                }
                Err(error) => {
                    log_event(
                        LogLevel::Error,
                        "sync.outbound.event.source_unreadable",
                        EventFields::default()
                            .with_operation("outbound_process_event")
                            .with_resource("provider", event.source_id.to_string())
                            .with_context("event_id", event.id.to_string())
                            .with_context("error", error.to_string()),
                    );
                    continue;
                }
            };
            let lease = match DomainLease::acquire(
                self.redis.clone(),
                provider.domain_id,
                piping_inventory_domain::config::constants::SYNC_LOCK_TTL_SECONDS as usize,
            )
            .await
            {
                Ok(lease) => lease,
                Err(DomainLeaseError::Busy(_)) => continue, // Pending work remains retryable under contention.
                Err(error) => return Err(error.into()),
            };
            let event_id = event.id;
            let result = lease
                .run(|lease| async move {
                    // A store or lease failure must not claim an unattempted event.
                    let admission = async {
                        let service_principal_id = self
                            .providers
                            .domain_principal(provider.id, provider.domain_id, Some(true))
                            .await?
                            .ok_or_else(|| {
                                AppError::Forbidden(
                                    "Enabled provider has no principal for the domain".into(),
                                )
                            })?;
                        let authorisation = PrincipalCommitAuthorisation::new(
                            lease,
                            self.principal_authority.clone(),
                            CommitPrincipal::InventorySource {
                                service_principal_id,
                                domain_id: provider.domain_id,
                            },
                        );
                        authorisation.ensure_owned().await?;
                        Ok::<_, AppError>(authorisation)
                    }
                    .await;
                    let admission = match admission {
                        Ok(authorisation) => Ok(authorisation),
                        Err(error @ (AppError::Forbidden(_) | AppError::NotFound(_))) => Err(error),
                        Err(error) => return Err(error),
                    };
                    let Some(event) = self.outbox.claim(event_id).await? else {
                        return Ok(false);
                    };
                    match admission {
                        Ok(authorisation) => {
                            self.process_event(&event, &provider, &authorisation)
                                .await?;
                        }
                        Err(error) => {
                            self.fail_event(&event, &error.to_string()).await?;
                        }
                    }
                    Ok(true)
                })
                .await;
            if matches!(result, Ok(true)) {
                processed += 1;
            }
            if let Err(error) = result {
                log_event(
                    LogLevel::Error,
                    "sync.outbound.event.process.failed",
                    EventFields::default()
                        .with_operation("outbound_process_event")
                        .with_resource("provider", event.source_id.to_string())
                        .with_context("event_id", event.id.to_string())
                        .with_context("error", error.to_string()),
                );
            }
        }

        Ok(processed)
    }

    pub async fn replay_dead_letter(
        &self,
        source_id: Uuid,
        limit: Option<usize>,
    ) -> Result<usize, AppError> {
        let limit = limit.unwrap_or(self.worker_batch_size).max(1);
        self.outbox.replay_dead_letter(source_id, limit).await
    }

    pub async fn get_counters(&self, source_id: Uuid) -> Result<OutboundEventCounters, AppError> {
        self.outbox.get_counters(source_id).await
    }

    async fn process_event(
        &self,
        event: &OutboundEvent,
        provider: &Provider,
        authorisation: &PrincipalCommitAuthorisation,
    ) -> Result<(), AppError> {
        if event.resource_type == InventoryEntity::Site.source_key()
            && event.operation.eq_ignore_ascii_case("update")
            && event.payload.get("site_update_attempt").is_some()
        {
            return self
                .fail_event(event, SITE_UPDATE_RECONCILIATION_REQUIRED)
                .await;
        }
        if event.recovered && event.operation.eq_ignore_ascii_case("create") && event.attempts > 0 {
            return self
                .fail_event(
                    event,
                    "CREATE_RECONCILIATION_REQUIRED: prior POST may have been attempted",
                )
                .await;
        }
        if event.recovered
            && (event.operation.eq_ignore_ascii_case("update")
                || event.operation.eq_ignore_ascii_case("delete"))
        {
            return self
                .fail_event(
                    event,
                    "FRESH_OBSERVATION_REQUIRED: recovered outbound mutation",
                )
                .await;
        }
        if event
            .correlation_id
            .as_deref()
            .is_some_and(|value| value.starts_with("inbound:"))
        {
            self.outbox
                .complete(event, OutboundBindingChange::None, authorisation)
                .await?;
            self.update_runtime_on_success(event.source_id).await?;
            return Ok(());
        }

        if !provider.is_enabled {
            self.fail_event(event, "Provider disabled for outbound event")
                .await?;
            return Ok(());
        }
        if provider.provider_type != ProviderType::Netbox {
            self.fail_event(event, "Outbound push supports only NetBox providers")
                .await?;
            return Ok(());
        }
        if !provider.allows_remote_writes() {
            self.fail_event(event, "Provider is read-only for outbound event")
                .await?;
            return Ok(());
        }

        let push = async {
            authorisation.ensure_owned().await?;
            self.push_to_netbox(provider, event, authorisation).await
        }
        .await;
        match push {
            Ok(true) => {
                self.update_runtime_on_success(event.source_id).await?;
                log_event(
                    LogLevel::Info,
                    "sync.outbound.event.processed",
                    EventFields::default()
                        .with_operation("outbound_process_event")
                        .with_resource("provider", event.source_id.to_string())
                        .with_context("event_id", event.id.to_string())
                        .with_context("resource_type", &event.resource_type)
                        .with_context("operation", &event.operation)
                        .with_context("outcome", "succeeded"),
                );
            }
            Ok(false) => {}
            Err(error) => {
                if matches!(error, AppError::Forbidden(_))
                    || event.operation.eq_ignore_ascii_case("create")
                {
                    self.fail_event(event, &error.to_string()).await?;
                } else {
                    self.retry_or_dead_letter(event, &error).await?;
                }
            }
        }

        Ok(())
    }

    async fn push_to_netbox(
        &self,
        provider: &Provider,
        event: &OutboundEvent,
        authorisation: &PrincipalCommitAuthorisation,
    ) -> Result<bool, AppError> {
        let entity = InventoryEntity::all()
            .find(|entity| entity.source_key() == event.resource_type)
            .ok_or_else(|| AppError::Validation("Noncanonical outbound resource".into()))?;
        if entity != InventoryEntity::Site {
            return Err(AppError::Validation(
                "Only Site outbound mutations are supported".into(),
            ));
        }
        let local_id = event
            .payload
            .get("local_id")
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| AppError::Validation("Outbound event requires its local UUID".into()))?;
        let binding = self.catalog.binding_for_local(entity, local_id).await?;
        let binding = match binding {
            Some(binding) if binding.identity.domain_id != provider.domain_id => {
                return Err(AppError::Conflict(
                    "Outbound binding belongs to another provider".into(),
                ));
            }
            binding => binding,
        };
        let operation = event.operation.to_ascii_lowercase();
        if operation == "create" && binding.is_some() {
            let mut transaction = begin_domain_transaction(&self.pool, provider.domain_id).await?;
            let attributes =
                bound_object_attributes(&mut transaction, entity, local_id, provider.domain_id)
                    .await?
                    .ok_or_else(|| AppError::Conflict("Outbound target no longer exists".into()))?;
            authorisation
                .ensure_reference_access(local_id, attributes)
                .await?;
            transaction.rollback().await?;
            return self
                .outbox
                .complete(event, OutboundBindingChange::None, authorisation)
                .await
                .map(|()| true);
        }
        if matches!(operation.as_str(), "update" | "delete") && binding.is_none() {
            return Err(AppError::Conflict(
                "Exact outbound binding is missing".into(),
            ));
        }
        if !matches!(operation.as_str(), "create" | "update" | "delete") {
            return Err(AppError::Validation(
                "Unsupported outbound operation".into(),
            ));
        }
        if operation == "update" {
            let binding = binding
                .ok_or_else(|| AppError::Conflict("Exact outbound binding is missing".into()))?;
            // A remote PATCH is only ever conditional: the body comes from the
            // local row through the live projection owner and the request carries
            // the validator of the observation its baseline was checked against.
            return self
                .push_mapped_update(provider, event, &binding, authorisation)
                .await;
        }
        let resource_key = entity.source_key();
        match operation.as_str() {
            "create" => {
                self.authorize_native_create(provider, entity, local_id, authorisation)
                    .await?;
                let (repository, registry) = self.build_netbox_repository(provider).await?;
                let payload = outbound_payload_for_upsert(&event.payload)?;
                ensure_outbound_capability(
                    &registry,
                    provider,
                    entity,
                    SourceOperation::Create,
                    payload
                        .as_object()
                        .map(|object| object.keys().map(String::as_str).collect::<Vec<_>>())
                        .unwrap_or_default(),
                )?;
                authorisation.ensure_owned().await?;
                self.authorize_native_create(provider, entity, local_id, authorisation)
                    .await?;
                if !self.outbox.begin_create_attempt(event, local_id).await? {
                    self.fail_event(
                        event,
                        "CREATE_RECONCILIATION_REQUIRED: prior POST may have been attempted",
                    )
                    .await?;
                    return Ok(false);
                }
                // From this point every failure is uncertain, including an invalid returned id
                // or a failed local binding commit. Never automatically POST again.
                let result = async {
                    let record = repository.create(resource_key, payload).await?;
                    let identity = InventoryIdentity::netbox(
                        provider.domain_id,
                        entity,
                        record.get("id").unwrap_or(&Value::Null),
                    )?;
                    self.outbox
                        .complete(
                            event,
                            OutboundBindingChange::Bind(InventoryBinding { identity, local_id }),
                            authorisation,
                        )
                        .await
                }
                .await;
                if result.is_err() {
                    self.fail_event(event, "CREATE_RECONCILIATION_REQUIRED: POST outcome or binding finalization uncertain").await?;
                    return Ok(false);
                }
                return Ok(true);
            }
            "delete" => {
                let binding = binding.expect("checked binding");
                // A remote DELETE is never sent without a proven conditional
                // capability. The guarded decision persists a durable hold
                // instead of deleting unguarded.
                return self
                    .push_mapped_delete(provider, event, &binding, authorisation)
                    .await;
            }
            _ => unreachable!("checked operation"),
        }
    }

    async fn authorize_native_create(
        &self,
        provider: &Provider,
        entity: InventoryEntity,
        local_id: Uuid,
        authorisation: &dyn InventoryCommitAuthorisation,
    ) -> Result<(), AppError> {
        let mut tx = begin_domain_transaction(&self.pool, provider.domain_id).await?;
        if self
            .catalog
            .binding_for_local(entity, local_id)
            .await?
            .is_some()
        {
            return Err(AppError::Conflict(
                "Outbound create target became bound".into(),
            ));
        }
        let attributes = bound_object_attributes(&mut tx, entity, local_id, provider.domain_id)
            .await?
            .ok_or_else(|| AppError::Conflict("Outbound create target no longer exists".into()))?;
        // A native row has no sync domain before binding. The source preset
        // deliberately does not grant cross-boundary export of that row.
        authorisation
            .ensure_reference_access(local_id, attributes.clone())
            .await?;
        authorisation
            .ensure_mutation_access(Action::Create, local_id, attributes)
            .await?;
        tx.rollback().await?;
        Ok(())
    }

    /// Compare the authorized native deletion with its remote baseline.
    /// A match records `conditional_delete_unavailable`, not a remote mutation.
    async fn push_mapped_delete(
        &self,
        provider: &Provider,
        event: &OutboundEvent,
        binding: &crate::contexts::sync::domain::InventoryBinding,
        authorisation: &dyn InventoryCommitAuthorisation,
    ) -> Result<bool, AppError> {
        let config = self.active_mapping_for_event(provider, event).await?;
        let entity = binding.identity.entity;
        let key = entity.source_key();
        let live_key = live_state::LiveKey {
            identity: live_state::LiveIdentity {
                domain_id: provider.domain_id,
                entity,
                external_id: Some(binding.identity.external_id.clone()),
            },
            local_id: binding.local_id,
        };
        let mut transaction = begin_domain_transaction(&self.pool, provider.domain_id).await?;
        lock_live_configuration(&mut transaction, &config).await?;
        let receipt: CapturedSiteDelete = serde_json::from_value(
            event
                .payload
                .get("captured_delete")
                .cloned()
                .unwrap_or(Value::Null),
        )
        .map_err(|_| {
            AppError::Forbidden("Outbound delete requires a captured native preimage".into())
        })?;
        let preimage = captured_delete_attributes(
            &mut transaction,
            binding,
            &receipt.external_id,
            &serde_json::to_value(receipt.preimage)?,
        )
        .await?;
        let ensure_delete = || async {
            authorisation
                .ensure_operation_access(InventoryCommitOperation::Delete)
                .await?;
            authorisation
                .ensure_reference_access(binding.local_id, preimage.clone())
                .await?;
            authorisation
                .ensure_mutation_access(Action::Delete, binding.local_id, preimage.clone())
                .await
        };
        ensure_delete().await?;
        let (repository, _) = self.build_netbox_repository(provider).await?;
        ensure_delete().await?;
        let response = repository
            .get(key, &binding.identity.external_id, None)
            .await?;
        let value = response.body().clone();
        if value.is_null() {
            ensure_delete().await?;
            transaction.rollback().await?;
            self.outbox
                .complete(
                    event,
                    OutboundBindingChange::Remove(binding.clone()),
                    authorisation,
                )
                .await?;
            return Ok(true);
        }
        let source = SourceEntity::new(key)?;
        let record = crate::contexts::sync::infrastructure::providers::record_from_value(
            provider.domain_id,
            &source,
            value,
        )?;
        let remote = self
            .catalog
            .project_remote_record(&config, &record, &binding.identity)?;
        let fingerprint = live_state::mapping_fingerprint(&live_key, &config)?;
        let state = live_state::lock_snapshot(&mut transaction, &live_key, &config).await?;
        let Some(state) = state else {
            // A bound remote record exists but no baseline was ever acknowledged.
            // Deletion cannot be proven or refused from absent evidence, so record
            // the binding and the current observation as a durable hold.
            let fields = self.mapped_remote_fields(&config, entity, &remote)?;
            live_state::initialize_deleted_binding(
                &mut transaction,
                &live_key,
                &config,
                &fingerprint,
            )
            .await?;
            let conflict = live_state::hold(
                &mut transaction,
                &live_key,
                &config,
                live_state::HoldObservation {
                    provider_id: event.source_id,
                    fingerprint: &fingerprint,
                    revision: 0,
                    generation: 0,
                    reason: "baseline_unknown",
                    fields: &fields,
                },
            )
            .await?;
            ensure_delete().await?;
            transaction.commit().await?;
            self.fail_event(
                event,
                &format!("LIVE_CONFLICT_REQUIRES_RESOLUTION:{conflict}"),
            )
            .await?;
            return Ok(false);
        };
        if state.mapping_fingerprint != fingerprint {
            let fields = self.mapped_remote_fields(&config, entity, &remote)?;
            let conflict = live_state::hold_mapping_changed(
                &mut transaction,
                &live_key,
                &config,
                event.source_id,
                &fields,
            )
            .await?;
            ensure_delete().await?;
            transaction.commit().await?;
            self.fail_event(
                event,
                &format!("LIVE_CONFLICT_REQUIRES_RESOLUTION:{conflict}"),
            )
            .await?;
            return Ok(false);
        }
        // Any unresolved administrator decision for this binding blocks the
        // deletion, including holds recorded before a replay or restart.
        if live_state::unresolved_conflict(&mut transaction, &live_key)
            .await?
            .is_some()
        {
            transaction.rollback().await?;
            self.fail_event(event, "LIVE_CONFLICT_REQUIRES_RESOLUTION:unresolved")
                .await?;
            return Ok(false);
        }
        if state.fields.is_empty() {
            // Initialized history without an acknowledged field is not a proven
            // baseline; an empty comparison must never authorize a deletion.
            let fields = self.mapped_remote_fields(&config, entity, &remote)?;
            let conflict = live_state::hold(
                &mut transaction,
                &live_key,
                &config,
                live_state::HoldObservation {
                    provider_id: event.source_id,
                    fingerprint: &fingerprint,
                    revision: state.revision,
                    generation: state.local_generation,
                    reason: "baseline_unknown",
                    fields: &fields,
                },
            )
            .await?;
            ensure_delete().await?;
            transaction.commit().await?;
            self.fail_event(
                event,
                &format!("LIVE_CONFLICT_REQUIRES_RESOLUTION:{conflict}"),
            )
            .await?;
            return Ok(false);
        }
        let fields = self.delete_conflict_fields(&config, entity, &state, &remote)?;
        let baseline = state.fields.iter().all(|field| {
            fields
                .iter()
                .find(|current| current.source_field == field.source_field)
                .is_some_and(|current| observations_equal(&current.remote, &field.remote))
        });
        if !baseline {
            let conflict = live_state::hold(
                &mut transaction,
                &live_key,
                &config,
                live_state::HoldObservation {
                    provider_id: event.source_id,
                    fingerprint: &state.mapping_fingerprint,
                    revision: state.revision,
                    generation: state.local_generation,
                    reason: "delete_versus_update",
                    fields: &fields,
                },
            )
            .await?;
            ensure_delete().await?;
            transaction.commit().await?;
            self.fail_event(
                event,
                &format!("LIVE_CONFLICT_REQUIRES_RESOLUTION:{conflict}"),
            )
            .await?;
            return Ok(false);
        }
        // The baseline matched under the domain lock, but that only proves
        // agreement at observation time. No conditional-DELETE primitive is
        // verified for the supported NetBox range, so an unguarded request could
        // erase a change made by an independent writer between GET and DELETE.
        let conflict = live_state::hold(
            &mut transaction,
            &live_key,
            &config,
            live_state::HoldObservation {
                provider_id: event.source_id,
                fingerprint: &state.mapping_fingerprint,
                revision: state.revision,
                generation: state.local_generation,
                reason: "conditional_delete_unavailable",
                fields: &fields,
            },
        )
        .await?;
        ensure_delete().await?;
        transaction.commit().await?;
        self.fail_event(
            event,
            &format!("LIVE_CONFLICT_REQUIRES_RESOLUTION:{conflict}"),
        )
        .await?;
        Ok(false)
    }

    /// Every mapped field of the current remote observation with the local side
    /// recorded as missing. This is the evidence an administrator needs when no
    /// acknowledged baseline exists, and it never fabricates a baseline.
    fn mapped_remote_fields(
        &self,
        config: &crate::contexts::sync::domain::MappingConfigDocument,
        entity: InventoryEntity,
        remote: &crate::contexts::sync::domain::RemoteLiveProjection,
    ) -> Result<Vec<live_state::FieldAcknowledgement>, AppError> {
        let mapping = entity_mapping_for(config, entity)?;
        let mut fields = Vec::new();
        for mapped in config
            .field_mappings
            .iter()
            .filter(|mapped| mapped.entity_mapping_id == mapping.id)
        {
            if entity.field(&mapped.target_field).is_none() {
                continue;
            }
            let remote_value = remote
                .values
                .get(&mapped.target_field)
                .cloned()
                .map_or(Presence::Missing, Presence::Present);
            fields.push(live_state::FieldAcknowledgement {
                source_field: mapped.source_field.clone(),
                fingerprint: field_fingerprint(entity, mapped)?,
                local: Presence::Missing,
                remote: remote_value,
                local_observed_at: None,
                remote_observed_at: remote.modified_at,
            });
        }
        Ok(fields)
    }

    /// Current remote values for the persisted fields, with the local side
    /// recorded as deleted. This is the administrator's conflict evidence.
    fn delete_conflict_fields(
        &self,
        config: &crate::contexts::sync::domain::MappingConfigDocument,
        entity: InventoryEntity,
        state: &live_state::LiveSnapshot,
        remote: &crate::contexts::sync::domain::RemoteLiveProjection,
    ) -> Result<Vec<live_state::FieldAcknowledgement>, AppError> {
        let mapping = entity_mapping_for(config, entity)?;
        let mut fields = Vec::with_capacity(state.fields.len());
        for field in &state.fields {
            let mapped = config
                .field_mappings
                .iter()
                .find(|mapped| {
                    mapped.entity_mapping_id == mapping.id
                        && mapped.source_field == field.source_field
                })
                .ok_or_else(|| AppError::Conflict("live_delete:mapping_changed".into()))?;
            let current = remote
                .values
                .get(&mapped.target_field)
                .cloned()
                .map_or(Presence::Missing, Presence::Present);
            fields.push(live_state::FieldAcknowledgement {
                source_field: field.source_field.clone(),
                fingerprint: field.fingerprint.clone(),
                local: Presence::Missing,
                remote: current,
                local_observed_at: field.local_observed_at,
                remote_observed_at: remote.modified_at,
            });
        }
        Ok(fields)
    }

    /// The only remote effect is one fenced PATCH for a proven Site observation.
    async fn push_mapped_update(
        &self,
        provider: &Provider,
        event: &OutboundEvent,
        binding: &InventoryBinding,
        authorisation: &PrincipalCommitAuthorisation,
    ) -> Result<bool, AppError> {
        let config = self.active_mapping_for_event(provider, event).await?;
        let entity = binding.identity.entity;
        let key = entity.source_key();
        let live_key = live_state::LiveKey {
            identity: live_state::LiveIdentity {
                domain_id: provider.domain_id,
                entity,
                external_id: Some(binding.identity.external_id.clone()),
            },
            local_id: binding.local_id,
        };
        let mut transaction = begin_domain_transaction(&self.pool, provider.domain_id).await?;
        let provider = lock_live_configuration(&mut transaction, &config).await?;
        if find_binding(&mut transaction, &binding.identity).await? != Some(binding.local_id) {
            transaction.rollback().await?;
            return Err(AppError::Conflict("Outbound binding changed".into()));
        }
        let decision =
            site_keep_local_for_event(&mut transaction, event, binding, &config.reference).await?;
        let deciding_principal = decision.as_ref().map(|decision| decision.actor.principal());
        let attributes = bound_object_attributes(
            &mut transaction,
            entity,
            binding.local_id,
            provider.domain_id,
        )
        .await?
        .ok_or_else(|| AppError::Conflict("Outbound target no longer exists".into()))?;
        let ensure_update = || async {
            authorisation
                .ensure_operation_access(InventoryCommitOperation::Update)
                .await?;
            authorisation
                .ensure_reference_access(binding.local_id, attributes.clone())
                .await?;
            authorisation
                .ensure_mutation_access(Action::Update, binding.local_id, attributes.clone())
                .await?;
            if let Some(principal) = &deciding_principal {
                // The deciding user's rights are scoped to this object, not
                // to the inventory collection.
                self.principal_authority
                    .ensure_commit_allowed(principal)
                    .await?;
                self.principal_authority
                    .ensure_reference_read(principal, binding.local_id, &attributes)
                    .await?;
                self.principal_authority
                    .ensure_mutation_allowed(
                        principal,
                        Action::Update,
                        binding.local_id,
                        &attributes,
                    )
                    .await?;
            }
            Ok::<(), AppError>(())
        };
        ensure_update().await?;
        // bound_object_attributes locked the inventory row. A native write
        // is visible there before dispatch records its generation.
        if pending_native_modified_at(&mut transaction, entity, binding.local_id)
            .await?
            .is_some()
        {
            return Err(AppError::Conflict(
                "live_update:pending_native_capture".into(),
            ));
        }
        let (repository, registry) = self.build_netbox_repository(&provider).await?;
        let descriptor = registry
            .get_descriptor(key)
            .ok_or_else(|| AppError::Validation("Mapped NetBox resource is unavailable".into()))?;
        // Observation happens only under the domain lock, and the validator of
        // that exact response is the only precondition this write may carry.
        let response = repository
            .get(key, &binding.identity.external_id, None)
            .await?;
        let (value, validator) = response.into_parts();
        if value.is_null() {
            transaction.rollback().await?;
            return Err(AppError::External(
                "NetBox returned no site detail to observe".into(),
            ));
        }
        let source = SourceEntity::new(key)?;
        let record = site_detail_record(binding, &source, value)?;
        let remote = self
            .catalog
            .project_remote_record(&config, &record, &binding.identity)?;
        let fingerprint = live_state::mapping_fingerprint(&live_key, &config)?;
        let state = live_state::lock_snapshot(&mut transaction, &live_key, &config).await?;
        let Some(state) = state else {
            if decision.is_some() {
                return Err(AppError::Conflict("sync_conflict:stale_delivery".into()));
            }
            // A bound remote record exists but no history was ever recorded for
            // it. Nothing proves which remote generation this write would
            // replace, so the current observation becomes a durable hold.
            let fields = self.mapped_remote_fields(&config, entity, &remote)?;
            live_state::initialize(&mut transaction, &live_key, &config, &fingerprint).await?;
            let conflict = live_state::hold(
                &mut transaction,
                &live_key,
                &config,
                live_state::HoldObservation {
                    provider_id: event.source_id,
                    fingerprint: &fingerprint,
                    revision: 0,
                    generation: 0,
                    reason: "baseline_unknown",
                    fields: &fields,
                },
            )
            .await?;
            ensure_update().await?;
            transaction.commit().await?;
            self.fail_event(
                event,
                &format!("LIVE_CONFLICT_REQUIRES_RESOLUTION:{conflict}"),
            )
            .await?;
            return Ok(false);
        };
        if let Some(decision) = &decision
            && (decision.generation != state.local_generation
                || decision.revision != state.revision
                || decision.fingerprint != fingerprint)
        {
            return Err(AppError::Conflict("sync_conflict:stale_delivery".into()));
        }
        if state.lifecycle != "active" {
            return Err(AppError::Conflict("live_update:inactive_binding".into()));
        }
        if state.mapping_fingerprint != fingerprint {
            let fields = self.mapped_remote_fields(&config, entity, &remote)?;
            let conflict = live_state::hold_mapping_changed(
                &mut transaction,
                &live_key,
                &config,
                event.source_id,
                &fields,
            )
            .await?;
            ensure_update().await?;
            transaction.commit().await?;
            self.fail_event(
                event,
                &format!("LIVE_CONFLICT_REQUIRES_RESOLUTION:{conflict}"),
            )
            .await?;
            return Ok(false);
        }
        // Any unresolved administrator decision for this binding blocks the
        // write, including holds recorded before a replay or restart.
        if live_state::unresolved_conflict(&mut transaction, &live_key)
            .await?
            .is_some()
        {
            transaction.rollback().await?;
            self.fail_event(event, "LIVE_CONFLICT_REQUIRES_RESOLUTION:unresolved")
                .await?;
            return Ok(false);
        }
        let projection = live_projection::project_in_transaction(
            &mut transaction,
            &config,
            entity,
            binding.local_id,
            descriptor,
        )
        .await?;
        if !projection.binding.as_ref().is_some_and(|observed| {
            observed.local_id == binding.local_id && observed.identity == binding.identity
        }) || projection.mapping_fingerprint != fingerprint
            || projection.local_generation != Some(state.local_generation)
            || projection.sync_revision != Some(state.revision)
        {
            return Err(AppError::Conflict(
                "live_update:stale_local_projection".into(),
            ));
        }
        let evidence = site_update_observations(&config, &projection, &remote, &state)?;
        let baselines = state.baselines();
        let automatic;
        let (sent, hold_reason) = if let Some(approved) = &decision {
            let sent = &projection.remote_values;
            let unsent_local_changed = evidence.iter().any(|fresh| {
                !sent.contains_key(&fresh.source_field)
                    && !baselines.get(&fresh.source_field).is_some_and(|saved| {
                        saved.fingerprint == fresh.fingerprint && saved.local == fresh.local
                    })
            });
            let reason = if unsent_local_changed {
                Some("direction_unavailable")
            } else if approved.observation != live_state::conflict_observation(&evidence) {
                Some("manual_conflict")
            } else {
                None
            };
            (sent, reason)
        } else {
            automatic = plan_mapped_record(
                &config,
                entity,
                &projection,
                &remote,
                &baselines,
                state.local_modified_at,
                false,
            )?;
            (
                &automatic.remote_patch,
                automatic_site_hold(&automatic, &evidence, &baselines, &state),
            )
        };
        let reason = if projection.remote_values.is_empty() {
            Some("direction_unavailable")
        } else if !complete_site_observation(&evidence)
            || sent.keys().any(|name| {
                !evidence.iter().any(|field| {
                    field.source_field == *name
                        && matches!(&field.remote, Presence::Present(value)
                            if site_scalar(&record, name) == Some(value))
                })
            })
        {
            Some("baseline_unknown")
        } else if !site_update_supported(&config, sent) {
            Some("direction_unavailable")
        } else {
            hold_reason.or_else(|| validator.is_err().then_some("baseline_unknown"))
        };
        if let Some(reason) = reason {
            let conflict = live_state::hold(
                &mut transaction,
                &live_key,
                &config,
                live_state::HoldObservation {
                    provider_id: event.source_id,
                    fingerprint: &fingerprint,
                    revision: state.revision,
                    generation: state.local_generation,
                    reason,
                    fields: &evidence,
                },
            )
            .await?;
            ensure_update().await?;
            transaction.commit().await?;
            self.fail_event(
                event,
                &format!("LIVE_CONFLICT_REQUIRES_RESOLUTION:{conflict}"),
            )
            .await?;
            return Ok(false);
        }
        let validator = validator.map_err(|error| AppError::Conflict(error.code().into()))?;
        ensure_outbound_capability(
            &registry,
            &provider,
            entity,
            SourceOperation::Update,
            sent.keys().map(String::as_str),
        )?;
        if let Some(principal) = &deciding_principal {
            principal.lock_for_commit(&mut transaction).await?;
        }
        authorisation.lock_commit_inputs(&mut transaction).await?;
        ensure_update().await?;
        if sent.is_empty() {
            if !self
                .outbox
                .complete_unchanged_site_update(&mut transaction, event, binding, &config.reference)
                .await?
            {
                transaction.rollback().await?;
                self.fail_event(event, SITE_UPDATE_RECONCILIATION_REQUIRED)
                    .await?;
                return Ok(false);
            }
            ensure_update().await?;
            authorisation.ensure_fence_live().await?;
            transaction.commit().await?;
            return Ok(true);
        }
        let body = Value::Object(
            sent.iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        );
        let Some(marker) = self
            .outbox
            .begin_site_update_attempt(
                event,
                binding,
                &config.reference,
                state.revision,
                state.local_generation,
                decision.is_some(),
            )
            .await?
        else {
            transaction.rollback().await?;
            self.fail_event(event, SITE_UPDATE_RECONCILIATION_REQUIRED)
                .await?;
            return Ok(false);
        };

        let outcome = async {
            ensure_update().await?;
            // Recheck ownership after the last authorization await. The
            // provider lock precedes both outbox writes, and the event lock
            // is taken only after the separate marker write commits.
            self.outbox
                .lock_site_update_attempt(&mut transaction, event, &marker)
                .await?;
            authorisation.ensure_fence_live().await?;
            let response = repository
                .update(
                    key,
                    &binding.identity.external_id,
                    body,
                    NetboxPrecondition::IfMatch(&validator),
                )
                .await;
            let (reason, refused_precondition) = match response {
                Ok(response) => {
                    let confirmed = (|| {
                        let record = site_detail_record(binding, &source, response.into_body())?;
                        let after = self.catalog.project_remote_record(
                            &config,
                            &record,
                            &binding.identity,
                        )?;
                        let fields =
                            site_update_observations(&config, &projection, &after, &state)?;
                        Ok::<_, AppError>(
                            confirmed_site_update(sent, &record, &evidence, &fields)
                                .then_some(fields),
                        )
                    })()
                    .ok()
                    .flatten();
                    if let Some(fields) = confirmed {
                        live_state::acknowledge(
                            &mut transaction,
                            &live_key,
                            &config,
                            &fingerprint,
                            state.revision,
                            state.local_generation,
                            &fields,
                        )
                        .await?;
                        self.outbox
                            .finish_site_update_attempt(&mut transaction, event, true)
                            .await?;
                        ensure_update().await?;
                        authorisation.ensure_fence_live().await?;
                        return Ok::<_, AppError>(None);
                    }
                    ("observation_missing", false)
                }
                Err(NetboxRequestError::PreconditionFailed) => ("manual_conflict", true),
                Err(NetboxRequestError::Transport(_)) => ("manual_conflict", false),
            };
            let conflict = live_state::hold(
                &mut transaction,
                &live_key,
                &config,
                live_state::HoldObservation {
                    provider_id: event.source_id,
                    fingerprint: &fingerprint,
                    revision: state.revision,
                    generation: state.local_generation,
                    reason,
                    fields: &evidence,
                },
            )
            .await?;
            if refused_precondition {
                self.outbox
                    .finish_site_update_attempt(&mut transaction, event, false)
                    .await?;
            }
            ensure_update().await?;
            authorisation.ensure_fence_live().await?;
            Ok(Some(conflict))
        }
        .await;
        // The event lock is released before another connection reports a
        // failure. Rollback does not remove the separately committed marker.
        let outcome = match outcome {
            Ok(conflict) => transaction
                .commit()
                .await
                .map(|()| conflict)
                .map_err(AppError::from),
            Err(error) => {
                transaction.rollback().await?;
                Err(error)
            }
        };
        match outcome {
            Ok(None) => Ok(true),
            Ok(Some(conflict)) => {
                self.fail_event(
                    event,
                    &format!("LIVE_CONFLICT_REQUIRES_RESOLUTION:{conflict}"),
                )
                .await?;
                Ok(false)
            }
            Err(error) => {
                log_event(
                    LogLevel::Warning,
                    "sync.outbound.update.outcome_ambiguous",
                    EventFields::default()
                        .with_operation("outbound_process_event")
                        .with_resource("provider", event.source_id.to_string())
                        .with_context("event_id", event.id.to_string())
                        .with_context("error", error.to_string()),
                );
                self.fail_event(event, SITE_UPDATE_RECONCILIATION_REQUIRED)
                    .await?;
                Ok(false)
            }
        }
    }

    async fn active_mapping_for_event(
        &self,
        provider: &Provider,
        event: &OutboundEvent,
    ) -> Result<crate::contexts::sync::domain::MappingConfigDocument, AppError> {
        let active = self
            .mappings
            .get_active_for_provider_pair(
                provider.id,
                crate::contexts::sync::domain::MappingTarget::LocalInventory,
            )
            .await?
            .ok_or_else(|| AppError::Conflict("Outbound mapping is not active".into()))?;
        let config = self
            .mappings
            .get_document(active.logical_id, active.version_id)
            .await?
            .ok_or_else(|| AppError::Conflict("Outbound mapping version is missing".into()))?;
        if event.payload.get("mapping_version").and_then(Value::as_str)
            != Some(config.reference.to_wire().as_str())
        {
            return Err(AppError::Conflict(
                "Outbound signal does not pin the active mapping".into(),
            ));
        }
        config
            .target_sync_request()
            .ensure_supported_for(crate::contexts::sync::domain::SyncScope::LiveRecord)?;
        if config.status != crate::contexts::sync::domain::MappingConfigurationStatus::Active
            || config.source_provider_id != provider.id
            || config.source_domain_id != provider.domain_id
        {
            return Err(AppError::Conflict("Outbound mapping is not current".into()));
        }
        Ok(config)
    }

    async fn build_netbox_repository(
        &self,
        provider: &Provider,
    ) -> Result<(NetboxRepository, Arc<NetboxResourceRegistry>), AppError> {
        let config = self.resolve_netbox_config(provider).await?;
        let schema_provider = NetboxSchemaProvider::new(config.clone());
        let schema = schema_provider.get_schema().await?;
        let registry = Arc::new(NetboxResourceRegistry::from_schema(schema)?);
        let client = NetboxClient::from_config(&config)?;
        Ok((NetboxRepository::new(client, registry.clone()), registry))
    }

    async fn resolve_netbox_config(&self, provider: &Provider) -> Result<NetboxConfig, AppError> {
        super::netbox_provider_config::resolve_netbox_config(provider, self).await
    }

    async fn retry_or_dead_letter(
        &self,
        event: &OutboundEvent,
        error: &AppError,
    ) -> Result<(), AppError> {
        let attempts = event.attempts + 1;
        let message = error.to_string();

        if attempts >= self.retry_max_attempts {
            self.outbox
                .mark_failed(event, attempts, None, Some(message.as_str()))
                .await?;
            self.update_runtime_on_failure(
                event.source_id,
                SourceRuntimeErrorCode::OutboundRetryExhausted,
                message.as_str(),
            )
            .await?;
            log_event(
                LogLevel::Warning,
                "sync.outbound.event.dead_letter",
                EventFields::default()
                    .with_operation("outbound_process_event")
                    .with_resource("provider", event.source_id.to_string())
                    .with_context("event_id", event.id.to_string())
                    .with_context("resource_type", &event.resource_type)
                    .with_context("operation", &event.operation)
                    .with_context("attempts", attempts.to_string())
                    .with_context("error", message),
            );
            return Ok(());
        }

        let backoff_ms = exponential_backoff_ms(self.retry_backoff_ms, attempts);
        let next_attempt_at = Utc::now() + Duration::milliseconds(backoff_ms);
        self.outbox
            .mark_failed(
                event,
                attempts,
                Some(next_attempt_at),
                Some(message.as_str()),
            )
            .await?;
        self.update_runtime_on_failure(
            event.source_id,
            SourceRuntimeErrorCode::OutboundPushFailed,
            message.as_str(),
        )
        .await?;
        log_event(
            LogLevel::Warning,
            "sync.outbound.event.retry_scheduled",
            EventFields::default()
                .with_operation("outbound_process_event")
                .with_resource("provider", event.source_id.to_string())
                .with_context("event_id", event.id.to_string())
                .with_context("resource_type", &event.resource_type)
                .with_context("operation", &event.operation)
                .with_context("attempts", attempts.to_string())
                .with_context("next_attempt_at", next_attempt_at.to_rfc3339())
                .with_context("error", message),
        );
        Ok(())
    }

    async fn fail_event(&self, event: &OutboundEvent, reason: &str) -> Result<(), AppError> {
        let attempts = if event.operation.eq_ignore_ascii_case("create") {
            event.attempts
        } else {
            event.attempts + 1
        };
        self.outbox
            .mark_failed(event, attempts, None, Some(reason))
            .await?;
        self.update_runtime_on_failure(
            event.source_id,
            SourceRuntimeErrorCode::OutboundPushFailed,
            reason,
        )
        .await
    }

    async fn update_runtime_on_success(&self, source_id: Uuid) -> Result<(), AppError> {
        let mut runtime = match self.runtime.get_by_source_id(source_id).await? {
            Some(runtime) => runtime,
            None => return Ok(()),
        };
        if runtime.operational_status == SourceOperationalStatus::Degraded {
            runtime.operational_status = SourceOperationalStatus::Ready;
        }
        runtime.last_error_code = None;
        runtime.last_error_message = None;
        runtime.updated_at = Utc::now();
        self.runtime.upsert(&runtime).await
    }

    async fn update_runtime_on_failure(
        &self,
        source_id: Uuid,
        code: SourceRuntimeErrorCode,
        message: &str,
    ) -> Result<(), AppError> {
        let mut runtime = match self.runtime.get_by_source_id(source_id).await? {
            Some(runtime) => runtime,
            None => return Ok(()),
        };
        runtime.operational_status = SourceOperationalStatus::Degraded;
        runtime.last_error_code = Some(code);
        runtime.last_error_message = Some(message.to_string());
        runtime.updated_at = Utc::now();
        self.runtime.upsert(&runtime).await
    }
}

impl<PRepo, EventRepo, RuntimeRepo, SecretRepo>
    super::netbox_provider_config::ProviderSecretResolver
    for OutboundService<PRepo, EventRepo, RuntimeRepo, SecretRepo>
where
    PRepo: ProviderRepository,
    EventRepo: OutboundEventRepository,
    RuntimeRepo: SourceRuntimeRepository,
    SecretRepo: SecretRepository,
{
    fn resolve_secret_credential(
        &self,
        provider_id: Uuid,
        field_key: &str,
    ) -> impl Future<Output = Result<Option<ResolvedCredential>, AppError>> + Send {
        async move {
            self.secret_repository
                .resolve_consumer_credential(SYNC_PROVIDER_CONSUMER_TYPE, provider_id, field_key)
                .await
        }
    }
}

fn site_detail_record(
    binding: &InventoryBinding,
    source: &SourceEntity,
    value: Value,
) -> Result<SourceRecord, AppError> {
    if !value
        .get("id")
        .and_then(Value::as_u64)
        .is_some_and(|id| id > 0 && id.to_string() == binding.identity.external_id)
        || value
            .get("object_type")
            .is_some_and(|kind| kind.as_str() != Some("dcim.site"))
    {
        return Err(AppError::Validation(
            "live_update:invalid_site_detail".into(),
        ));
    }
    record_from_value(binding.identity.domain_id, source, value)
}

fn site_scalar<'a>(record: &'a SourceRecord, field: &str) -> Option<&'a Value> {
    let value = record.fields.get(field)?;
    // NetBox can return a choice object for status; the write form is its value.
    if field == "status" && value.is_object() {
        return value.get("value").filter(|value| value.is_string());
    }
    (value.is_string() || value.is_null()).then_some(value)
}

fn site_update_supported(config: &MappingConfigDocument, sent: &BTreeMap<String, Value>) -> bool {
    let Ok(entity_mapping) = entity_mapping_for(config, InventoryEntity::Site) else {
        return false;
    };
    sent.iter().all(|(name, value)| {
        value.is_string()
            && matches!(
                name.as_str(),
                "name" | "slug" | "status" | "description" | "comments" | "facility"
            )
            && config.field_mappings.iter().any(|mapped| {
                let identity = serde_json::json!({"op": "identity", "args": [{"field": name}]});
                mapped.entity_mapping_id == entity_mapping.id
                    && mapped.source_field == *name
                    && mapped.target_field == *name
                    && mapped.forward_transform_json == identity
                    && mapped.reverse_transform_json.as_ref() == Some(&identity)
            })
    })
}

fn site_update_observations(
    config: &MappingConfigDocument,
    local: &LiveProjection,
    remote: &RemoteLiveProjection,
    state: &live_state::LiveSnapshot,
) -> Result<Vec<live_state::FieldAcknowledgement>, AppError> {
    Ok(observe_mapped_fields(
        config,
        InventoryEntity::Site,
        local,
        remote,
        &BTreeMap::new(),
        state.local_modified_at,
    )?
    .into_iter()
    .map(|(source_field, field)| live_state::FieldAcknowledgement {
        source_field,
        fingerprint: field.fingerprint,
        local: field.local,
        remote: field.remote,
        local_observed_at: field.local_modified,
        remote_observed_at: field.remote_modified,
    })
    .collect())
}

fn complete_site_observation(fields: &[live_state::FieldAcknowledgement]) -> bool {
    !fields.is_empty()
        && fields.iter().all(|field| {
            matches!(
                (&field.local, &field.remote),
                (Presence::Present(_), Presence::Present(_))
            )
        })
}

fn automatic_site_hold(
    plan: &LiveRecordPlan,
    evidence: &[live_state::FieldAcknowledgement],
    baselines: &BTreeMap<String, Baseline>,
    state: &live_state::LiveSnapshot,
) -> Option<&'static str> {
    if baselines.len() != evidence.len() {
        return Some("baseline_unknown");
    }
    let mut drifted = false;
    for field in evidence {
        let Some(saved) = baselines.get(&field.source_field).filter(|saved| {
            saved.fingerprint == field.fingerprint
                && matches!(
                    (&saved.local, &saved.remote),
                    (Presence::Present(_), Presence::Present(_))
                )
        }) else {
            return Some("baseline_unknown");
        };
        drifted |= !observations_equal(&field.remote, &saved.remote)
            || (!plan.remote_patch.contains_key(&field.source_field)
                && !observations_equal(&field.local, &saved.local));
    }
    if let RecordDecision::Hold { reason, .. } = &plan.decision {
        return Some(reason.as_str());
    }
    // Only the inbound transaction can apply WriteLocal. It must commit that
    // result and its baseline before a worker can send the remaining fields.
    if !plan.local_source_fields.is_empty() || drifted {
        return Some("manual_conflict");
    }
    // A second signal can settle only work that was already fully confirmed.
    if plan.remote_patch.is_empty()
        && (state.acknowledged_generation != state.local_generation
            || evidence
                .iter()
                .any(|field| !observations_equal(&field.local, &field.remote)))
    {
        return Some("manual_conflict");
    }
    None
}

fn confirmed_site_update(
    sent: &BTreeMap<String, Value>,
    record: &SourceRecord,
    before: &[live_state::FieldAcknowledgement],
    after: &[live_state::FieldAcknowledgement],
) -> bool {
    complete_site_observation(after)
        && before.len() == after.len()
        && before.iter().zip(after).all(|(old, current)| {
            old.source_field == current.source_field
                && old.fingerprint == current.fingerprint
                && match sent.get(&current.source_field) {
                    Some(expected) => {
                        site_scalar(record, &current.source_field) == Some(expected)
                            && current.local == old.local
                            && current.local == current.remote
                    }
                    // For automatic delivery both sides of each unsent field
                    // already matched their saved baselines before the PATCH.
                    None => current.local == old.local && current.remote == old.remote,
                }
        })
        && sent
            .keys()
            .all(|name| after.iter().any(|field| field.source_field == *name))
}

/// The single enabled entity mapping between one local entity and its remote
/// counterpart. The delete and the update guards resolve their fields through
/// it, so neither can pick a different mapping for the same binding.
fn entity_mapping_for<'a>(
    config: &'a crate::contexts::sync::domain::MappingConfigDocument,
    entity: InventoryEntity,
) -> Result<&'a crate::contexts::sync::domain::EntityMapping, AppError> {
    let mappings: Vec<_> = config
        .entity_mappings
        .iter()
        .filter(|mapping| {
            mapping.enabled
                && mapping.source_entity == entity.source_key()
                && mapping.target_entity == entity.target_key()
        })
        .collect();
    let [mapping] = mappings.as_slice() else {
        return Err(AppError::Validation("live_mutation:invalid_mapping".into()));
    };
    Ok(mapping)
}

fn outbound_payload_for_upsert(payload: &Value) -> Result<Value, AppError> {
    let mut payload = payload
        .as_object()
        .cloned()
        .ok_or_else(|| AppError::Validation("Outbound payload must be JSON object".to_string()))?;
    // Site's bounded outbound field scope excludes all identity and routing hints.
    payload.retain(|key, _| matches!(key.as_str(), "name" | "slug" | "status"));
    Ok(Value::Object(payload))
}

/// Check the catalogue, credential and policy ceilings for a proposed write.
fn ensure_outbound_capability<'a>(
    registry: &NetboxResourceRegistry,
    provider: &Provider,
    entity: InventoryEntity,
    operation: SourceOperation,
    fields: impl IntoIterator<Item = &'a str>,
) -> Result<(), AppError> {
    let source_entity = SourceEntity::new(entity.source_key())?;
    let catalogue = catalogue_from_registry(registry, std::slice::from_ref(&source_entity))?;
    let resource = catalogue
        .resource(&source_entity)
        .ok_or_else(|| AppError::Validation("Mapped NetBox resource is unavailable".into()))?;
    let credential = credential_grant_for(&catalogue.resources, provider.allows_remote_writes());
    let policy = CapabilityGrant::new(
        AccessGrant::known([
            SourceOperation::ReadOne,
            SourceOperation::ReadPage,
            SourceOperation::Create,
            SourceOperation::Update,
        ]),
        AccessGrant::known(
            catalogue
                .resources
                .iter()
                .flat_map(|resource| resource.fields.iter().map(|field| field.name.clone())),
        ),
    );
    let fields: Vec<String> = fields.into_iter().map(str::to_owned).collect();
    let rule = CapabilityGrant::new(
        AccessGrant::known([operation]),
        AccessGrant::known(fields.iter().cloned()),
    );
    let capability = resource.effective_capability(&credential, &rule, &policy)?;
    capability.ensure_request(operation, fields.iter().map(String::as_str))?;
    Ok(())
}

fn exponential_backoff_ms(base_ms: i64, attempts: i32) -> i64 {
    let exponent: u32 = attempts.saturating_sub(1).try_into().unwrap_or(0);
    let factor = 2_i64.saturating_pow(exponent.min(8));
    base_ms.saturating_mul(factor).clamp(base_ms, 300_000)
}
