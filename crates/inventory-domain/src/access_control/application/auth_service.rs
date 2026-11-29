use std::sync::{Arc, OnceLock};

use argon2::{
    Argon2,
    password_hash::{PasswordHasher, PasswordVerifier, phc::PasswordHash},
};
use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::password_policy::validate_local_password;
use crate::access_control::domain::{
    AuthSession, FederatedIdentityProof, LocalCredentialProof, OidcProvisioningMode,
    SessionAuthentication, User,
};
use crate::access_control::infrastructure::persistence::{
    AuthSessionRepository, UserCredentialRepository, UserRepository,
};
use crate::audit::domain::AuditEvent;
use crate::config::AuthConfig;
use crate::errors::AppError;

/// A local sign-in that passed its password check.
///
/// `proof` is the receipt of the credential the check matched. Session issuance
/// needs it, so the route cannot open a local session from a `User` alone.
pub struct LocalAuthentication {
    pub user: User,
    pub proof: LocalCredentialProof,
}

/// An identity-provider sign-in that resolved an active federated account.
///
/// `proof` is the verified subject snapshot issuance re-checks, so the route
/// cannot open a federated session from a bare `User` either.
pub struct FederatedAuthentication {
    pub user: User,
    pub proof: FederatedIdentityProof,
}

/// Authentication service handling user login, session management, and authentication flows.
///
/// Supports two authentication methods:
/// - Local authentication: username/email + password (Argon2 hashing)
/// - OIDC authentication: external identity provider via OpenID Connect
///
/// Sessions are stored in the database and validated on each request.
#[derive(Clone)]
pub struct AuthService {
    /// Repository for user data operations
    user_repository: Arc<dyn UserRepository>,
    /// Repository for user credentials (password hashes)
    credential_repository: Arc<dyn UserCredentialRepository>,
    /// Repository for authentication sessions
    session_repository: Arc<dyn AuthSessionRepository>,
    /// Authentication configuration (TTL, password requirements, etc.)
    config: AuthConfig,
}

impl AuthService {
    pub fn new(
        user_repository: Arc<dyn UserRepository>,
        credential_repository: Arc<dyn UserCredentialRepository>,
        session_repository: Arc<dyn AuthSessionRepository>,
        config: AuthConfig,
    ) -> Self {
        Self {
            user_repository,
            credential_repository,
            session_repository,
            config,
        }
    }

    /// Authenticates a user with local credentials (username/email + password).
    ///
    /// Process:
    /// 1. Validates that local auth is enabled
    /// 2. Checks password minimum length
    /// 3. Looks up user by username or email
    /// 4. Verifies user is active and has local auth source
    /// 5. Retrieves stored password hash
    /// 6. Verifies password using Argon2 (with pepper for additional security)
    /// 7. Returns the authenticated user together with the receipt of the
    ///    credential that verified; the caller opens the audited session
    ///
    /// Returns one answer — "Invalid credentials" — for every local credential
    /// failure: an unknown identifier, a wrong password, a disabled account and
    /// an externally owned account are indistinguishable on the wire, so the
    /// endpoint cannot be used to enumerate accounts or their state. The caller
    /// still records a rejected sign-in in the audit trail; account state lives
    /// on the user record, not in the sign-in answer.
    pub async fn authenticate_local(
        &self,
        identifier: &str,
        password: &str,
    ) -> Result<LocalAuthentication, AppError> {
        let identifier = identifier.trim();
        let password = password.trim();
        if !self.config.local_enabled {
            return Err(AppError::Validation(
                "Local authentication is disabled".to_string(),
            ));
        }
        if validate_local_password(password, self.config.password_min_length).is_err() {
            return Err(invalid_credentials());
        }

        // Look up user by username or email (case-insensitive)
        let user = self
            .user_repository
            .get_by_username_or_email(identifier)
            .await?;

        let Some(user) = user.filter(|user| user.is_active() && user.is_local()) else {
            // Unknown, disabled and external identities still do password-hash
            // work rather than exposing their state through a fast failure.
            verify_dummy_password(password)?;
            return Err(invalid_credentials());
        };

        let proof = self.verify_local_user_password(&user, password).await?;

        Ok(LocalAuthentication { user, proof })
    }

    /// Re-proves a user's local password for a self-service change.
    ///
    /// The returned receipt must accompany the change: a reset that commits in
    /// between makes the change fail instead of overwriting the newer credential.
    pub async fn verify_local_password_for_user(
        &self,
        user_id: Uuid,
        password: &str,
    ) -> Result<LocalCredentialProof, AppError> {
        let user = self
            .user_repository
            .get_by_id(user_id)
            .await?
            .ok_or_else(|| AppError::NotFound("User not found".to_string()))?;
        if !self.config.local_enabled {
            return Err(AppError::Validation(
                "Local authentication is disabled".to_string(),
            ));
        }
        if !user.is_active() {
            return Err(AppError::Auth("User is inactive".to_string()));
        }
        if !user.is_local() {
            return Err(AppError::Validation(
                "Password can only be changed for local users".to_string(),
            ));
        }
        self.verify_local_user_password(&user, password).await
    }

    /// Authenticates a user via OIDC (OpenID Connect) external identity provider.
    ///
    /// This method is called after OIDC token exchange and verification.
    /// The external_id is the subject (sub) claim from the OIDC ID token.
    ///
    /// Process:
    /// 1. Validates that OIDC auth is enabled
    /// 2. Looks up user by external ID (OIDC subject)
    /// 3. Verifies user is active and has OIDC auth source
    /// 4. Returns the authenticated user together with the verified identity
    ///    snapshot; the caller opens the audited session
    ///
    /// Note: OIDC token verification happens before this method is called.
    pub async fn authenticate_oidc(
        &self,
        external_id: &str,
        preferred_username: Option<&str>,
        email: Option<&str>,
        oidc_group_ids: &[String],
        provisioning_mode: OidcProvisioningMode,
    ) -> Result<FederatedAuthentication, AppError> {
        // Look up user by OIDC subject (external_id), optionally provisioning on first login.
        let user = self
            .resolve_or_provision_oidc_user(
                external_id,
                preferred_username,
                email,
                provisioning_mode,
            )
            .await?;

        // Verify user account is active
        if !user.is_active() {
            return Err(AppError::Auth("User is inactive".to_string()));
        }
        // Ensure user is configured for OIDC authentication
        if user.auth_source != "oidc" {
            return Err(AppError::Auth("User is not an OIDC account".to_string()));
        }

        // Materialize external group claims before issuing a session. Persisted
        // membership is the RBAC source of truth for both browser sessions and
        // personal API tokens; a sync failure must not create a logged-in user
        // with stale permissions.
        self.user_repository
            .sync_oidc_group_memberships(user.id, oidc_group_ids)
            .await?;

        // The verified subject and source travel with the sign-in. Issuance
        // re-reads the identity row and refuses this snapshot once the account
        // was disabled, retargeted or converted.
        let proof = FederatedIdentityProof::from_verified_identity(external_id, &user.auth_source);

        Ok(FederatedAuthentication { user, proof })
    }

    async fn resolve_or_provision_oidc_user(
        &self,
        external_id: &str,
        preferred_username: Option<&str>,
        email: Option<&str>,
        provisioning_mode: OidcProvisioningMode,
    ) -> Result<User, AppError> {
        if let Some(user) = self.user_repository.get_by_external_id(external_id).await? {
            return Ok(user);
        }

        if provisioning_mode == OidcProvisioningMode::Manual {
            return Err(AppError::Auth(
                "User is not registered for OIDC".to_string(),
            ));
        }

        let username_seed = preferred_username
            .and_then(|value| {
                let trimmed = value.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            })
            .or_else(|| {
                email.and_then(|value| {
                    value
                        .split_once('@')
                        .map(|(local, _)| local)
                        .filter(|local| !local.trim().is_empty())
                })
            })
            .unwrap_or("oidc-user");
        let username_base = sanitize_username_seed(username_seed);
        let username = self.unique_username(&username_base).await?;

        let email_base = sanitize_email_seed(email, external_id);
        let user_email = self.unique_email(&email_base).await?;

        self.user_repository
            .create_user(User {
                id: Uuid::now_v7(),
                username,
                email: user_email,
                status: "active".to_string(),
                auth_source: "oidc".to_string(),
                external_id: Some(external_id.to_string()),
            })
            .await
    }

    async fn unique_username(&self, base: &str) -> Result<String, AppError> {
        let base = if base.is_empty() { "oidc-user" } else { base };
        for index in 0..100 {
            let candidate = if index == 0 {
                base.to_string()
            } else {
                format!("{}-{}", base, index + 1)
            };
            if self
                .user_repository
                .get_by_username_or_email(&candidate)
                .await?
                .is_none()
            {
                return Ok(candidate);
            }
        }
        Err(AppError::Conflict(
            "Failed to allocate unique OIDC username".to_string(),
        ))
    }

    async fn unique_email(&self, base: &str) -> Result<String, AppError> {
        let (local_raw, domain_raw) = base.split_once('@').unwrap_or((base, "oidc.local"));
        let local_base = if local_raw.trim().is_empty() {
            "oidc-user"
        } else {
            local_raw.trim()
        };
        let domain_base = if domain_raw.trim().is_empty() {
            "oidc.local"
        } else {
            domain_raw.trim()
        };

        for index in 0..100 {
            let candidate = if index == 0 {
                format!("{}@{}", local_base, domain_base)
            } else {
                format!("{}+{}@{}", local_base, index + 1, domain_base)
            };
            if self
                .user_repository
                .get_by_username_or_email(&candidate)
                .await?
                .is_none()
            {
                return Ok(candidate);
            }
        }

        Err(AppError::Conflict(
            "Failed to allocate unique OIDC email".to_string(),
        ))
    }

    /// Resolves a session ID to a user and session tuple.
    ///
    /// Used by middleware to validate session cookies on each request.
    ///
    /// Returns None if:
    /// - Session doesn't exist
    /// - Session is expired or revoked
    /// - User doesn't exist
    /// - User account is inactive
    /// - A local account's password was stored after this session was opened
    ///
    /// Returns Some((user, session)) if all validations pass.
    pub async fn resolve_session(
        &self,
        session_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Option<(User, AuthSession)>, AppError> {
        // Retrieve session from database
        let session = match self.session_repository.get_session(session_id).await? {
            Some(session) => session,
            None => return Ok(None),
        };

        // Check if session is still active (not expired, not revoked)
        if !session.is_active(now) {
            return Ok(None);
        }

        // Retrieve user associated with the session
        let user = match self.user_repository.get_by_id(session.user_id).await? {
            Some(user) => user,
            None => return Ok(None),
        };

        // Verify user account is still active
        if !user.is_active() {
            return Ok(None);
        }

        // A local password is a rotating credential. Issuance already refuses a
        // receipt that a reset superseded, and the reset transaction revokes the
        // sessions it can see; this check also covers a credential written
        // outside that transaction (startup rotation, direct maintenance). A
        // local account without a credential row can no longer authenticate at
        // all, so its sessions stop here too.
        if user.is_local() {
            let current_password_is_older_than_session = self
                .credential_repository
                .get_by_user_id(user.id)
                .await?
                .is_some_and(|credential| credential.password_changed_at <= session.created_at);
            if !current_password_is_older_than_session {
                return Ok(None);
            }
        }

        Ok(Some((user, session)))
    }

    /// Refreshes a session: validates it and extends TTL if still active.
    ///
    /// Used by session-refresh endpoint for frontend 401 handling.
    /// For both local and OIDC auth: validates session, extends expires_at, returns user+session.
    /// A remembered session is extended only up to its absolute deadline, and the
    /// returned session is the row the guarded update actually wrote: a revoke or
    /// expiry that wins the race yields `None` instead of a success response.
    pub async fn refresh_session(
        &self,
        session_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Option<(User, AuthSession)>, AppError> {
        let Some((user, session)) = self.resolve_session(session_id, now).await? else {
            return Ok(None);
        };

        let new_expires_at = session.refresh_deadline(now, self.config.session_ttl_seconds)?;
        if new_expires_at <= now {
            return Ok(None);
        }

        let Some(refreshed_session) = self
            .session_repository
            .extend_session(session_id, new_expires_at)
            .await?
        else {
            return Ok(None);
        };

        Ok(Some((user, refreshed_session)))
    }

    /// Logs out a user by revoking their session.
    ///
    /// The session is marked as revoked in the database, preventing further use.
    pub async fn logout(&self, session_id: Uuid, now: DateTime<Utc>) -> Result<(), AppError> {
        self.session_repository
            .revoke_session(session_id, now)
            .await
    }

    /// Creates an authentication session for a local sign-in and its mandatory
    /// audit event.
    ///
    /// The session ID is generated using UUID v7 (time-based UUID).
    /// Session expiration is calculated from the configured TTL: an ordinary
    /// session expires after the inactivity TTL, while an explicit
    /// `remember_device` opt-in opens one whose absolute deadline is
    /// `remember_device_ttl_seconds` and which refresh can never extend past it.
    ///
    /// `proof` is the receipt of the credential the password check matched.
    /// Issuance is bound to it: a reset that committed after that check fails
    /// the issuance instead of minting a usable session. The repository commits
    /// the session and audit rows in one transaction.
    pub async fn open_local_session(
        &self,
        user_id: Uuid,
        audit_event: AuditEvent,
        remember_device: bool,
        proof: LocalCredentialProof,
    ) -> Result<AuthSession, AppError> {
        self.issue_session(
            user_id,
            audit_event,
            remember_device,
            SessionAuthentication::LocalPassword(proof),
        )
        .await
    }

    /// Creates an authentication session for an identity-provider sign-in and
    /// its mandatory audit event.
    ///
    /// `proof` is the verified subject snapshot. The repository re-reads the
    /// identity row under its shared lock and refuses the snapshot once the
    /// account is disabled, retargeted or converted, so no session outlives the
    /// identity it was proved for.
    pub async fn open_federated_session(
        &self,
        user_id: Uuid,
        audit_event: AuditEvent,
        remember_device: bool,
        proof: FederatedIdentityProof,
    ) -> Result<AuthSession, AppError> {
        self.issue_session(
            user_id,
            audit_event,
            remember_device,
            SessionAuthentication::FederatedIdentity(proof),
        )
        .await
    }

    async fn issue_session(
        &self,
        user_id: Uuid,
        audit_event: AuditEvent,
        remember_device: bool,
        authentication: SessionAuthentication,
    ) -> Result<AuthSession, AppError> {
        let remembered_ttl = remember_device.then_some(self.config.remember_device_ttl_seconds);
        let session = AuthSession::open(
            Utc::now(),
            user_id,
            self.config.session_ttl_seconds,
            remembered_ttl,
        )?;

        self.session_repository
            .create_session(session, audit_event, authentication)
            .await
    }

    async fn verify_local_user_password(
        &self,
        user: &User,
        password: &str,
    ) -> Result<LocalCredentialProof, AppError> {
        let password = password.trim();
        if validate_local_password(password, self.config.password_min_length).is_err() {
            return Err(AppError::Auth("Invalid credentials".to_string()));
        }

        let credential = self.credential_repository.get_by_user_id(user.id).await?;
        let Some(credential) = credential else {
            verify_dummy_password(password)?;
            return Err(invalid_credentials());
        };

        let password_input = format!("{}{}", password, self.config.password_pepper);
        let parsed_hash = match PasswordHash::new(&credential.password_hash) {
            Ok(hash) => hash,
            Err(_) => {
                verify_dummy_password(password)?;
                return Err(invalid_credentials());
            }
        };
        Argon2::default()
            .verify_password(password_input.as_bytes(), &parsed_hash)
            .map_err(|_| invalid_credentials())?;

        Ok(LocalCredentialProof::from_verified_stored_hash(
            &credential.password_hash,
        ))
    }
}

fn verify_dummy_password(password: &str) -> Result<(), AppError> {
    static DUMMY_HASH: OnceLock<Result<String, ()>> = OnceLock::new();
    let encoded = DUMMY_HASH
        .get_or_init(|| {
            Argon2::default()
                .hash_password(b"non-account-password-work")
                .map(|hash| hash.to_string())
                .map_err(|_| ())
        })
        .as_ref()
        .map_err(|_| invalid_credentials())?;
    let parsed = PasswordHash::new(encoded).map_err(|_| invalid_credentials())?;
    let _ = Argon2::default().verify_password(password.as_bytes(), &parsed);
    Ok(())
}

/// The single answer for every failed local credential check.
fn invalid_credentials() -> AppError {
    AppError::Auth("Invalid credentials".to_string())
}

fn sanitize_username_seed(value: &str) -> String {
    let mut normalized = value
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>();
    normalized = normalized.trim_matches('-').to_string();
    if normalized.is_empty() {
        "oidc-user".to_string()
    } else {
        normalized.chars().take(48).collect()
    }
}

fn sanitize_email_seed(email: Option<&str>, subject: &str) -> String {
    let trimmed = email.map(str::trim).unwrap_or_default();
    if !trimmed.is_empty() && trimmed.contains('@') {
        return trimmed.to_string();
    }
    let mut local = subject
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>();
    local = local.trim_matches('-').to_string();
    if local.is_empty() {
        local = "oidc-user".to_string();
    }
    format!("{}@oidc.local", local)
}
