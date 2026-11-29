use async_trait::async_trait;
use chrono::Utc;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use super::repository::UserCredentialRepository;
use crate::access_control::domain::{CredentialExpectation, UserCredential};
use crate::errors::AppError;

#[derive(Debug, Clone)]
pub struct SqlxUserCredentialRepository {
    pool: PgPool,
}

impl SqlxUserCredentialRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_credential_row(row: &PgRow) -> Result<UserCredential, AppError> {
        Ok(UserCredential {
            user_id: row
                .try_get("user_id")
                .map_err(|e| AppError::Database(format!("Failed to read user_id: {}", e)))?,
            password_hash: row
                .try_get("password_hash")
                .map_err(|e| AppError::Database(format!("Failed to read password_hash: {}", e)))?,
            password_changed_at: row.try_get("password_changed_at").map_err(|e| {
                AppError::Database(format!("Failed to read password_changed_at: {}", e))
            })?,
        })
    }
}

#[async_trait]
impl UserCredentialRepository for SqlxUserCredentialRepository {
    async fn get_by_user_id(&self, user_id: Uuid) -> Result<Option<UserCredential>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT user_id, password_hash, password_changed_at
            FROM auth_user_credential
            WHERE user_id = $1
            "#,
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to load user credential: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_credential_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn replace_local_password_in_transaction(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        user_id: Uuid,
        password_hash: &str,
        expectation: CredentialExpectation<'_>,
    ) -> Result<UserCredential, AppError> {
        // Canonical lock order: the secret field owner's advisory lock and
        // `identity_user`, then `auth_user_credential`, then `auth_session`. The
        // caller has already applied the password mirror, so it holds both
        // owner locks; taking the identity row here as well keeps this repository
        // safe for any caller that reaches it without one, and it is the row an
        // issuance takes shared before reading the credential. The opposite
        // order — credential exclusive, then identity — lets a concurrent
        // issuance and this transaction each hold what the other needs.
        let identity = sqlx::query_scalar::<_, Uuid>(
            r#"
            SELECT id
            FROM identity_user
            WHERE id = $1
            FOR UPDATE
            "#,
        )
        .bind(user_id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock the user identity: {}", e)))?;
        if identity.is_none() {
            return Err(AppError::NotFound("User not found".to_string()));
        }

        // Then the credential row. Session issuance holds the same row shared
        // for the length of its transaction, so this either waits for an
        // issuance that is already committing (and then revokes the session it
        // wrote) or makes a later issuance wait and fail its receipt comparison.
        let current_hash: Option<String> = sqlx::query_scalar(
            r#"
            SELECT password_hash
            FROM auth_user_credential
            WHERE user_id = $1
            FOR UPDATE
            "#,
        )
        .bind(user_id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock the user credential: {}", e)))?;

        if let CredentialExpectation::VerifiedCurrentPassword(proof) = expectation {
            let Some(current_hash) = current_hash else {
                return Err(stale_credential_proof());
            };
            if !proof.matches_stored_hash(&current_hash) {
                // A reset committed after this password was verified: the
                // verified credential is no longer the account's, so the change
                // must not overwrite the newer one.
                return Err(stale_credential_proof());
            }
        }

        // Read the clock after the lock, not before the transaction: the stored
        // change instant then orders after every session already being issued.
        let password_changed_at = Utc::now();

        let row = sqlx::query(
            r#"
            INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at)
            VALUES ($1, $2, $3)
            ON CONFLICT (user_id)
            DO UPDATE SET password_hash = EXCLUDED.password_hash,
                          password_changed_at = EXCLUDED.password_changed_at
            RETURNING user_id, password_hash, password_changed_at
            "#,
        )
        .bind(user_id)
        .bind(password_hash)
        .bind(password_changed_at)
        .fetch_one(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to store user credential: {}", e)))?;

        // Revoking every still-active session keeps the session table honest
        // for consumers that only look at `revoked_at`; `created_at` versus
        // `password_changed_at` also makes an older session unusable on its own.
        sqlx::query(
            r#"
            UPDATE auth_session
            SET revoked_at = $2
            WHERE user_id = $1 AND revoked_at IS NULL
            "#,
        )
        .bind(user_id)
        .bind(password_changed_at)
        .execute(&mut **transaction)
        .await
        .map_err(|e| {
            AppError::Database(format!(
                "Failed to revoke sessions for a password change: {}",
                e
            ))
        })?;

        Self::parse_credential_row(&row)
    }
}

/// The single local answer for a credential that is no longer the one verified.
fn stale_credential_proof() -> AppError {
    AppError::Auth("Invalid credentials".to_string())
}
