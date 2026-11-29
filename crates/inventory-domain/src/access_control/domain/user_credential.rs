use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// User credential for local authentication.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserCredential {
    pub user_id: Uuid,
    pub password_hash: String,
    pub password_changed_at: DateTime<Utc>,
}

/// Receipt for the exact stored credential a password check matched.
///
/// The receipt carries the stored PHC string itself — never the submitted
/// password — and has no `Debug` or `Serialize`: it is a server-side revision
/// token that must not be logged or sent to a client. A reset writes a new
/// salted hash, so comparing the receipt with the stored hash answers whether
/// the credential verified earlier is still the one a session or a password
/// change is about to act on.
#[derive(Clone, PartialEq, Eq)]
pub struct LocalCredentialProof {
    stored_hash: String,
}

impl LocalCredentialProof {
    /// Mints a receipt for the credential that just verified. Only the password
    /// verifier in this context may mint one.
    pub(crate) fn from_verified_stored_hash(stored_hash: &str) -> Self {
        Self {
            stored_hash: stored_hash.to_string(),
        }
    }

    /// Whether the stored hash read now is the one this receipt was minted for.
    pub fn matches_stored_hash(&self, stored_hash: &str) -> bool {
        self.stored_hash == stored_hash
    }
}

/// What a local password replacement is allowed to overwrite.
#[derive(Clone, Copy)]
pub enum CredentialExpectation<'a> {
    /// Administrative or bootstrap provisioning: the caller is authorized to
    /// replace whatever credential is stored.
    Authorized,
    /// Self-service: the caller proved this exact credential, so a newer
    /// administrative reset must not be overwritten.
    VerifiedCurrentPassword(&'a LocalCredentialProof),
}
