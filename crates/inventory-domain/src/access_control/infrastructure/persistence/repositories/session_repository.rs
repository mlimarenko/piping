use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use super::repository::AuthSessionRepository;
use crate::access_control::domain::{AuthSession, SessionAuthentication};
use crate::audit::domain::AuditEvent;
use crate::audit::infrastructure::persistence::insert_audit_event;
use crate::errors::AppError;

#[derive(Debug, Clone)]
pub struct SqlxAuthSessionRepository {
    pool: PgPool,
}

impl SqlxAuthSessionRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Reads and locks the identity facts an issuance receipt is checked
    /// against. `FOR SHARE` conflicts with the exclusive lock every identity
    /// edit takes, so the values below cannot change until this transaction
    /// ends: an edit either committed before this read (and the receipt is
    /// stale) or waits for the session row and revokes it.
    async fn lock_issuance_identity(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        user_id: Uuid,
    ) -> Result<Option<IssuanceIdentity>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT status, auth_source, external_id
            FROM identity_user
            WHERE id = $1
            FOR SHARE
            "#,
        )
        .bind(user_id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock the user identity: {}", e)))?;

        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(IssuanceIdentity {
            status: row
                .try_get("status")
                .map_err(|e| AppError::Database(format!("Failed to read status: {}", e)))?,
            auth_source: row
                .try_get("auth_source")
                .map_err(|e| AppError::Database(format!("Failed to read auth_source: {}", e)))?,
            external_id: row
                .try_get("external_id")
                .map_err(|e| AppError::Database(format!("Failed to read external_id: {}", e)))?,
        }))
    }

    fn parse_session_row(row: &PgRow) -> Result<AuthSession, AppError> {
        Ok(AuthSession {
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read session id: {}", e)))?,
            user_id: row.try_get("user_id").map_err(|e| {
                AppError::Database(format!("Failed to read session user_id: {}", e))
            })?,
            created_at: row
                .try_get("created_at")
                .map_err(|e| AppError::Database(format!("Failed to read created_at: {}", e)))?,
            expires_at: row
                .try_get("expires_at")
                .map_err(|e| AppError::Database(format!("Failed to read expires_at: {}", e)))?,
            revoked_at: row
                .try_get("revoked_at")
                .map_err(|e| AppError::Database(format!("Failed to read revoked_at: {}", e)))?,
            remember_until: row
                .try_get("remember_until")
                .map_err(|e| AppError::Database(format!("Failed to read remember_until: {}", e)))?,
        })
    }
}

#[async_trait]
impl AuthSessionRepository for SqlxAuthSessionRepository {
    async fn create_session(
        &self,
        session: AuthSession,
        audit_event: AuditEvent,
        authentication: SessionAuthentication,
    ) -> Result<AuthSession, AppError> {
        let mut transaction = self.pool.begin().await.map_err(|error| {
            AppError::Database(format!("Failed to begin auth session transaction: {error}"))
        })?;

        // Lock order for every path that touches these rows: `identity_user`,
        // then `auth_user_credential`, then `auth_session`. Identity edits and
        // password replacements therefore serialize with an issuance instead of
        // past it, and an issuance never waits on a row a change holds while
        // holding one that change needs.
        let identity = self
            .lock_issuance_identity(&mut transaction, session.user_id)
            .await?;
        let Some(identity) = identity else {
            return Err(refused_issuance());
        };

        match &authentication {
            SessionAuthentication::LocalPassword(proof) => {
                // The account must still be the active local account the
                // password check resolved. A credential row alone would keep a
                // converted or disabled account admissible.
                if !identity.permits_local_password() {
                    return Err(refused_issuance());
                }

                // The shared row lock is the fence around the verified credential.
                // A password replacement takes this row exclusively before it
                // writes: if it committed first, the hash read here is the new
                // one and the receipt no longer matches, so no session is minted.
                // If it is still open, this read waits for it; once this
                // transaction commits, its revocation sees the new session row.
                let stored_hash: Option<String> = sqlx::query_scalar(
                    r#"
                    SELECT password_hash
                    FROM auth_user_credential
                    WHERE user_id = $1
                    FOR SHARE
                    "#,
                )
                .bind(session.user_id)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(|e| {
                    AppError::Database(format!("Failed to lock the user credential: {}", e))
                })?;

                if !stored_hash.is_some_and(|hash| proof.matches_stored_hash(&hash)) {
                    return Err(refused_issuance());
                }
            }
            SessionAuthentication::FederatedIdentity(proof) => {
                // The provider verified a subject; the row must still be that
                // exact federated identity. A retargeted external id, a source
                // change or a disabled account makes the receipt stale.
                if !proof.matches_identity(
                    &identity.status,
                    &identity.auth_source,
                    identity.external_id.as_deref(),
                ) {
                    return Err(refused_issuance());
                }
            }
        }

        sqlx::query(
            r#"
            INSERT INTO auth_session (id, user_id, created_at, expires_at, revoked_at, remember_until)
            VALUES ($1, $2, $3, $4, $5, $6)
            "#,
        )
        .bind(session.id)
        .bind(session.user_id)
        .bind(session.created_at)
        .bind(session.expires_at)
        .bind(session.revoked_at)
        .bind(session.remember_until)
        .execute(&mut *transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create auth session: {}", e)))?;

        insert_audit_event(&mut *transaction, &audit_event).await?;

        transaction.commit().await.map_err(|error| {
            AppError::Database(format!(
                "Failed to commit auth session transaction: {error}"
            ))
        })?;

        Ok(session)
    }

    async fn get_session(&self, session_id: Uuid) -> Result<Option<AuthSession>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT id, user_id, created_at, expires_at, revoked_at, remember_until
            FROM auth_session
            WHERE id = $1
            "#,
        )
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to load auth session: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_session_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn extend_session(
        &self,
        session_id: Uuid,
        new_expires_at: DateTime<Utc>,
    ) -> Result<Option<AuthSession>, AppError> {
        // The absolute deadline is enforced here as well as in the domain: a
        // remembered session's expiry is clamped to `remember_until` and never
        // reduced below the expiry it already has, and the guard makes a
        // concurrent revoke or expiry win over a refresh.
        let row = sqlx::query(
            r#"
            UPDATE auth_session
            SET expires_at = GREATEST(expires_at, LEAST($2, COALESCE(remember_until, $2)))
            WHERE id = $1 AND revoked_at IS NULL AND expires_at > NOW()
            RETURNING id, user_id, created_at, expires_at, revoked_at, remember_until
            "#,
        )
        .bind(session_id)
        .bind(new_expires_at)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to extend auth session: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_session_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn revoke_session(
        &self,
        session_id: Uuid,
        revoked_at: DateTime<Utc>,
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            UPDATE auth_session
            SET revoked_at = $2
            WHERE id = $1
            "#,
        )
        .bind(session_id)
        .bind(revoked_at)
        .execute(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to revoke auth session: {}", e)))?;

        Ok(())
    }
}

/// The identity facts an issuance receipt is checked against, read under the
/// identity row's shared lock inside the session transaction.
struct IssuanceIdentity {
    status: String,
    auth_source: String,
    external_id: Option<String>,
}

impl IssuanceIdentity {
    fn permits_local_password(&self) -> bool {
        self.status == "active" && self.auth_source == "local"
    }
}

/// The single local answer for an issuance whose verified credential is gone.
fn refused_issuance() -> AppError {
    AppError::Auth("Invalid credentials".to_string())
}
