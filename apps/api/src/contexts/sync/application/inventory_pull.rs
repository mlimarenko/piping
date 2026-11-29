//! Pull under an immutable mapping and a domain lease. Commit rows, bindings,
//! the report and terminal job state together.
//! No remote writes, webhook bootstrap or adoption by name.

use futures_util::future::BoxFuture;
use redis::aio::ConnectionManager;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use uuid::Uuid;

use super::commit_authorisation::{
    CommitPrincipal, PrincipalAuthority, PrincipalCommitAuthorisation,
};
use super::lock::{DomainLease, DomainLeaseError, LivenessFence};
use crate::contexts::sync::domain::inventory_selection::CompiledPullSelection;
use crate::contexts::sync::domain::inventory_sync::SelectedPullSnapshot;
use crate::contexts::sync::domain::{
    AccessGrant, CapabilityGrant, CommitPull, FieldMapping, InventoryCommitAuthorisation,
    InventoryEntity, InventorySource, LocalInventoryTarget, MappingConfigDocument, MappingRef,
    SourceEntity, SourceOperation, SourcePullActor, SourceSnapshot, SyncJob, SyncStatus,
    TransformDirection, evaluate_expression, piping_policy_grant,
};
use crate::contexts::sync::infrastructure::persistence::{
    MappingConfigurationRepository, SqlxSyncJobRepository, SyncJobRepository,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::observability::{instrument_span, operation_span};
use piping_inventory_domain::shared::request_context::RequestContext;

pub use crate::contexts::sync::domain::inventory_sync::collect_snapshot;

/// Require coverage before writes so an unmapped entity cannot be treated as
/// absent. If `data-flows` is unavailable, withhold its mappings and record
/// that capability in the snapshot instead of confirming absence.
pub fn require_full_manifest_coverage(
    document: &MappingConfigDocument,
    supported: &[SourceEntity],
) -> Result<Vec<SourceEntity>, AppError> {
    let mut enabled = Vec::new();
    for entity in &document.entity_mappings {
        if !entity.enabled {
            continue;
        }
        let parsed = SourceEntity::new(&entity.source_entity).map_err(|error| {
            AppError::Validation(format!(
                "entity mapping has an invalid source entity: {error}"
            ))
        })?;
        if !supported.contains(&parsed) {
            if is_optional_source_entity(&parsed) {
                continue;
            }
            return Err(AppError::Validation(format!(
                "Unsupported source entity '{}'",
                parsed.as_str()
            )));
        }
        if !enabled.contains(&parsed) {
            enabled.push(parsed);
        }
    }

    for supported_entity in supported {
        if !enabled.contains(supported_entity) {
            return Err(AppError::Validation(format!(
                "local inventory pull requires a mapping for every source entity; '{}' is missing",
                supported_entity.as_str()
            )));
        }
    }

    Ok(enabled)
}

/// A mapping may address a nested path (`custom_fields.site`, `tagged[0]`); the
/// catalogue declares the root field, so the gate asks for that root. Record
/// identity travels as the opaque `SourceIdentity`, never as a catalogue field,
/// so a derived resource need not declare an `id` field it does not contain.
pub fn requested_source_fields(
    document: &MappingConfigDocument,
) -> Result<BTreeMap<SourceEntity, BTreeSet<String>>, AppError> {
    let mut requested: BTreeMap<SourceEntity, BTreeSet<String>> = BTreeMap::new();
    for entity_mapping in document
        .entity_mappings
        .iter()
        .filter(|mapping| mapping.enabled)
    {
        let entity = SourceEntity::new(&entity_mapping.source_entity)?;
        let fields = requested.entry(entity).or_default();
        for field in document
            .field_mappings
            .iter()
            .filter(|field| field.entity_mapping_id == entity_mapping.id)
        {
            let root = field
                .source_field
                .split(['.', '['])
                .next()
                .unwrap_or(field.source_field.as_str());
            if !root.is_empty() {
                fields.insert(root.to_string());
            }
        }
    }
    Ok(requested)
}

/// Evaluate object selection before projecting the data allowed to feed mappings.
/// Predicate values read for selection do not become writable inputs.
pub(crate) async fn collect_selected_snapshot(
    source: &impl InventorySource,
    document: &MappingConfigDocument,
) -> Result<SelectedPullSnapshot, AppError> {
    document.target_sync_request().ensure_supported()?;
    if document.absence_policy.removes_source_owned_units() {
        return Err(AppError::Validation(
            "sync.selection_requires_non_destructive_policy".into(),
        ));
    }
    let selection = document
        .selection
        .as_ref()
        .ok_or_else(|| AppError::Validation("sync.selection:not_configured".into()))?;
    let catalogue = source.catalogue()?;
    let compiled = CompiledPullSelection::compile(document, &catalogue)?;
    let entities = source.supported_entities();
    let mapped = requested_source_fields(document)?;
    if mapped.keys().any(|entity| !entities.contains(entity)) {
        return Err(AppError::Validation(
            "sync.selection:resource_unavailable".into(),
        ));
    }
    let mut requested = mapped.clone();
    let mut unavailable = BTreeMap::<_, BTreeSet<_>>::new();
    let credential = source.credential_grant();
    let policy = piping_policy_grant(&catalogue.resources);
    for entity in selection.filters.keys() {
        let resource = catalogue
            .resource(entity)
            .ok_or_else(|| AppError::Validation("sync.selection:resource_unavailable".into()))?;
        let fields: BTreeSet<_> = selection.filter_fields(entity).map(str::to_owned).collect();
        let rule = CapabilityGrant::new(
            AccessGrant::known([SourceOperation::ReadPage]),
            AccessGrant::known(fields.iter().cloned()),
        );
        let capability = resource.effective_capability(&credential, &rule, &policy);
        for field in fields {
            if capability.as_ref().is_ok_and(|capability| {
                capability.allows_operation(SourceOperation::ReadPage)
                    && capability.allows_field(&field)
            }) {
                requested.entry(entity.clone()).or_default().insert(field);
            } else {
                unavailable.entry(entity.clone()).or_default().insert(field);
            }
        }
    }
    let collected = collect_snapshot(source, &entities, Some(&requested)).await?;
    Ok(SelectedPullSnapshot::evaluate(
        document,
        &compiled,
        collected.snapshot,
        &unavailable,
        &mapped,
    ))
}

/// The selected job consumes the exact batch its read-only preview pinned.
pub(crate) async fn preview_selected_pull<Target: LocalInventoryTarget>(
    source: &impl InventorySource,
    target: &Target,
    document: &MappingConfigDocument,
) -> Result<(SelectedPullSnapshot, Target::Batch), AppError> {
    let selected = collect_selected_snapshot(source, document).await?;
    let mut batch = target.prepare_selected_pull(document, &selected)?;
    target.preview_selected_pull(&mut batch).await?;
    Ok((selected, batch))
}

/// Whether a mapping entity belongs to the optional plugin namespace.
fn is_optional_source_entity(entity: &SourceEntity) -> bool {
    InventoryEntity::from_source_key(entity.as_str())
        .is_some_and(InventoryEntity::is_optional_source)
}

/// Evaluate every forward transform against the fetched snapshot before the
/// target writes. A configuration with an unmapped entity, an entity with no
/// field mappings, or a forward expression that cannot be evaluated on a real
/// record is rejected here.
pub fn validate_forward_expressions(
    document: &MappingConfigDocument,
    snapshot: &SourceSnapshot,
) -> Result<(), AppError> {
    for entity in &document.entity_mappings {
        if !entity.enabled {
            continue;
        }
        let source_entity = SourceEntity::new(&entity.source_entity)?;
        if InventoryEntity::from_source_key(source_entity.as_str())
            .is_some_and(InventoryEntity::is_membership)
        {
            continue;
        }
        let fields: Vec<&FieldMapping> = document
            .field_mappings
            .iter()
            .filter(|field| field.entity_mapping_id == entity.id)
            .collect();
        if fields.is_empty() {
            return Err(AppError::Validation(format!(
                "entity '{}' has no field mappings",
                source_entity.as_str()
            )));
        }

        for record in snapshot
            .records
            .iter()
            .filter(|record| record.entity() == &source_entity)
        {
            let sample = Value::Object(record.fields.clone());
            for field in &fields {
                evaluate_expression(
                    &field.forward_transform_json,
                    &sample,
                    TransformDirection::Forward,
                )
                .map_err(|error| {
                    AppError::Validation(format!(
                        "forward transform for '{}.{}' failed: {}",
                        source_entity.as_str(),
                        field.target_field,
                        error
                    ))
                })?;
            }
        }
    }
    Ok(())
}

/// A busy provider was rejected before a sync job was created.
#[derive(Debug, thiserror::Error)]
pub enum InventoryPullError {
    #[error("Sync already running for domain {0}")]
    Busy(Uuid),
    #[error(transparent)]
    Failed(#[from] AppError),
}

/// The occurrence is recorded only after the shared domain lease is held.
pub trait ScheduledPullAdmission: Send + Sync {
    fn record_job(&self, job_id: Uuid) -> BoxFuture<'_, Result<(), AppError>>;
    fn ensure_owned(&self) -> BoxFuture<'_, Result<(), AppError>>;
}

struct ScheduledFence {
    lease: Arc<DomainLease>,
    occurrence: Arc<dyn ScheduledPullAdmission>,
}

impl LivenessFence for ScheduledFence {
    fn ensure_live(&self) -> BoxFuture<'_, Result<(), AppError>> {
        Box::pin(async move {
            self.lease.ensure_live().await?;
            self.occurrence.ensure_owned().await
        })
    }
}

impl From<DomainLeaseError> for InventoryPullError {
    fn from(error: DomainLeaseError) -> Self {
        match error {
            DomainLeaseError::Busy(domain_id) => Self::Busy(domain_id),
            DomainLeaseError::Unavailable(error) => Self::Failed(error),
        }
    }
}

impl From<InventoryPullError> for AppError {
    fn from(error: InventoryPullError) -> Self {
        match error {
            InventoryPullError::Busy(domain_id) => DomainLeaseError::Busy(domain_id).into(),
            InventoryPullError::Failed(error) => error,
        }
    }
}

/// Orchestrates one local-inventory pull for an immutable mapping reference.
pub struct InventoryPullService<CRepo, Source, Target> {
    configs: CRepo,
    jobs: SqlxSyncJobRepository,
    source: Source,
    target: Target,
    redis: ConnectionManager,
    lock_ttl_seconds: usize,
    authority: Arc<dyn PrincipalAuthority>,
}

impl<CRepo, Source, Target> InventoryPullService<CRepo, Source, Target>
where
    CRepo: MappingConfigurationRepository,
    Source: InventorySource,
    Target: LocalInventoryTarget,
{
    pub fn new(
        configs: CRepo,
        jobs: SqlxSyncJobRepository,
        source: Source,
        target: Target,
        redis: ConnectionManager,
        lock_ttl_seconds: usize,
        authority: Arc<dyn PrincipalAuthority>,
    ) -> Self {
        Self {
            configs,
            jobs,
            source,
            target,
            redis,
            lock_ttl_seconds,
            authority,
        }
    }

    /// Run one pull on behalf of `request`. `mapping_version` is the immutable
    /// `"<logical_uuid>:<version>"` reference; there is no free-form legacy
    /// version.
    ///
    /// The caller's request travels with the job: the lease is wrapped in a
    /// [`PrincipalCommitAuthorisation`] so the writer re-checks the caller's
    /// current ceilings instead of trusting the lease alone.
    pub async fn run(
        &self,
        provider_id: Uuid,
        mapping_version: &str,
        request_context: RequestContext,
    ) -> Result<SyncJob, AppError> {
        self.run_with_admission(provider_id, mapping_version, request_context)
            .await
            .map_err(Into::into)
    }

    /// Run the same pull while distinguishing provider contention from failures.
    pub async fn run_with_admission(
        &self,
        provider_id: Uuid,
        mapping_version: &str,
        request_context: RequestContext,
    ) -> Result<SyncJob, InventoryPullError> {
        self.run_internal(provider_id, mapping_version, request_context.into(), None)
            .await
    }

    async fn run_internal(
        &self,
        provider_id: Uuid,
        mapping_version: &str,
        principal: CommitPrincipal,
        occurrence: Option<Arc<dyn ScheduledPullAdmission>>,
    ) -> Result<SyncJob, InventoryPullError> {
        let span = operation_span("sync.pull", &[("provider_id", provider_id.to_string())]);
        instrument_span(span, async {
            let reference = MappingRef::parse(mapping_version)?;
            let document = self
                .configs
                .get_document(reference.logical_id, reference.version_id)
                .await?
                .ok_or_else(|| AppError::NotFound("Mapping configuration not found".to_string()))?;

            if document.source_provider_id != provider_id {
                return Err(AppError::Validation(
                    "mapping configuration does not belong to the requested provider".to_string(),
                )
                .into());
            }
            if document.source_domain_id.is_nil() {
                return Err(AppError::Validation(
                    "mapping configuration has no resolved source domain".to_string(),
                )
                .into());
            }
            // Attribute the scheduled receipt to the admitted source principal.
            let completion_actor = match &principal {
                CommitPrincipal::InventorySource {
                    service_principal_id,
                    domain_id,
                } => {
                    if *domain_id != document.source_domain_id {
                        return Err(AppError::Forbidden(
                            "Schedule principal does not own the mapping domain".into(),
                        )
                        .into());
                    }
                    Some(SourcePullActor {
                        service_principal_id: *service_principal_id,
                    })
                }
                CommitPrincipal::User(_) => None,
            };
            if document.status != crate::contexts::sync::domain::MappingConfigurationStatus::Active
            {
                return Err(
                    AppError::Validation("Mapping configuration must be active".into()).into(),
                );
            }

            let request = document.target_sync_request();
            // Reject push/bidirectional/provider-target/non-NetBox-wins before
            // any source read.
            request.ensure_supported()?;

            let lease = DomainLease::acquire(
                self.redis.clone(),
                document.source_domain_id,
                self.lock_ttl_seconds,
            )
            .await?;
            let job = SyncJob {
                id: Uuid::now_v7(),
                provider_id,
                mapping_version: request.reference.to_wire(),
                status: SyncStatus::Running,
                started_at: Some(chrono::Utc::now()),
                finished_at: None,
                stats: serde_json::json!({}),
            };
            let result = lease
                .run(|lease| async {
                    let fence: Arc<dyn LivenessFence> = if let Some(occurrence) = occurrence {
                        occurrence.record_job(job.id).await?;
                        Arc::new(ScheduledFence { lease, occurrence })
                    } else {
                        lease
                    };
                    let authorisation = Arc::new(PrincipalCommitAuthorisation::new(
                        fence,
                        self.authority.clone(),
                        principal,
                    ));
                    let job = self.jobs.create(job.clone()).await?;
                    self.run_locked(job, &document, authorisation, completion_actor)
                        .await
                })
                .await;
            self.finish_run(job, result).await.map_err(Into::into)
        })
        .await
    }

    async fn run_locked(
        &self,
        job: SyncJob,
        document: &MappingConfigDocument,
        authorisation: Arc<dyn InventoryCommitAuthorisation>,
        completion_actor: Option<SourcePullActor>,
    ) -> Result<SyncJob, AppError> {
        authorisation.ensure_owned().await?;
        let (batch, traversal) = if document.selection.is_some() {
            let (_, batch) = preview_selected_pull(&self.source, &self.target, document).await?;
            (batch, None)
        } else {
            let supported = self.source.supported_entities();
            let enabled = require_full_manifest_coverage(document, &supported)?;
            let requested = requested_source_fields(document)?;
            let collected = collect_snapshot(&self.source, &enabled, Some(&requested)).await?;
            validate_forward_expressions(document, &collected.snapshot)?;
            let batch = self.target.prepare(document, &collected.snapshot)?;
            (batch, Some(collected.receipt))
        };
        authorisation.ensure_owned().await?;
        self.target
            .commit_pull(CommitPull {
                job,
                batch,
                traversal,
                authorisation,
                completion_actor,
            })
            .await
    }

    async fn finish_run(
        &self,
        mut job: SyncJob,
        result: Result<SyncJob, AppError>,
    ) -> Result<SyncJob, AppError> {
        match result {
            Ok(completed) => Ok(completed),
            Err(error) => {
                // A lost commit response must not turn a durable completed job into a failure.
                if let Some(persisted) = self.jobs.get_by_id(job.id).await?
                    && persisted.status == SyncStatus::Completed
                {
                    return Ok(persisted);
                }
                job.status = SyncStatus::Failed;
                job.finished_at = Some(chrono::Utc::now());
                job.stats = serde_json::json!({"failed_count": 1, "error_code": "PULL_FAILED"});
                if self.jobs.fail_if_running(&job).await?.is_none()
                    && let Some(persisted) = self.jobs.get_by_id(job.id).await?
                    && persisted.status == SyncStatus::Completed
                {
                    return Ok(persisted);
                }
                Err(error)
            }
        }
    }
}

/// Object-safe runner used by the REST wiring. The generic service stays
/// unboxed for direct callers; the route holds this trait object so it never
/// names the concrete target type.
pub trait InventoryPullRunner: Send + Sync {
    fn run_scheduled<'a>(
        &'a self,
        provider_id: Uuid,
        mapping_version: &'a str,
        principal: CommitPrincipal,
        occurrence: Arc<dyn ScheduledPullAdmission>,
    ) -> BoxFuture<'a, Result<SyncJob, InventoryPullError>>;

    /// Run a pull with typed lease admission for retrying callers.
    fn run_pull_with_admission<'a>(
        &'a self,
        provider_id: Uuid,
        mapping_version: &'a str,
        request: RequestContext,
    ) -> BoxFuture<'a, Result<SyncJob, InventoryPullError>>;

    /// Adapt pull admission to the existing request error contract.
    fn run_pull<'a>(
        &'a self,
        provider_id: Uuid,
        mapping_version: &'a str,
        request: RequestContext,
    ) -> BoxFuture<'a, Result<SyncJob, AppError>> {
        Box::pin(async move {
            self.run_pull_with_admission(provider_id, mapping_version, request)
                .await
                .map_err(Into::into)
        })
    }
}

impl<CRepo, Source, Target> InventoryPullRunner for InventoryPullService<CRepo, Source, Target>
where
    CRepo: MappingConfigurationRepository,
    Source: InventorySource,
    Target: LocalInventoryTarget,
{
    fn run_scheduled<'a>(
        &'a self,
        provider_id: Uuid,
        mapping_version: &'a str,
        principal: CommitPrincipal,
        occurrence: Arc<dyn ScheduledPullAdmission>,
    ) -> BoxFuture<'a, Result<SyncJob, InventoryPullError>> {
        Box::pin(self.run_internal(provider_id, mapping_version, principal, Some(occurrence)))
    }

    fn run_pull_with_admission<'a>(
        &'a self,
        provider_id: Uuid,
        mapping_version: &'a str,
        request: RequestContext,
    ) -> BoxFuture<'a, Result<SyncJob, InventoryPullError>> {
        Box::pin(InventoryPullService::run_with_admission(
            self,
            provider_id,
            mapping_version,
            request,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contexts::sync::domain::{
        MappingDirection, MappingTarget, SourceIdentity, SourcePage, SourceRecord,
    };
    use serde_json::json;

    #[test]
    fn only_lease_contention_is_a_busy_pull() {
        let domain = Uuid::now_v7();
        assert!(matches!(
            InventoryPullError::from(DomainLeaseError::Busy(domain)),
            InventoryPullError::Busy(id) if id == domain
        ));
        assert!(matches!(
            InventoryPullError::from(DomainLeaseError::Unavailable(AppError::Conflict(
                "other conflict".into()
            ))),
            InventoryPullError::Failed(AppError::Conflict(_))
        ));
        assert!(matches!(
            AppError::from(InventoryPullError::Busy(domain)),
            AppError::Conflict(_)
        ));
    }

    struct FakeSource {
        entities: Vec<SourceEntity>,
        pages: Vec<SourcePage>,
    }

    impl crate::contexts::sync::domain::inventory_sync::inventory_source_seal::Sealed for FakeSource {}

    impl InventorySource for FakeSource {
        fn supported_entities(&self) -> Vec<SourceEntity> {
            self.entities.clone()
        }

        async fn fetch_page(
            &self,
            entity: &SourceEntity,
            cursor: Option<&str>,
        ) -> Result<SourcePage, AppError> {
            let index = cursor
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            let _ = entity;
            self.pages
                .get(index)
                .cloned()
                .ok_or_else(|| AppError::Validation("fixture page unavailable".into()))
        }
    }

    fn entity(raw: &str) -> SourceEntity {
        SourceEntity::new(raw).expect("valid entity")
    }

    #[tokio::test]
    async fn collect_snapshot_follows_cursors_until_exhausted() {
        let provider_id = Uuid::now_v7();
        let record = |id: &str| SourceRecord {
            identity: SourceIdentity::new(provider_id, entity("dcim.sites"), id).expect("identity"),
            fields: serde_json::Map::new(),
        };
        let source = FakeSource {
            entities: vec![entity("dcim.sites")],
            pages: vec![
                SourcePage {
                    records: vec![record("1")],
                    next_cursor: Some("1".to_string()),
                },
                SourcePage {
                    records: vec![record("2")],
                    next_cursor: None,
                },
            ],
        };
        let collected = collect_snapshot(&source, &[entity("dcim.sites")], None)
            .await
            .expect("snapshot");
        assert_eq!(collected.snapshot.len(), 2);
        assert_eq!(collected.receipt.traversed().len(), 1);
        assert_eq!(
            collected.receipt.counts(),
            &[crate::contexts::sync::domain::EntityTraversal {
                entity: entity("dcim.sites"),
                pages: 2,
                records: 2,
            }],
            "two fetched pages and both records are counted for the read entity"
        );
    }

    #[tokio::test]
    async fn collect_snapshot_rejects_duplicate_identity_and_stalled_cursor() {
        let provider = Uuid::now_v7();
        let record = SourceRecord::new(
            SourceIdentity::new(provider, entity("dcim.sites"), "1").expect("identity"),
            serde_json::Map::new(),
        );
        let duplicate = FakeSource {
            entities: vec![entity("dcim.sites")],
            pages: vec![
                SourcePage {
                    records: vec![record.clone()],
                    next_cursor: Some("1".into()),
                },
                SourcePage {
                    records: vec![record],
                    next_cursor: None,
                },
            ],
        };
        assert!(
            collect_snapshot(&duplicate, &duplicate.entities, None)
                .await
                .is_err()
        );
        let stalled = FakeSource {
            entities: vec![entity("dcim.sites")],
            pages: vec![
                SourcePage {
                    records: vec![],
                    next_cursor: Some("1".into()),
                },
                SourcePage {
                    records: vec![],
                    next_cursor: Some("1".into()),
                },
            ],
        };
        assert!(
            collect_snapshot(&stalled, &stalled.entities, None)
                .await
                .is_err()
        );
        let failed_page = FakeSource {
            entities: vec![entity("dcim.sites")],
            pages: vec![SourcePage {
                records: vec![],
                next_cursor: Some("1".into()),
            }],
        };
        assert!(
            collect_snapshot(&failed_page, &failed_page.entities, None)
                .await
                .is_err()
        );
    }

    fn document(entity_name: &str, forward: Value) -> MappingConfigDocument {
        use crate::contexts::sync::domain::{
            ConflictMode, EntityMapping, MappingConfigurationStatus,
        };
        let logical_id = Uuid::now_v7();
        let entity_id = Uuid::now_v7();
        let source_domain_id = Uuid::now_v7();
        MappingConfigDocument {
            absence_policy: Default::default(),
            selection: None,
            reference: MappingRef::new(logical_id, 1),
            name: "preset".to_string(),
            description: None,
            source_provider_id: source_domain_id,
            source_domain_id,
            target: MappingTarget::LocalInventory,
            status: MappingConfigurationStatus::Active,
            direction: MappingDirection::Pull,
            conflict_mode: ConflictMode::SourceWins,
            created_by: None,
            created_at: chrono::Utc::now(),
            retired_at: None,
            entity_mappings: vec![EntityMapping {
                id: entity_id,
                mapping_config_logical_id: logical_id,
                mapping_config_version_id: 1,
                source_entity: entity_name.to_string(),
                target_entity: "piping.inventory.site".to_string(),
                enabled: true,
                created_at: chrono::Utc::now(),
            }],
            field_mappings: vec![FieldMapping {
                id: Uuid::now_v7(),
                entity_mapping_id: entity_id,
                source_field: "name".to_string(),
                target_field: "name".to_string(),
                forward_transform_json: forward,
                reverse_transform_json: None,
                round_trip_critical: false,
                created_at: chrono::Utc::now(),
            }],
        }
    }

    struct SelectionFixtureSource {
        catalogue: crate::contexts::sync::domain::SourceCatalogue,
        records: Vec<SourceRecord>,
        readable_fields: BTreeSet<String>,
    }

    impl crate::contexts::sync::domain::inventory_sync::inventory_source_seal::Sealed
        for SelectionFixtureSource
    {
    }

    impl InventorySource for SelectionFixtureSource {
        fn supported_entities(&self) -> Vec<SourceEntity> {
            self.catalogue
                .resources
                .iter()
                .map(|resource| resource.entity.clone())
                .collect()
        }

        fn catalogue(&self) -> Result<crate::contexts::sync::domain::SourceCatalogue, AppError> {
            Ok(self.catalogue.clone())
        }

        fn credential_grant(&self) -> CapabilityGrant {
            CapabilityGrant::new(
                AccessGrant::known([SourceOperation::ReadPage]),
                AccessGrant::known(self.readable_fields.iter().cloned()),
            )
        }

        async fn fetch_page(
            &self,
            entity: &SourceEntity,
            _cursor: Option<&str>,
        ) -> Result<SourcePage, AppError> {
            Ok(SourcePage {
                records: self
                    .records
                    .iter()
                    .filter(|record| record.entity() == entity)
                    .cloned()
                    .collect(),
                next_cursor: None,
            })
        }
    }

    #[tokio::test]
    async fn inventory_selection_source_projection_and_mapping_pin() {
        use crate::contexts::sync::domain::inventory_selection::{
            FieldPredicate, ObjectSelection, PullSelection, SelectionReason,
        };
        use crate::contexts::sync::domain::{
            InventoryValue, ScalarType, SourceCatalogue, SourceCoverage, SourceFieldSchema,
            SourceResourceSchema, SourceValueSchema, TypedInventoryBatch, TypedInventoryRow,
        };
        use crate::contexts::sync::infrastructure::persistence::local_inventory_target::LocalInventoryCatalog;

        let entity = entity("virtualization.virtual-machines");
        let mut config = document(
            entity.as_str(),
            json!({"op":"identity","args":[{"field":"name"}]}),
        );
        config.entity_mappings[0].target_entity = InventoryEntity::VirtualMachine.target_key();
        config.selection = Some(PullSelection {
            filters: BTreeMap::from([(
                entity.clone(),
                ObjectSelection {
                    include: vec![FieldPredicate {
                        field: "pool".into(),
                        equals: Some(json!("prod")),
                        contains: None,
                    }],
                    ..ObjectSelection::default()
                },
            )]),
        });
        let mut source = SelectionFixtureSource {
            catalogue: SourceCatalogue {
                resources: [
                    entity.clone(),
                    SourceEntity::new("virtualization.clusters").unwrap(),
                ]
                .into_iter()
                .map(|entity| SourceResourceSchema {
                    entity,
                    operations: BTreeSet::from([SourceOperation::ReadPage]),
                    unmapped_operations: BTreeSet::new(),
                    fields: ["name", "pool"]
                        .into_iter()
                        .map(|name| SourceFieldSchema {
                            name: name.into(),
                            value: SourceValueSchema::Scalar {
                                scalar: ScalarType::Text,
                            },
                            required: true,
                            nullable: false,
                            read_only: true,
                            constraints: Default::default(),
                            unit: None,
                            description: String::new(),
                        })
                        .collect(),
                    event_model: None,
                })
                .collect(),
                coverage: SourceCoverage::Complete,
            },
            records: [config.source_domain_id, Uuid::now_v7()]
                .into_iter()
                .map(|domain| {
                    SourceRecord::new(
                    SourceIdentity::new(domain, entity.clone(), "42").unwrap(),
                        json!({"name":"selected", "pool":"prod", "notes":"not a mapping input", "tags":["retained"]})
                    .as_object().unwrap().clone(),
                )
                })
                .collect(),
            readable_fields: ["name".into(), "pool".into()].into_iter().collect(),
        };

        let selected = collect_selected_snapshot(&source, &config).await.unwrap();
        assert_eq!(selected.stats().included, 1);
        assert_eq!(selected.stats().excluded, 1);
        assert!(selected.snapshot().coverage.is_none());
        assert_eq!(
            Value::Object(selected.snapshot().records[0].fields.clone()),
            json!({"name":"selected"})
        );
        let target = LocalInventoryCatalog::new(
            sqlx::PgPool::connect_lazy("postgres://127.0.0.1/pip486-not-used").unwrap(),
        );
        let batch = target.prepare_selected_pull(&config, &selected).unwrap();
        let [row] = batch.rows() else {
            panic!("one VM must be prepared");
        };
        let vm = InventoryEntity::VirtualMachine;
        assert_eq!(
            row.value(vm.field("name").unwrap()),
            Some(&InventoryValue::Text {
                value: "selected".into()
            })
        );
        assert!(row.value(vm.field("comments").unwrap()).is_none());
        assert!(selected.matches(&config));

        source.readable_fields.remove("pool");
        let limited = collect_selected_snapshot(&source, &config).await.unwrap();
        assert_eq!(limited.stats().unknown, 1);
        assert_eq!(limited.stats().excluded, 1);
        assert!(limited.snapshot().records.is_empty());
        assert!(matches!(
            &limited.decisions()[0].reason,
            SelectionReason::IncludeUnknown { field } if field == "pool"
        ));

        let mut revised_filter = config.clone();
        revised_filter
            .selection
            .as_mut()
            .unwrap()
            .filters
            .get_mut(&entity)
            .unwrap()
            .include[0]
            .equals = Some(json!("stage"));
        assert!(!selected.matches(&revised_filter));
        config.field_mappings.clear();
        assert!(!selected.matches(&config));
    }

    struct EmptyManifestSource {
        provider: Uuid,
        entities: Vec<SourceEntity>,
    }

    impl crate::contexts::sync::domain::inventory_sync::inventory_source_seal::Sealed
        for EmptyManifestSource
    {
    }

    impl InventorySource for EmptyManifestSource {
        fn supported_entities(&self) -> Vec<SourceEntity> {
            self.entities.clone()
        }
        fn source_provider_id(&self) -> Option<Uuid> {
            Some(self.provider)
        }
        async fn fetch_page(
            &self,
            entity: &SourceEntity,
            cursor: Option<&str>,
        ) -> Result<SourcePage, AppError> {
            if !self.entities.contains(entity) || cursor.is_some() {
                return Err(AppError::Validation(
                    "fixture collection unavailable".into(),
                ));
            }
            Ok(SourcePage {
                records: vec![],
                next_cursor: None,
            })
        }
    }

    #[tokio::test]
    async fn collector_distinguishes_complete_empty_manifest_from_omission() {
        let source = EmptyManifestSource {
            provider: Uuid::now_v7(),
            entities: InventoryEntity::core()
                .chain([
                    InventoryEntity::TaggedObject,
                    InventoryEntity::CableTermination,
                ])
                .map(|entity| SourceEntity::new(entity.source_key()).expect("catalog key"))
                .collect(),
        };
        let collected = collect_snapshot(&source, &source.entities, None)
            .await
            .expect("complete manifest");
        let receipt = collected.receipt.clone();
        let snapshot = collected.snapshot;
        let coverage = snapshot.coverage.as_ref().expect("collector evidence");
        assert_eq!(coverage.completed_entities().len(), source.entities.len());
        assert!(snapshot.records.is_empty());
        assert!(
            collect_snapshot(&source, &source.entities[1..], None)
                .await
                .is_err()
        );

        let mut config = document("dcim.sites", json!({}));
        config.source_provider_id = source.provider;
        let template = config.entity_mappings[0].clone();
        config.entity_mappings = source
            .entities
            .iter()
            .map(|entity| {
                let mut mapping = template.clone();
                mapping.id = Uuid::now_v7();
                mapping.source_entity = entity.as_str().to_owned();
                mapping.target_entity = InventoryEntity::from_source_key(entity.as_str())
                    .expect("catalog entity")
                    .target_key();
                mapping
            })
            .collect();
        config.field_mappings.clear();
        assert!(coverage.matches(&snapshot, &config));
        let batch = crate::contexts::sync::infrastructure::persistence::local_inventory_target::assess_preparation(&config, &snapshot)
            .batch.expect("empty manifest prepares");
        assert_eq!(
            batch
                .source_coverage()
                .expect("batch coverage")
                .completed_entities()
                .len(),
            source.entities.len()
        );
        assert_eq!(batch.mapping_digest(), config.content_digest());
        let mut wrong_provider = config.clone();
        wrong_provider.source_provider_id = Uuid::now_v7();
        assert!(!coverage.matches(&snapshot, &wrong_provider));
        let mut modified_snapshot = snapshot.clone();
        modified_snapshot.records.push(SourceRecord::new(
            SourceIdentity::new(source.provider, entity("dcim.sites"), "1").expect("identity"),
            serde_json::Map::new(),
        ));
        assert!(!coverage.matches(&modified_snapshot, &config));
        config.entity_mappings.pop();
        assert!(!coverage.matches(&snapshot, &config));
    }

    #[test]
    fn unsealed_snapshot_cannot_prepare_destructive_policy() {
        use crate::contexts::sync::domain::{AbsencePolicy, inventory_preflight::FindingCode};
        use crate::contexts::sync::infrastructure::persistence::local_inventory_target::assess_preparation;

        let mut config = document("dcim.sites", json!({}));
        config.field_mappings.clear();
        let snapshot = SourceSnapshot::unsealed(vec![]);
        let retained = assess_preparation(&config, &snapshot)
            .batch
            .expect("retain import");
        assert!(retained.source_coverage().is_none());
        config.absence_policy = AbsencePolicy::DeleteSourceOwned;
        let result = assess_preparation(&config, &snapshot);
        assert!(result.batch.is_none());
        assert!(
            result
                .findings
                .iter()
                .any(|finding| finding.code == FindingCode::SourceAuthorityUnattested)
        );
    }

    #[test]
    fn full_manifest_coverage_rejects_a_missing_entity() {
        let doc = document(
            "dcim.sites",
            json!({"op": "identity", "args": [{"field": "name"}]}),
        );
        let error =
            require_full_manifest_coverage(&doc, &[entity("dcim.sites"), entity("dcim.regions")])
                .expect_err("missing entity must be rejected");
        assert!(error.to_string().contains("dcim.regions"));
    }

    #[test]
    fn forward_expression_is_evaluated_on_real_records() {
        let provider_id = Uuid::now_v7();
        let mut doc = document(
            "dcim.sites",
            json!({"op": "identity", "args": [{"field": "name"}]}),
        );
        doc.source_provider_id = provider_id;
        let snapshot = SourceSnapshot {
            coverage: None,
            records: vec![SourceRecord {
                identity: SourceIdentity::new(provider_id, entity("dcim.sites"), "1")
                    .expect("identity"),
                fields: json!({ "name": "north" })
                    .as_object()
                    .cloned()
                    .expect("object"),
            }],
        };
        validate_forward_expressions(&doc, &snapshot).expect("forward expression evaluates");
    }
}
