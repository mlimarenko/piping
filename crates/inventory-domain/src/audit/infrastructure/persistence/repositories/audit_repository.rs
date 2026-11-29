use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::audit_target_visibility::AuditTargetVisibility;
use crate::audit::domain::AuditEvent;
use crate::errors::AppError;
use crate::shared::list_query::{ListColumn, SortSpec};

pub const AUDIT_EVENT_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("created_at", "created_at", "audit.events.columns.createdAt"),
    ListColumn::enum_filter(
        "event_type",
        "event_type",
        "event_type",
        "audit.events.columns.eventType",
    ),
    ListColumn::sortable(
        "actor",
        "COALESCE(actor_user_id, actor_service_principal_id)",
        "audit.events.columns.actor",
    ),
    ListColumn::enum_filter(
        "target_type",
        "target_type",
        "target_type",
        "audit.events.columns.targetType",
    ),
    // Replaced by the validated context expression when the query is built.
    ListColumn::sortable("outcome", "outcome", "audit.events.columns.outcome"),
];

#[derive(Debug, Clone, Default)]
pub struct AuditEventFilter {
    pub query: Option<String>,
    pub event_type: Vec<String>,
    pub actor_kind: Vec<String>,
    pub actor_id: Vec<Uuid>,
    pub target_type: Vec<String>,
    pub target_id: Vec<Uuid>,
    pub outcome: Vec<String>,
    pub state_domain: Vec<String>,
    pub state_value: Vec<String>,
    pub session_id: Vec<Uuid>,
    pub request_id: Vec<Uuid>,
    pub run_id: Vec<Uuid>,
    pub run_group_id: Vec<Uuid>,
    pub created_from: Option<DateTime<Utc>>,
    pub created_to: Option<DateTime<Utc>>,
    pub sort: Option<SortSpec>,
    /// Target scope of a public audit read. `None` (the default) applies no
    /// target restriction, so an internal consumer that resolves no request
    /// keeps its authority unchanged.
    pub target_visibility: Option<AuditTargetVisibility>,
}

#[async_trait]
pub trait AuditRepository: Send + Sync {
    async fn insert(&self, event: AuditEvent) -> Result<(), AppError>;
    /// Read one event. A target outside `visibility` is reported as absent, so
    /// a hidden event and a missing event are indistinguishable to the caller.
    async fn get_event(
        &self,
        id: Uuid,
        visibility: Option<&AuditTargetVisibility>,
    ) -> Result<Option<AuditEvent>, AppError>;
    async fn list_events(
        &self,
        filter: AuditEventFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<AuditEvent>, AppError>;
    async fn count_events(&self, filter: AuditEventFilter) -> Result<u64, AppError>;
}
