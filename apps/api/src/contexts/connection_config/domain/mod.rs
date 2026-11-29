//! Connection-configuration domain records, assignments, scopes and effective-config resolution.
pub mod assignment;
pub mod credential_params;
pub mod effective;
pub mod record;
pub mod scope;

pub use assignment::{ConnConfAssignment, NewConnConfAssignment, UpdateConnConfAssignment};
pub use credential_params::{
    CREDENTIAL_SECRET_FIELDS, CredentialLeaf, CredentialParamWrite, carry_over_stored_credentials,
    ensure_no_plaintext_credentials, finalize_credential_params, is_bound_reference,
    plan_credential_params, redact_unbound_credentials,
};
pub use effective::{ConnConfSource, EffectiveConnConfig};
pub use record::{ConnConfRecord, NewConnConfRecord, UpdateConnConfRecord};
pub use scope::{ConnConfProtocol, ConnConfScope};
