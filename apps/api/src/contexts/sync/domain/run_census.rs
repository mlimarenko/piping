//! The last confirmed full observation of one unchanged source area (PIP-471).
//!
//! A census is not a status and not a job count. It exists only when one
//! completed run persisted a live-traversal receipt that read every mapped
//! entity to exhaustion, counted the pages and records it read, and withheld
//! nothing. The counts therefore describe what the collector actually observed;
//! an entity the traversal did not read has no entry and is never reported as
//! zero.
//!
//! The area is the run's provider plus its immutable mapping reference. A new
//! mapping version is a different area, and a run without a counted full receipt
//! — a partial traversal, an offline transfer, a queued or failed run, or a
//! receipt persisted before the collector counted pages — never becomes a census
//! and never advances the confirmed observation time.
//!
//! The census is projected from the same persisted run statistics as
//! [`SyncRunCoverage`](super::SyncRunCoverage); no separate table or clock is
//! introduced.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::{
    CommitOrigin, EntityTraversal, InventoryCommitStats, MappingRef, SourceEntity, SyncJob,
    SyncStatus,
};

/// The last confirmed full observation of one unchanged source area.
///
/// `run_id` names the run that proved it and may differ from the run a caller
/// asked about: a newer partial or failed run does not become the census.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SyncRunCensus {
    /// Provider whose source was read.
    pub provider_id: String,
    /// Immutable mapping reference (`<logical_uuid>:<version>`) that binds the
    /// observed area.
    pub mapping_version: String,
    /// The run whose receipt proves this observation.
    pub run_id: String,
    /// Server-recorded finish time of that run, RFC 3339.
    pub observed_at: String,
    /// Per-entity counts, ordered by canonical entity key. Empty only for a
    /// manifest that read no entity, which the collector rejects earlier.
    pub resources: Vec<EntityTraversal>,
}

/// Whether a persisted key is still the canonical `SourceEntity` form.
///
/// Receipt deserialization bypasses [`SourceEntity::new`], so a manual or
/// corrupted row could otherwise publish a key no traversal could produce.
fn canonical_entity(entity: &SourceEntity) -> bool {
    SourceEntity::new(entity.as_str()).is_ok_and(|valid| &valid == entity)
}

impl SyncRunCensus {
    /// Project the census one run proves, or `None` when that run proves none.
    #[must_use]
    pub fn from_job(job: &SyncJob) -> Option<Self> {
        if job.status != SyncStatus::Completed {
            return None;
        }
        // The area is bound by the immutable mapping reference. A stored string
        // that is not that reference names no area, so it cannot prove one; a
        // merely parseable spelling ("…:01", padded) is not the canonical form
        // either, and accepting it would alias a different area.
        let reference = MappingRef::parse(&job.mapping_version).ok()?;
        if reference.to_wire() != job.mapping_version {
            return None;
        }
        let mapping_version = job.mapping_version.clone();
        let stats = serde_json::from_value::<InventoryCommitStats>(job.stats.clone()).ok()?;
        let CommitOrigin::LiveTraversal { receipt } = stats.origin? else {
            return None;
        };
        // A withheld optional namespace means the mapped universe was not fully
        // observed, so the run is partial at best and its counts are not a
        // census of the area.
        if !receipt.withheld().is_empty() {
            return None;
        }
        // A key the collector could not have produced is not evidence.
        if !receipt.traversed().iter().all(canonical_entity)
            || !receipt
                .counts()
                .iter()
                .all(|count| canonical_entity(&count.entity))
        {
            return None;
        }
        let traversed: HashSet<&str> = receipt
            .traversed()
            .iter()
            .map(SourceEntity::as_str)
            .collect();
        // A traversal names each entity once. A repeated key cannot prove what
        // the mapped universe was, so it is not a census even if one count
        // happens to match the deduplicated set.
        if traversed.len() != receipt.traversed().len() {
            return None;
        }
        let counted: HashSet<&str> = receipt
            .counts()
            .iter()
            .map(|count| count.entity.as_str())
            .collect();
        // A receipt without counts, or one whose counts do not describe exactly
        // the traversed entities, proves no census: the missing measurement is
        // unknown, never zero.
        if traversed.is_empty() || counted != traversed || receipt.counts().len() != traversed.len()
        {
            return None;
        }
        // The collector fetches at least one page for every entity it reads, so
        // a zero-page count never came from a traversal and proves nothing.
        if receipt.counts().iter().any(|count| count.pages == 0) {
            return None;
        }
        let mut resources: Vec<EntityTraversal> = receipt.counts().to_vec();
        resources.sort_by(|left, right| left.entity.as_str().cmp(right.entity.as_str()));
        Some(Self {
            provider_id: job.provider_id.to_string(),
            mapping_version,
            run_id: job.id.to_string(),
            observed_at: job.finished_at?.to_rfc3339(),
            resources,
        })
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use serde_json::json;
    use uuid::Uuid;

    use super::*;
    use crate::contexts::sync::domain::TraversalReceipt;

    fn entity(raw: &str) -> SourceEntity {
        SourceEntity::new(raw).expect("canonical entity")
    }

    fn job(stats: serde_json::Value) -> SyncJob {
        SyncJob {
            id: Uuid::from_u128(7),
            provider_id: Uuid::from_u128(9),
            mapping_version: "00000000-0000-0000-0000-000000000001:1".to_string(),
            status: SyncStatus::Completed,
            started_at: Some(Utc.with_ymd_and_hms(2026, 11, 28, 9, 0, 0).unwrap()),
            finished_at: Some(Utc.with_ymd_and_hms(2026, 11, 28, 9, 4, 0).unwrap()),
            stats,
        }
    }

    fn counted(origin: CommitOrigin) -> serde_json::Value {
        serde_json::to_value(InventoryCommitStats {
            extracted: 3,
            committed: 3,
            origin: Some(origin),
            ..InventoryCommitStats::default()
        })
        .expect("commit stats serialize")
    }

    fn full_traversal() -> CommitOrigin {
        CommitOrigin::LiveTraversal {
            receipt: TraversalReceipt::live(
                vec![entity("dcim.sites"), entity("dcim.devices")],
                Vec::new(),
                vec![
                    EntityTraversal {
                        entity: entity("dcim.sites"),
                        pages: 2,
                        records: 3,
                    },
                    EntityTraversal {
                        entity: entity("dcim.devices"),
                        pages: 1,
                        records: 0,
                    },
                ],
            ),
        }
    }

    #[test]
    fn a_counted_full_live_traversal_is_the_census() {
        let census = SyncRunCensus::from_job(&job(counted(full_traversal()))).expect("census");
        assert_eq!(census.provider_id, Uuid::from_u128(9).to_string());
        assert_eq!(
            census.mapping_version,
            "00000000-0000-0000-0000-000000000001:1"
        );
        assert_eq!(census.run_id, Uuid::from_u128(7).to_string());
        assert_eq!(census.observed_at, "2026-11-28T09:04:00+00:00");
        assert_eq!(
            census.resources,
            vec![
                EntityTraversal {
                    entity: entity("dcim.devices"),
                    pages: 1,
                    records: 0,
                },
                EntityTraversal {
                    entity: entity("dcim.sites"),
                    pages: 2,
                    records: 3,
                },
            ]
        );
    }

    #[test]
    fn a_proven_zero_is_present_and_never_dropped() {
        let census = SyncRunCensus::from_job(&job(counted(full_traversal()))).expect("census");
        let devices = census
            .resources
            .iter()
            .find(|resource| resource.entity == entity("dcim.devices"))
            .expect("a read entity is present even when it carried no record");
        assert_eq!(devices.records, 0);
    }

    #[test]
    fn a_withheld_namespace_is_partial_and_never_a_census() {
        let origin = CommitOrigin::LiveTraversal {
            receipt: TraversalReceipt::live(
                vec![entity("dcim.sites")],
                vec![entity("dcim.device-bays")],
                vec![EntityTraversal {
                    entity: entity("dcim.sites"),
                    pages: 1,
                    records: 2,
                }],
            ),
        };
        assert!(SyncRunCensus::from_job(&job(counted(origin))).is_none());
    }

    #[test]
    fn a_non_canonical_mapping_version_never_proves_an_area() {
        for mapping_version in [
            "invalid",
            "",
            "00000000-0000-0000-0000-000000000001",
            ":1",
            "00000000-0000-0000-0000-000000000001:01",
            " 00000000-0000-0000-0000-000000000001:1 ",
        ] {
            let mut job = job(counted(full_traversal()));
            job.mapping_version = mapping_version.to_string();
            assert!(
                SyncRunCensus::from_job(&job).is_none(),
                "mapping_version {mapping_version:?} names no immutable mapping"
            );
        }
    }

    #[test]
    fn a_receipt_that_proves_no_census_is_never_a_zero() {
        for receipt in [
            TraversalReceipt::live(vec![entity("dcim.sites")], Vec::new(), Vec::new()),
            TraversalReceipt::live(
                vec![entity("dcim.sites")],
                Vec::new(),
                vec![EntityTraversal {
                    entity: entity("dcim.devices"),
                    pages: 1,
                    records: 1,
                }],
            ),
            TraversalReceipt::live(
                vec![entity("dcim.sites")],
                Vec::new(),
                vec![
                    EntityTraversal {
                        entity: entity("dcim.sites"),
                        pages: 1,
                        records: 0,
                    },
                    EntityTraversal {
                        entity: entity("dcim.sites"),
                        pages: 1,
                        records: 0,
                    },
                ],
            ),
            TraversalReceipt::live(
                vec![entity("dcim.sites")],
                Vec::new(),
                vec![EntityTraversal {
                    entity: entity("dcim.sites"),
                    pages: 0,
                    records: 0,
                }],
            ),
            TraversalReceipt::live(
                vec![entity("dcim.sites"), entity("dcim.sites")],
                Vec::new(),
                vec![EntityTraversal {
                    entity: entity("dcim.sites"),
                    pages: 1,
                    records: 0,
                }],
            ),
            TraversalReceipt::live(
                vec![serde_json::from_str::<SourceEntity>("\"\"").expect("empty key")],
                Vec::new(),
                vec![EntityTraversal {
                    entity: serde_json::from_str::<SourceEntity>("\"\"").expect("empty key"),
                    pages: 1,
                    records: 1,
                }],
            ),
        ] {
            let origin = CommitOrigin::LiveTraversal { receipt };
            assert!(
                SyncRunCensus::from_job(&job(counted(origin))).is_none(),
                "a receipt that does not describe exactly the counted traversed entities proves no census"
            );
        }
    }

    #[test]
    fn a_transfer_commit_or_a_legacy_run_is_never_a_census() {
        for stats in [
            counted(CommitOrigin::OfflineTransfer),
            json!({"extracted": 3, "committed": 3}),
            json!({"extracted": 3, "committed": 3, "origin": {"kind": "live_traversal"}}),
        ] {
            assert!(SyncRunCensus::from_job(&job(stats)).is_none());
        }
    }

    #[test]
    fn a_run_that_did_not_complete_has_no_observation_time() {
        for status in [SyncStatus::Queued, SyncStatus::Running, SyncStatus::Failed] {
            let mut incomplete = job(counted(full_traversal()));
            incomplete.status = status;
            assert!(SyncRunCensus::from_job(&incomplete).is_none());
        }
        let mut unfinished = job(counted(full_traversal()));
        unfinished.finished_at = None;
        assert!(
            SyncRunCensus::from_job(&unfinished).is_none(),
            "an observation without its server-recorded time is not confirmed"
        );
    }

    #[test]
    fn the_census_publishes_only_proven_measurements() {
        let census = SyncRunCensus::from_job(&job(counted(full_traversal()))).expect("census");
        let wire = serde_json::to_value(&census).expect("census serializes");
        let mut keys: Vec<&str> = wire
            .as_object()
            .expect("census object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "mapping_version",
                "observed_at",
                "provider_id",
                "resources",
                "run_id"
            ]
        );
        assert_eq!(
            wire["resources"],
            json!([
                {"entity": "dcim.devices", "pages": 1, "records": 0},
                {"entity": "dcim.sites", "pages": 2, "records": 3},
            ]),
            "a proven zero stays zero and no withheld entity is invented: {wire}"
        );
    }
}
