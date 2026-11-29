use uuid::Uuid;

use crate::contexts::sync::domain::{
    InboundWebhookEvent, InventoryBinding, MappingRef, OutboundEvent, OutboundEventCounters,
    PendingSupersede, Provider, SourceRuntime, SyncJob, SyncJobStep,
};
use piping_inventory_domain::access_control::domain::principal::ServicePrincipalStatus;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::shared::list_query::SortSpec;

#[derive(Debug, Clone, Default)]
pub struct ProviderListFilter {
    pub provider_type: Vec<String>,
    pub is_enabled: Vec<bool>,
    /// Free-text focus over the provider name and type, the same approved
    /// columns the portal search source matches.
    pub search: Option<String>,
}

/// Provider fields a source generation is bound to, locked for one transaction.
#[derive(Debug, Clone)]
pub struct ProviderGenerationState {
    pub is_enabled: bool,
    pub config: serde_json::Value,
}

pub trait ProviderRepository: Send + Sync {
    /// Read the transport's assigned principal within its expected domain.
    fn domain_principal(
        &self,
        provider_id: Uuid,
        domain_id: Uuid,
        enabled: Option<bool>,
    ) -> impl Future<Output = Result<Option<Uuid>, AppError>> + Send;
    /// Change only the principal still attached to this provider and domain.
    fn update_domain_principal_status(
        &self,
        provider_id: Uuid,
        domain_id: Uuid,
        principal_id: Uuid,
        status: ServicePrincipalStatus,
    ) -> impl Future<Output = Result<bool, AppError>> + Send;
    fn get_by_id(
        &self,
        provider_id: Uuid,
    ) -> impl Future<Output = Result<Option<Provider>, AppError>> + Send;
    fn list(&self) -> impl Future<Output = Result<Vec<Provider>, AppError>> + Send;
    fn list_paginated(
        &self,
        limit: usize,
        offset: usize,
        sort: Option<SortSpec>,
        filter: ProviderListFilter,
    ) -> impl Future<Output = Result<Vec<Provider>, AppError>> + Send;
    fn count(
        &self,
        filter: ProviderListFilter,
    ) -> impl Future<Output = Result<usize, AppError>> + Send;
    fn create(&self, provider: Provider)
    -> impl Future<Output = Result<Provider, AppError>> + Send;
    fn update(&self, provider: Provider)
    -> impl Future<Output = Result<Provider, AppError>> + Send;
    fn delete(&self, provider_id: Uuid) -> impl Future<Output = Result<(), AppError>> + Send;
    fn set_enabled(
        &self,
        provider_id: Uuid,
        is_enabled: bool,
    ) -> impl Future<Output = Result<Provider, AppError>> + Send;
    /// Provider fields a source generation is bound to, read under a share lock in
    /// the caller's transaction so the check cannot drift before its commit.
    fn lock_generation_state(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        provider_id: Uuid,
    ) -> impl Future<Output = Result<Option<ProviderGenerationState>, AppError>> + Send;
}

/// One bounded window of receipt candidates for a census.
#[derive(Debug)]
pub struct CensusCandidateBatch {
    /// Rows the query returned, including receipts whose statistics did not
    /// decode. A caller uses this to tell an exhausted area from a saturated
    /// window.
    pub scanned: usize,
    /// Candidates whose statistics decoded; the typed census projection decides
    /// which one proves an observation.
    pub jobs: Vec<SyncJob>,
}

#[derive(Debug)]
pub struct SyncJobListRow {
    pub id: Uuid,
    pub mapping_version: String,
    pub status: String,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug)]
pub struct SyncJobPage {
    pub items: Vec<SyncJobListRow>,
    pub total: i64,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait SyncJobRepository: Send + Sync {
    async fn create(&self, job: SyncJob) -> Result<SyncJob, AppError>;
    async fn update(&self, job: SyncJob) -> Result<SyncJob, AppError>;
    async fn get_by_id(&self, job_id: Uuid) -> Result<Option<SyncJob>, AppError>;
    /// The most recent job for a provider, bounded to one row.
    async fn latest_for_provider(&self, provider_id: Uuid) -> Result<Option<SyncJob>, AppError>;
    /// Page of one existing provider's jobs, ordered like `latest_for_provider`.
    /// `None` means the provider does not exist, not an empty job page.
    async fn list_for_provider(
        &self,
        provider_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> Result<Option<SyncJobPage>, AppError>;
    /// The newest completed live-traversal runs of one unchanged area (provider
    /// plus immutable mapping reference) whose receipt withheld nothing.
    ///
    /// The page is a coarse candidate set: the caller validates each receipt with
    /// the canonical typed census projection, so a newer partial, transfer,
    /// legacy or malformed run is skipped instead of hiding an older valid
    /// observation. A receipt whose statistics cannot be decoded is omitted from
    /// the page rather than failing it, and `scanned` still counts it, so a
    /// caller never mistakes a saturated window for an exhausted area.
    async fn confirmed_census_candidates(
        &self,
        provider_id: Uuid,
        mapping_version: &str,
        limit: i64,
    ) -> Result<CensusCandidateBatch, AppError>;
    async fn upsert_step(&self, step: SyncJobStep) -> Result<SyncJobStep, AppError>;
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait SourceRuntimeRepository: Send + Sync {
    async fn get_by_source_id(&self, source_id: Uuid) -> Result<Option<SourceRuntime>, AppError>;
    async fn upsert(&self, runtime: &SourceRuntime) -> Result<(), AppError>;
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait WebhookEventRepository: Send + Sync {
    async fn get_by_dedup_key(
        &self,
        source_id: Uuid,
        dedup_key: &str,
    ) -> Result<Option<InboundWebhookEvent>, AppError>;
    async fn create(&self, event: &InboundWebhookEvent) -> Result<(), AppError>;
    /// Guarded journal transition: the one owner of the event state machine.
    ///
    /// `from` lists the only states this caller may leave. A terminal state
    /// (`applied`/`ignored`/`deduplicated`) is never overwritten; when the
    /// predicate misses, the stored state is returned so the caller reports the
    /// truth instead of inventing a failure.
    async fn transition_status(
        &self,
        source_id: Uuid,
        event_id: Uuid,
        from: &[crate::contexts::sync::domain::InboundWebhookEventStatus],
        to: crate::contexts::sync::domain::InboundWebhookEventStatus,
        last_error: Option<&str>,
    ) -> Result<crate::contexts::sync::domain::InboundWebhookEventStatus, AppError>;
    /// Delete events older than `days` days. Returns the number of rows pruned.
    async fn prune_older_than(&self, days: i64) -> Result<u64, AppError>;
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait OutboundEventRepository: Send + Sync {
    async fn enqueue(&self, event: &OutboundEvent) -> Result<(), AppError>;
    /// Enqueue inside the caller's transaction so a capture acknowledgement and
    /// its delivery work commit together.
    async fn enqueue_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: &OutboundEvent,
    ) -> Result<(), AppError>;
    async fn list_pending(&self, limit: usize) -> Result<Vec<OutboundEvent>, AppError>;
    async fn claim(&self, event_id: Uuid) -> Result<Option<OutboundEvent>, AppError>;
    async fn begin_create_attempt(
        &self,
        event: &OutboundEvent,
        local_id: Uuid,
    ) -> Result<bool, AppError>;
    /// Persist the marker on a separate connection. The caller holds the exact
    /// transport row `FOR SHARE`, but has not yet locked the event row.
    async fn begin_site_update_attempt(
        &self,
        event: &OutboundEvent,
        binding: &InventoryBinding,
        mapping: &MappingRef,
        revision: i64,
        generation: i64,
        authorized_resolution: bool,
    ) -> Result<Option<serde_json::Value>, AppError>;
    /// Verify the reserved command and retain its claim lock until this
    /// transaction ends. A new claim must not replace a dispatching owner.
    async fn lock_site_update_attempt(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: &OutboundEvent,
        marker: &serde_json::Value,
    ) -> Result<(), AppError>;
    async fn finish_site_update_attempt(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: &OutboundEvent,
        confirmed: bool,
    ) -> Result<(), AppError>;
    /// Settle a wake-up without a PATCH after the caller proves both sides
    /// match under the domain lock. A possible attempt for this binding blocks it.
    async fn complete_unchanged_site_update(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: &OutboundEvent,
        binding: &InventoryBinding,
        mapping: &MappingRef,
    ) -> Result<bool, AppError>;
    /// Cancel never-attempted work for a native row that no longer exists. Work
    /// with a claim or a prior POST attempt stays authoritative.
    async fn supersede_unattempted_local(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        source_id: Uuid,
        resource_type: &str,
        local_id: Uuid,
    ) -> Result<PendingSupersede, AppError>;
    async fn complete(
        &self,
        event: &OutboundEvent,
        change: crate::contexts::sync::domain::OutboundBindingChange,
        authorisation: &dyn crate::contexts::sync::domain::InventoryCommitAuthorisation,
    ) -> Result<(), AppError>;
    async fn mark_failed(
        &self,
        event: &OutboundEvent,
        attempts: i32,
        next_attempt_at: Option<chrono::DateTime<chrono::Utc>>,
        last_error: Option<&str>,
    ) -> Result<(), AppError>;
    async fn replay_dead_letter(&self, source_id: Uuid, limit: usize) -> Result<usize, AppError>;
    async fn get_counters(&self, source_id: Uuid) -> Result<OutboundEventCounters, AppError>;
}
