//! Playbook certification behind a trusted child-scan result.
//!
//! The inventory writes never trust a source-kind string or a payload flag: a
//! child scan is trusted only when the run that produced the observation was
//! certified as a full child scan of this inventory object. The authoritative
//! evaluation lives with the playbook catalog owner; this module declares the
//! one dependency the inventory persistence layer has on it, so the check can
//! run at its original points inside the caller's transaction.

use async_trait::async_trait;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::errors::AppError;

/// Identity of one certification check.
///
/// `run_id` is the current request run or, for a historical observation, the
/// previously recorded `source_id`. Everything else is the ingest request's
/// binding, so a historical run is certified against the same object and
/// connection target as the current one.
pub struct ChildScanSubject<'a> {
    /// Run whose frozen launch and revision are certified.
    pub run_id: Uuid,
    /// Inventory kind token bound by the request.
    pub source_kind: &'a str,
    /// Inventory object id bound by the request.
    pub source_id: Uuid,
    /// Run of the ingest request itself.
    pub request_run_id: Uuid,
    /// Connection target of the ingest request.
    pub connection_target_id: Uuid,
    /// Collection group: `interfaces` or `virtual_disks`.
    pub group: &'a str,
}

/// Certifies that one playbook run performed a full child scan for an object.
#[async_trait]
pub trait ChildScanAuthority: Send + Sync {
    /// Recheck the run's immutable launch and frozen content.
    ///
    /// Runs inside the caller's transaction, with the caller's locks held, and
    /// never mutates state.
    async fn certifies_child_scan(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        subject: ChildScanSubject<'_>,
        approved_runtime_digests: &[String],
    ) -> Result<bool, AppError>;
}
