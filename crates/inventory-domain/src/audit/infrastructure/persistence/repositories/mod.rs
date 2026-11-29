//! SQLx-backed audit repository and insert helpers.
pub mod audit_repository;
pub mod audit_target_visibility;
pub mod sqlx_audit_repository;

pub use audit_repository::{AUDIT_EVENT_COLUMNS, AuditEventFilter, AuditRepository};
pub use audit_target_visibility::{
    AuditTargetHost, AuditTargetRule, AuditTargetScope, AuditTargetVisibility,
};
pub use sqlx_audit_repository::{
    AuditActorOption, AuditObjectRef, AuditSyncJobCandidates, AuditTargetOption,
    SqlxAuditRepository, insert_audit_event, normalize_audit_type,
};
