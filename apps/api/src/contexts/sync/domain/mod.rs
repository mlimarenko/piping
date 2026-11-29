//! Sync domain models for sources, mappings, inventory and jobs, with their re-exports.
pub mod absence;
pub mod capture;
pub mod entity_mapping;
pub mod field_mapping;
pub mod inbound_event;
pub mod inventory_export;
pub mod inventory_preflight;
pub mod inventory_selection;
pub mod inventory_sync;
pub mod inventory_target_schema;
pub mod inventory_transfer;
pub mod live_decision;
pub mod mapping_configuration;
pub mod outbound_event;
pub mod ownership;
pub mod provider;
pub mod provider_request_journal;
pub mod run_census;
pub mod run_coverage;
pub mod source_bootstrap_state;
pub mod source_catalogue;
pub mod source_runtime;
pub mod sync_job;
pub mod transform;

pub use absence::{
    AbsencePolicy, AbsenceRecord, ReconciliationReport, SourceGeneration, SourceGenerationInputs,
};
pub use capture::{CaptureDestination, CaptureOperation, CapturedChange};
pub use entity_mapping::{EntityMapping, live_entity_mapping, model_matches_source_entity};
pub use field_mapping::FieldMapping;
pub use inbound_event::{InboundWebhookEvent, InboundWebhookEventStatus};
pub use inventory_sync::{
    CollectedSnapshot, CommitOrigin, CommitPull, InventoryBinding, InventoryCommitAuthorisation,
    InventoryCommitOperation, InventoryCommitStats, InventoryIdentity, InventorySource,
    InventoryValue, LiveApplyOutcome, LiveEventAck, LiveProjection, LocalInventoryCatalogView,
    EntityTraversal, LocalInventoryResource, LocalInventoryResourceField, LocalInventoryTarget,
    MappingConfigDocument, MappingRef, MappingTarget, OutboundBindingChange, RemoteLiveProjection,
    SourceEntity, SourceIdentity, SourcePage, SourcePullActor, SourceRecord, SourceSnapshot,
    SyncScope, TargetSyncRequest, TraversalReceipt, TypedInventoryBatch, TypedInventoryRow,
};
pub use inventory_target_schema::{
    Absent, ENTITIES, EntityMeta, FieldKind, FieldSpec, InventoryEntity, InventoryField, PgType,
    TAGGED_OBJECT_SOURCE_KEY,
};
pub use inventory_transfer::{
    PinnedTransferDescriptor, RetainAbsencePolicy, RetainedAbsence, TRANSFER_FORMAT_VERSION,
    TransferApproval, TransferDescriptor, TransferOperator, TransferOutcome, TransferReceipt,
    TransferReceiptStats, TransferRunState, TransferScope, TransferTarget, artifact_digest,
};
pub use live_decision::{
    Baseline, FieldAction, FieldObservation, HoldReason, LiveRecordPlan, Presence, RecordDecision,
    decide_record, field_fingerprint, observations_equal, observe_mapped_fields,
    plan_mapped_record,
};
pub use mapping_configuration::{
    ConflictMode, MappingConfiguration, MappingConfigurationStatus, MappingDirection,
};
pub use outbound_event::{
    OutboundEvent, OutboundEventCounters, OutboundEventStatus, PendingSupersede,
};
pub use ownership::{
    AppliedUnitState, CableEnd, NO_UNIT_MEMBER, NativeUnit, NativeUnitKind, OwnershipState,
    RelinquishReason, UNIT_DIGEST_VERSION, UnitDigest, UnitMint, UnitOwnership,
};
pub use provider::{
    CustomProviderConfig, Provider, ProviderType, SYNC_PROVIDER_CONSUMER_TYPE,
    SYNC_PROVIDER_FIELD_KEY_API_TOKEN, SYNC_PROVIDER_FIELD_KEY_WEBHOOK_SECRET,
    parse_custom_provider_config,
};
pub use provider_request_journal::{JournalState, ProviderRequestJournalEntry};
pub use run_census::SyncRunCensus;
pub use run_coverage::{CoverageReason, SyncRunCoverage};
pub use source_bootstrap_state::{SourceBootstrapState, SourceBootstrapStateStatus};
pub use source_catalogue::{
    AccessGrant, CapabilityGrant, CapabilityLayer, EffectiveCapability, RelationCardinality,
    ScalarType, SourceCapabilityError, SourceCatalogue, SourceChoice, SourceCoverage,
    SourceFieldConstraints, SourceFieldSchema, SourceOperation, SourceReadOneRequest,
    SourceReadPageRequest, SourceRecordId, SourceResourceSchema, SourceValueError,
    SourceValueSchema, credential_grant_for, piping_policy_grant,
};
pub use source_runtime::{
    SourceBootstrapStatus, SourceOperationalStatus, SourceRuntime, SourceRuntimeErrorCode,
};
pub use sync_job::{SyncJob, SyncJobStep, SyncStatus, SyncStepStatus};
pub use transform::{
    ArgKind, Operator, OperatorSig, OutputType, TransformDirection, evaluate_expression,
};
