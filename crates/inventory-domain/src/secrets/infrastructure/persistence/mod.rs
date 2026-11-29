//! Secret persistence module re-exports.
pub mod repositories;

pub use repositories::{
    DbSecretStore, NamedSecretIdentity, NamedSecretIdentitySearch, SecretRepository,
    SecretScopeSecrets, SqlxSecretRepository,
};
