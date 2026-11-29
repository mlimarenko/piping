//! Application layer for the connection-config context.
//!
//! The headline piece is [`resolve_effective_config`]: the pure,
//! unit-testable effective-config resolver. [`ConnConfRecordCredentialService`]
//! is the single writer of a record's stored credentials.

pub mod effective_config_resolver;
pub mod launch_accounts_resolver;
pub mod record_credential_service;

pub use effective_config_resolver::{
    ResolveInput, ResolvedRecordParams, ResolverError, resolve_effective_config,
    resolve_record_params,
};
pub use launch_accounts_resolver::{LaunchAccount, resolve_launch_accounts};
pub use record_credential_service::{
    ConnConfRecordCredentialService, RecordCredentialMigration, credential_references,
};
