use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InboundWebhookEventStatus {
    Accepted,
    Deduplicated,
    Applied,
    Ignored,
    Failed,
}

impl InboundWebhookEventStatus {
    /// Parse the canonical journal spelling. Unknown values are never guessed.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "accepted" => Some(Self::Accepted),
            "deduplicated" => Some(Self::Deduplicated),
            "applied" => Some(Self::Applied),
            "ignored" => Some(Self::Ignored),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Deduplicated => "deduplicated",
            Self::Applied => "applied",
            Self::Ignored => "ignored",
            Self::Failed => "failed",
        }
    }
}

/// An inbound NetBox webhook event.
///
/// The journal retains the hash of the signed bytes, not the request context
/// or the NetBox object's data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboundWebhookEvent {
    pub id: Uuid,
    pub source_id: Uuid,
    pub dedup_key: String,
    pub event_type: String,
    pub model: String,
    pub request_id: Option<String>,
    pub status: InboundWebhookEventStatus,
    /// SHA-256 hex digest of the raw HTTP request body. Persisted. Never empty.
    pub payload_hash: String,
    /// Canonical positive NetBox ID from this signed delivery, never a slug.
    /// The journal stores no payload to replay.
    #[serde(skip)]
    pub(crate) external_id: Option<String>,
    pub received_at: DateTime<Utc>,
    pub processed_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}
