//! Sync persistence modules with their re-exports.
pub mod capture;
pub mod live_state;
pub mod local_inventory_target;
pub mod repositories;

pub use capture::{
    SqlxCapturedChangeRepository, attach_all_capture_triggers, attach_entity_capture_trigger,
    detach_all_capture_triggers, detach_entity_capture_trigger,
};

pub use repositories::{
    DuePullSchedule, JournalEchoMatch, MAPPING_CONFIGURATION_COLUMNS, MappingConfigDocument,
    MappingConfigurationListFilters, MappingConfigurationRepository, OccurrenceResult,
    OutboundEventRepository, OutboxQueueSnapshot, PROVIDER_COLUMNS, ProviderGenerationState,
    ProviderListFilter, ProviderRepository, ProviderRequestJournalRepository, PullOccurrence,
    PullSchedule, SourceBootstrapStateRepository, SourceRuntimeRepository,
    SqlxMappingConfigurationRepository, SqlxOutboundEventRepository, SqlxProviderRepository,
    SqlxProviderRequestJournalRepository, SqlxPullScheduleRepository,
    SqlxSourceBootstrapStateRepository, SqlxSourceRuntimeRepository, SqlxSyncJobRepository,
    SqlxWebhookEventRepository, SyncJobRepository, WebhookEventRepository, outbox_queue_snapshot,
};
