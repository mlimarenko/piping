use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CollectedPresenceState {
    Present,
    Absent,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct CollectedPresence {
    pub state: CollectedPresenceState,
    pub source_kind: String,
    pub source_id: Uuid,
    pub observed_at: DateTime<Utc>,
}

/// Provenance of one host field, compared with its current inventory value.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct CollectedHostField {
    pub field: String,
    pub owned: bool,
    pub source_kind: String,
    pub source_id: Uuid,
    pub observed_at: DateTime<Utc>,
}
