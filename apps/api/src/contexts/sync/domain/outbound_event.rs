use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutboundEventStatus {
    Pending,
    InProgress,
    Succeeded,
    Failed,
    DeadLetter,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundEvent {
    pub id: Uuid,
    pub source_id: Uuid,
    pub resource_type: String,
    pub operation: String,
    pub payload: Value,
    pub status: OutboundEventStatus,
    pub attempts: i32,
    #[serde(default)]
    pub claim_id: Option<Uuid>,
    #[serde(default)]
    pub claim_generation: i64,
    #[serde(default)]
    pub recovered: bool,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub processed_at: Option<DateTime<Utc>>,
    pub correlation_id: Option<String>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// What happened to delivery work for a native row that no longer exists and has
/// no remote binding. Only work that was never attempted may be cancelled; an
/// attempted POST stays authoritative and keeps its dependent delete durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingSupersede {
    /// The row had no pending or failed delivery work.
    None,
    /// Never-attempted work was cancelled in the caller's transaction.
    Superseded(u64),
    /// Work has a claim or a prior POST attempt and must resolve first.
    Attempted,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OutboundEventCounters {
    pub pending_count: i64,
    pub failed_count: i64,
    pub last_successful_outbound_at: Option<DateTime<Utc>>,
}
