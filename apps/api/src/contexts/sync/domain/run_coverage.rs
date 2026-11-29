//! How complete the read behind one sync run was (PIP-471).
//!
//! Only a live-traversal receipt proves that a run's mapped universe was
//! observed. The receipt is minted by [`collect_snapshot`] in this process and
//! persisted with the run's commit statistics, so a completed status, a commit
//! count or a recorded optional-namespace capability never stands in for it: the
//! offline transfer writes the same counters from a pinned artifact without
//! connecting to the source.
//!
//! The state vocabulary is [`SourceCoverage`], shared with the source catalogue.
//! Only `complete` may be read as "the mapped universe was fully observed"; a
//! `partial` or `unknown` run never proves a resource or record absent.
//!
//! [`collect_snapshot`]: super::inventory_sync::collect_snapshot

use serde::{Deserialize, Serialize};

use super::{CommitOrigin, InventoryCommitStats, SourceCoverage, SyncJob, SyncStatus};

/// The reconciliation owner's code for an authorization refusal
/// (`Refusal::denied` in `local_inventory_target/reconciliation.rs`).
const AUTHORIZATION_REFUSAL: &str = "unauthorized";

/// Why one run's coverage is not `complete`.
///
/// The vocabulary is closed and stable. A reason names a condition the run
/// persisted; none of them restates a measurement with a guessed value.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CoverageReason {
    /// The live traversal did not include an optional namespace the provider
    /// withholds, so rows of that namespace were neither observed nor missing.
    OptionalNamespaceWithheld,
    /// The run did not finish the read it needed.
    ReadNotCompleted,
    /// The persisted evidence records an authorization refusal.
    AccessDenied,
    /// The commit came from the offline transfer, which applies a pinned
    /// artifact and never reads the source.
    OfflineOrUnverifiedReceipt,
    /// The run persisted no live-traversal receipt at all.
    TraversalReceiptMissing,
}

/// How complete one sync run's read was, derived from what that run persisted.
///
/// It carries the state and the closed reasons behind it, nothing else: no page,
/// record or clock measurement, and no per-entity detail. A caller that needs
/// those reads the run's own counters or waits for the census receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SyncRunCoverage {
    pub state: SourceCoverage,
    /// Empty exactly when `state` is `complete`.
    pub reasons: Vec<CoverageReason>,
}

impl SyncRunCoverage {
    /// Project the coverage of one run from the evidence that run persisted.
    #[must_use]
    pub fn from_job(job: &SyncJob) -> Self {
        // Statistics are server-written JSON. A row this shape cannot read is
        // treated as having no receipt rather than as an empty one.
        let stats = serde_json::from_value::<InventoryCommitStats>(job.stats.clone()).ok();
        Self::project(&job.status, stats.as_ref())
    }

    fn project(status: &SyncStatus, stats: Option<&InventoryCommitStats>) -> Self {
        match status {
            SyncStatus::Completed => match stats.and_then(|stats| stats.origin.as_ref()) {
                Some(CommitOrigin::LiveTraversal { receipt }) => {
                    if receipt.withheld().is_empty() {
                        Self {
                            state: SourceCoverage::Complete,
                            reasons: Vec::new(),
                        }
                    } else {
                        Self::with_reason(
                            SourceCoverage::Partial,
                            CoverageReason::OptionalNamespaceWithheld,
                        )
                    }
                }
                Some(CommitOrigin::OfflineTransfer) => Self::unknown(
                    CoverageReason::OfflineOrUnverifiedReceipt,
                ),
                None => Self::unknown(CoverageReason::TraversalReceiptMissing),
            },
            SyncStatus::Queued | SyncStatus::Running => {
                Self::unknown(CoverageReason::ReadNotCompleted)
            }
            SyncStatus::Failed => {
                let denied = stats
                    .and_then(|stats| stats.reconciliation.as_ref())
                    .is_some_and(|report| report.reason_codes.contains_key(AUTHORIZATION_REFUSAL));
                Self::unknown(if denied {
                    CoverageReason::AccessDenied
                } else {
                    CoverageReason::ReadNotCompleted
                })
            }
        }
    }

    fn unknown(reason: CoverageReason) -> Self {
        Self::with_reason(SourceCoverage::Unknown, reason)
    }

    fn with_reason(state: SourceCoverage, reason: CoverageReason) -> Self {
        Self {
            state,
            reasons: vec![reason],
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use serde_json::json;
    use uuid::Uuid;

    use super::*;
    use crate::contexts::sync::domain::{
        InventoryCommitStats, ReconciliationReport, SourceEntity, TraversalReceipt,
    };

    fn entity(raw: &str) -> SourceEntity {
        SourceEntity::new(raw).expect("canonical entity")
    }

    fn job(status: SyncStatus, stats: serde_json::Value) -> SyncJob {
        SyncJob {
            id: Uuid::now_v7(),
            provider_id: Uuid::now_v7(),
            mapping_version: "00000000-0000-0000-0000-000000000001:1".to_string(),
            status,
            started_at: Some(Utc::now()),
            finished_at: Some(Utc::now()),
            stats,
        }
    }

    fn committed(origin: CommitOrigin) -> serde_json::Value {
        serde_json::to_value(InventoryCommitStats {
            extracted: 3,
            committed: 3,
            origin: Some(origin),
            ..InventoryCommitStats::default()
        })
        .expect("commit stats serialize")
    }

    fn live(withheld: &[&str]) -> CommitOrigin {
        let traversed = vec![entity("dcim.sites"), entity("dcim.devices")];
        let counts = traversed
            .iter()
            .map(|entity| crate::contexts::sync::domain::EntityTraversal {
                entity: entity.clone(),
                pages: 1,
                records: 1,
            })
            .collect();
        CommitOrigin::LiveTraversal {
            receipt: TraversalReceipt::live(
                traversed,
                withheld.iter().map(|raw| entity(raw)).collect(),
                counts,
            ),
        }
    }

    #[test]
    fn completed_live_traversal_is_complete() {
        let coverage = SyncRunCoverage::from_job(&job(SyncStatus::Completed, committed(live(&[]))));
        assert_eq!(coverage.state, SourceCoverage::Complete);
        assert!(coverage.reasons.is_empty());
    }

    #[test]
    fn completed_live_traversal_with_a_withheld_namespace_is_partial() {
        let coverage = SyncRunCoverage::from_job(&job(
            SyncStatus::Completed,
            committed(live(&["dcim.device-bays"])),
        ));
        assert_eq!(coverage.state, SourceCoverage::Partial);
        assert_eq!(
            coverage.reasons,
            vec![CoverageReason::OptionalNamespaceWithheld]
        );
    }

    #[test]
    fn completed_offline_transfer_is_unknown_even_with_imported_capability() {
        // The offline transfer writes the same counters, including the
        // optional-namespace capability, from a pinned artifact. Those counters
        // prove a commit, never a read.
        let stats = serde_json::to_value(InventoryCommitStats {
            extracted: 3,
            committed: 3,
            source_capability: Some("present".to_string()),
            origin: Some(CommitOrigin::OfflineTransfer),
            ..InventoryCommitStats::default()
        })
        .expect("transfer stats serialize");
        let coverage = SyncRunCoverage::from_job(&job(SyncStatus::Completed, stats));
        assert_eq!(coverage.state, SourceCoverage::Unknown);
        assert_eq!(coverage.reasons, vec![CoverageReason::OfflineOrUnverifiedReceipt]);
    }

    #[test]
    fn completed_legacy_run_without_a_receipt_is_unknown() {
        for stats in [
            json!({}),
            json!({"extracted": 3, "committed": 3, "source_capability": "present"}),
        ] {
            let coverage = SyncRunCoverage::from_job(&job(SyncStatus::Completed, stats));
            assert_eq!(coverage.state, SourceCoverage::Unknown);
            assert_eq!(coverage.reasons, vec![CoverageReason::TraversalReceiptMissing]);
        }
    }

    #[test]
    fn queued_and_running_runs_are_unknown() {
        for status in [SyncStatus::Queued, SyncStatus::Running] {
            let coverage = SyncRunCoverage::from_job(&job(status, json!({})));
            assert_eq!(coverage.state, SourceCoverage::Unknown);
            assert_eq!(coverage.reasons, vec![CoverageReason::ReadNotCompleted]);
        }
    }

    #[test]
    fn failed_run_reports_that_its_read_did_not_complete() {
        let coverage = SyncRunCoverage::from_job(&job(
            SyncStatus::Failed,
            json!({"failed_count": 1, "error_code": "PULL_FAILED"}),
        ));
        assert_eq!(coverage.state, SourceCoverage::Unknown);
        assert_eq!(coverage.reasons, vec![CoverageReason::ReadNotCompleted]);
    }

    #[test]
    fn failed_run_with_a_persisted_authorization_refusal_is_access_denied() {
        let stats = serde_json::to_value(InventoryCommitStats {
            extracted: 3,
            reconciliation: Some(ReconciliationReport {
                policy: "retain_and_report".to_string(),
                reason_codes: std::collections::BTreeMap::from([(
                    AUTHORIZATION_REFUSAL.to_string(),
                    1,
                )]),
                ..ReconciliationReport::default()
            }),
            origin: Some(live(&[])),
            ..InventoryCommitStats::default()
        })
        .expect("refusal stats serialize");
        let coverage = SyncRunCoverage::from_job(&job(SyncStatus::Failed, stats));
        assert_eq!(coverage.state, SourceCoverage::Unknown);
        assert_eq!(coverage.reasons, vec![CoverageReason::AccessDenied]);
    }

    #[test]
    fn coverage_carries_only_the_state_and_its_reasons() {
        let coverage = SyncRunCoverage::from_job(&job(
            SyncStatus::Completed,
            committed(live(&["dcim.device-bays"])),
        ));
        let wire = serde_json::to_value(&coverage).expect("coverage serializes");
        let object = wire.as_object().expect("coverage object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["reasons", "state"],
            "no measurement, timestamp or entity name is published: {wire}"
        );
        assert_eq!(wire["state"], json!("partial"));
        assert_eq!(wire["reasons"], json!(["optional_namespace_withheld"]));
    }
}
