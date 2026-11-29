//! SQLx-backed connection-configuration repositories for records and assignments.
pub mod assignment_repository;
pub mod record_identity_search;
pub mod record_repository;

pub use assignment_repository::{
    CONNCONF_ASSIGNMENT_COLUMNS, ConnConfAssignmentFilter, ConnConfAssignmentRepository,
    DeviceScopeIds, SqlxConnConfAssignmentRepository, list_enabled_assignments_for_scopes_on,
    load_device_scope_ids_on,
};
pub use record_repository::{
    CONNCONF_RECORD_COLUMNS, ConnConfRecordFilter, ConnConfRecordRepository,
    SqlxConnConfRecordRepository, list_all_records_on,
};
