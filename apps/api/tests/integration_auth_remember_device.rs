//! Remembered-device session contract (`POST /api/v1/auth/login`,
//! OIDC login state, `POST /api/v1/auth/session-refresh`).
//!
//! These tests drive the real `AuthService` against an in-process session
//! repository so the asserted behaviour is the product's own deadline
//! arithmetic and its refusals: an ordinary session keeps the inactivity TTL, a
//! remembered one carries an absolute deadline that refresh never passes, and a
//! guarded update that matched no row is never reported as a successful refresh.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use piping_backend::api::rest::routes::auth::{LoginRequest, OidcLoginQuery};
use piping_inventory_domain::access_control::application::AuthService;
use piping_inventory_domain::access_control::domain::{
    AuthSession, CredentialExpectation, Group, LocalCredentialProof, OidcProvisioningMode,
    SessionAuthentication, User, UserCredential,
};
use piping_inventory_domain::access_control::infrastructure::persistence::{
    AuthSessionRepository, UserCredentialRepository, UserListFilter, UserRepository,
};
use piping_inventory_domain::audit::domain::AuditEvent;
use piping_inventory_domain::config::AuthConfig;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::shared::pagination::PageResult;
use sqlx::{Postgres, Transaction};

const SESSION_TTL_SECONDS: u64 = 86_400;
const REMEMBER_TTL_SECONDS: u64 = 2_592_000;
const USERNAME: &str = "remembered-user";
const PASSWORD: &str = "Remembered-User-1!";
const REPLACED_PASSWORD: &str = "Remembered-User-2!";

fn auth_config() -> AuthConfig {
    AuthConfig {
        local_enabled: true,
        password_pepper: String::new(),
        session_ttl_seconds: SESSION_TTL_SECONDS,
        remember_device_ttl_seconds: REMEMBER_TTL_SECONDS,
        ..AuthConfig::default()
    }
}

/// The stored PHC string for a password, hashed the way the verifier expects
/// them (the fixture configures no pepper).
fn stored_hash(password: &str) -> String {
    use argon2::{Argon2, PasswordHasher};

    Argon2::default()
        .hash_password(password.as_bytes())
        .expect("argon2 hash")
        .to_string()
}

fn audit_event() -> AuditEvent {
    AuditEvent {
        id: Uuid::now_v7(),
        event_type: "auth.signin".to_string(),
        actor_id: None,
        actor_kind: "user".to_string(),
        target_type: None,
        target_id: None,
        metadata: serde_json::json!({}),
        created_at: Utc::now(),
    }
}

fn active_user(id: Uuid) -> User {
    User {
        id,
        username: USERNAME.to_string(),
        email: "remembered-user@example.test".to_string(),
        status: "active".to_string(),
        auth_source: "local".to_string(),
        external_id: None,
    }
}

// ---------------------------------------------------------------------------
// Fakes: a session store that mirrors the SQL guards, and a user lookup.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RecordedExtend {
    session_id: Uuid,
    requested_expires_at: DateTime<Utc>,
}

#[derive(Default)]
struct FakeSessionStore {
    /// The committed credential the store fences issuance against, the same row
    /// the SQL adapter reads `FOR SHARE`.
    credentials: Mutex<Option<Arc<FakeCredentials>>>,
    /// The identity row the same admission re-reads under its shared lock.
    users: Mutex<Option<Arc<FakeUsers>>>,
    session: Mutex<Option<AuthSession>>,
    created: Mutex<Vec<AuthSession>>,
    audits: Mutex<Vec<Uuid>>,
    extends: Mutex<Vec<RecordedExtend>>,
    revocations: Mutex<Vec<Uuid>>,
    /// Simulates a revoke that lands between the service's read and the guarded
    /// update: the update then matches no row.
    revoke_before_extend: Mutex<bool>,
}

impl FakeSessionStore {
    fn new(credentials: Arc<FakeCredentials>, users: Arc<FakeUsers>) -> Self {
        Self {
            credentials: Mutex::new(Some(credentials)),
            users: Mutex::new(Some(users)),
            ..Self::default()
        }
    }

    fn stored(&self) -> AuthSession {
        self.session
            .lock()
            .expect("session lock")
            .clone()
            .expect("session row")
    }

    fn created(&self) -> Vec<AuthSession> {
        self.created.lock().expect("created lock").clone()
    }

    fn audits(&self) -> Vec<Uuid> {
        self.audits.lock().expect("audits lock").clone()
    }

    fn revoke_before_extend(&self) {
        *self.revoke_before_extend.lock().expect("flag lock") = true;
    }

    fn extends(&self) -> Vec<RecordedExtend> {
        self.extends.lock().expect("extends lock").clone()
    }

    /// The password reset's revocation, applied to whatever row is live.
    fn revoke_active(&self, revoked_at: DateTime<Utc>) {
        if let Some(session) = self.session.lock().expect("session lock").as_mut()
            && session.revoked_at.is_none()
        {
            session.revoked_at = Some(revoked_at);
        }
    }
}

#[async_trait]
impl AuthSessionRepository for FakeSessionStore {
    async fn create_session(
        &self,
        session: AuthSession,
        audit_event: AuditEvent,
        authentication: SessionAuthentication,
    ) -> Result<AuthSession, AppError> {
        // Same fence as the SQL adapter: the identity row is re-read first, then
        // a local issuance is refused, without a session row or a success audit
        // event, once the credential it verified is no longer the committed one.
        let identity = self
            .users
            .lock()
            .expect("identity lock")
            .as_ref()
            .expect("identity store")
            .snapshot();
        let identity_permits = match &authentication {
            SessionAuthentication::LocalPassword(_) => {
                identity.status == "active" && identity.auth_source == "local"
            }
            SessionAuthentication::FederatedIdentity(proof) => proof.matches_identity(
                &identity.status,
                &identity.auth_source,
                identity.external_id.as_deref(),
            ),
        };
        if !identity_permits {
            return Err(AppError::Auth("Invalid credentials".to_string()));
        }
        if let SessionAuthentication::LocalPassword(proof) = &authentication {
            let current = self
                .credentials
                .lock()
                .expect("credential lock")
                .as_ref()
                .expect("credential store")
                .committed_hash();
            if !proof.matches_stored_hash(&current) {
                return Err(AppError::Auth("Invalid credentials".to_string()));
            }
        }
        self.audits
            .lock()
            .expect("audits lock")
            .push(audit_event.id);
        self.created
            .lock()
            .expect("created lock")
            .push(session.clone());
        *self.session.lock().expect("session lock") = Some(session.clone());
        Ok(session)
    }

    async fn get_session(&self, session_id: Uuid) -> Result<Option<AuthSession>, AppError> {
        Ok(self
            .session
            .lock()
            .expect("session lock")
            .clone()
            .filter(|session| session.id == session_id))
    }

    async fn extend_session(
        &self,
        session_id: Uuid,
        new_expires_at: DateTime<Utc>,
    ) -> Result<Option<AuthSession>, AppError> {
        self.extends
            .lock()
            .expect("extends lock")
            .push(RecordedExtend {
                session_id,
                requested_expires_at: new_expires_at,
            });

        if *self.revoke_before_extend.lock().expect("flag lock") {
            *self.revoke_before_extend.lock().expect("flag lock") = false;
            let mut slot = self.session.lock().expect("session lock");
            if let Some(session) = slot.as_mut() {
                session.revoked_at = Some(Utc::now());
            }
            return Ok(None);
        }

        let mut slot = self.session.lock().expect("session lock");
        let Some(session) = slot.as_mut() else {
            return Ok(None);
        };
        // Same guard and clamp as the SQL statement.
        if session.revoked_at.is_some() || session.expires_at <= Utc::now() {
            return Ok(None);
        }
        session.expires_at = match session.remember_until {
            Some(absolute_deadline) => new_expires_at
                .min(absolute_deadline)
                .max(session.expires_at),
            None => new_expires_at,
        };
        Ok(Some(session.clone()))
    }

    async fn revoke_session(
        &self,
        session_id: Uuid,
        revoked_at: DateTime<Utc>,
    ) -> Result<(), AppError> {
        self.revocations
            .lock()
            .expect("revocations lock")
            .push(session_id);
        let mut slot = self.session.lock().expect("session lock");
        if let Some(session) = slot.as_mut()
            && session.id == session_id
        {
            session.revoked_at = Some(revoked_at);
        }
        Ok(())
    }
}

struct FakeUsers {
    user: Mutex<User>,
}

#[async_trait]
impl UserRepository for FakeUsers {
    async fn get_by_id(&self, user_id: Uuid) -> Result<Option<User>, AppError> {
        let user = self.user.lock().expect("user lock").clone();
        Ok((user.id == user_id).then_some(user))
    }

    async fn get_by_username_or_email(&self, identifier: &str) -> Result<Option<User>, AppError> {
        let user = self.user.lock().expect("user lock").clone();
        let matches = user.username.eq_ignore_ascii_case(identifier)
            || user.email.eq_ignore_ascii_case(identifier);
        Ok(matches.then_some(user))
    }

    async fn get_by_external_id(&self, external_id: &str) -> Result<Option<User>, AppError> {
        let user = self.user.lock().expect("user lock").clone();
        Ok((user.external_id.as_deref() == Some(external_id)).then_some(user))
    }

    async fn list_users(&self) -> Result<Vec<User>, AppError> {
        Ok(Vec::new())
    }

    async fn list_users_page(
        &self,
        _filter: UserListFilter,
        limit: u32,
        offset: u32,
    ) -> Result<PageResult<User>, AppError> {
        Ok(PageResult {
            items: Vec::new(),
            total: 0,
            limit,
            offset,
        })
    }

    async fn create_user(&self, user: User) -> Result<User, AppError> {
        Ok(user)
    }

    async fn update_user(&self, user: User) -> Result<User, AppError> {
        Ok(user)
    }

    async fn delete_user(&self, _user_id: Uuid) -> Result<bool, AppError> {
        Ok(false)
    }

    async fn list_groups_by_external_ids(
        &self,
        _external_ids: &[String],
    ) -> Result<Vec<Group>, AppError> {
        Ok(Vec::new())
    }

    async fn list_groups_for_user(&self, _user_id: Uuid) -> Result<Vec<Group>, AppError> {
        Ok(Vec::new())
    }

    async fn sync_oidc_group_memberships(
        &self,
        _user_id: Uuid,
        _oidc_group_ids: &[String],
    ) -> Result<(), AppError> {
        Ok(())
    }
}

/// The account's credential row as a reader sees it.
///
/// A reset first writes `pending` and only `commit_reset` makes it visible, so a
/// password check that runs while the reset is open still verifies the previous
/// password — the same snapshot a plain `SELECT` gets from MVCC.
struct FakeCredentials {
    committed: Mutex<UserCredential>,
    pending: Mutex<Option<UserCredential>>,
}

impl FakeCredentials {
    fn new(user_id: Uuid, password: &str, password_changed_at: DateTime<Utc>) -> Self {
        Self {
            committed: Mutex::new(UserCredential {
                user_id,
                password_hash: stored_hash(password),
                password_changed_at,
            }),
            pending: Mutex::new(None),
        }
    }

    fn committed_hash(&self) -> String {
        self.committed
            .lock()
            .expect("credential lock")
            .password_hash
            .clone()
    }

    fn set_password_changed_at(&self, value: DateTime<Utc>) {
        self.committed
            .lock()
            .expect("credential lock")
            .password_changed_at = value;
    }

    /// A reset that has written its new credential but not committed.
    fn begin_reset(&self, password: &str) {
        let user_id = self.committed.lock().expect("credential lock").user_id;
        *self.pending.lock().expect("pending lock") = Some(UserCredential {
            user_id,
            password_hash: stored_hash(password),
            password_changed_at: Utc::now(),
        });
    }

    /// The reset commits: readers see the new hash and its revocation ends the
    /// sessions it could see.
    fn commit_reset(&self, sessions: &FakeSessionStore) {
        let committed = self
            .pending
            .lock()
            .expect("pending lock")
            .take()
            .expect("open reset");
        *self.committed.lock().expect("credential lock") = committed.clone();
        sessions.revoke_active(committed.password_changed_at);
    }
}

#[async_trait]
impl UserCredentialRepository for FakeCredentials {
    async fn get_by_user_id(&self, user_id: Uuid) -> Result<Option<UserCredential>, AppError> {
        let mut credential = self.committed.lock().expect("credential lock").clone();
        credential.user_id = user_id;
        Ok(Some(credential))
    }

    async fn replace_local_password_in_transaction(
        &self,
        _transaction: &mut Transaction<'_, Postgres>,
        _user_id: Uuid,
        _password_hash: &str,
        _expectation: CredentialExpectation<'_>,
    ) -> Result<UserCredential, AppError> {
        Err(AppError::Database("unused in this test".to_string()))
    }
}

struct Fixture {
    auth: AuthService,
    sessions: Arc<FakeSessionStore>,
    users: Arc<FakeUsers>,
    credentials: Arc<FakeCredentials>,
    user_id: Uuid,
}

impl Fixture {
    fn new() -> Self {
        let user_id = Uuid::now_v7();
        // The credential predates every session this fixture opens.
        let credentials = Arc::new(FakeCredentials::new(
            user_id,
            PASSWORD,
            Utc::now() - Duration::days(1),
        ));
        let users = Arc::new(FakeUsers {
            user: Mutex::new(active_user(user_id)),
        });
        let sessions = Arc::new(FakeSessionStore::new(credentials.clone(), users.clone()));
        let auth = AuthService::new(
            users.clone(),
            credentials.clone(),
            sessions.clone(),
            auth_config(),
        );
        Self {
            auth,
            sessions,
            users,
            credentials,
            user_id,
        }
    }

    /// A receipt for the account's current committed password.
    async fn proof(&self) -> LocalCredentialProof {
        self.auth
            .authenticate_local(USERNAME, PASSWORD)
            .await
            .expect("current password verifies")
            .proof
    }

    /// A password reset that commits and revokes the sessions it can see.
    fn commit_password_reset(&self, password: &str) {
        self.credentials.begin_reset(password);
        self.credentials.commit_reset(&self.sessions);
    }

    fn set_user_status(&self, status: &str) {
        self.users.lock_user().status = status.to_string();
    }
}

impl FakeUsers {
    fn lock_user(&self) -> std::sync::MutexGuard<'_, User> {
        self.user.lock().expect("user lock")
    }

    /// The identity row as admission reads it.
    fn snapshot(&self) -> User {
        self.lock_user().clone()
    }

    /// Rewrites the identity the way an administrative edit does: the source and
    /// the federated binding are the security-relevant half.
    fn set_identity(&self, auth_source: &str, external_id: Option<&str>) {
        let mut user = self.lock_user();
        user.auth_source = auth_source.to_string();
        user.external_id = external_id.map(str::to_string);
    }
}

// ---------------------------------------------------------------------------
// Login
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ordinary_login_keeps_the_inactivity_ttl_and_no_absolute_deadline() {
    let fixture = Fixture::new();
    let before = Utc::now();

    let session = fixture
        .auth
        .open_local_session(fixture.user_id, audit_event(), false, fixture.proof().await)
        .await
        .expect("open session");

    let after = Utc::now();
    assert!(session.remember_until.is_none());
    assert!(session.expires_at >= before + Duration::seconds(SESSION_TTL_SECONDS as i64));
    assert!(session.expires_at <= after + Duration::seconds(SESSION_TTL_SECONDS as i64));
    assert_eq!(fixture.sessions.stored().expires_at, session.expires_at);
}

#[tokio::test]
async fn remembered_login_starts_at_and_records_the_absolute_deadline() {
    let fixture = Fixture::new();
    let before = Utc::now();

    let session = fixture
        .auth
        .open_local_session(fixture.user_id, audit_event(), true, fixture.proof().await)
        .await
        .expect("open remembered session");

    let after = Utc::now();
    assert_eq!(session.remember_until, Some(session.expires_at));
    assert!(
        session.expires_at >= before + Duration::seconds(REMEMBER_TTL_SECONDS as i64),
        "remembered session must start at the remember-device deadline"
    );
    assert!(
        session.expires_at <= after + Duration::seconds(REMEMBER_TTL_SECONDS as i64),
        "remembered session must not outlive the remember-device TTL"
    );
    assert_eq!(
        fixture.sessions.stored().remember_until,
        session.remember_until
    );
}

#[tokio::test]
async fn login_request_defaults_to_not_remembering_the_device() {
    let omitted: LoginRequest =
        serde_json::from_str(r#"{"identifier":"admin","password":"secret"}"#)
            .expect("login request without remember_device");
    let explicit: LoginRequest = serde_json::from_str(
        r#"{"identifier":"admin","password":"secret","remember_device":true}"#,
    )
    .expect("login request with remember_device");

    assert!(!omitted.remember_device);
    assert!(explicit.remember_device);
}

#[tokio::test]
async fn oidc_login_state_defaults_to_not_remembering_the_device() {
    let omitted: OidcLoginQuery =
        serde_json::from_str(r#"{"redirect_to":"/workspace"}"#).expect("login query");
    let explicit: OidcLoginQuery =
        serde_json::from_str(r#"{"redirect_to":null,"remember_device":true}"#)
            .expect("login query with opt-in");

    assert_eq!(omitted.remember_device, None);
    assert_eq!(explicit.remember_device, Some(true));
}

// ---------------------------------------------------------------------------
// Refresh
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ordinary_refresh_extends_by_the_inactivity_ttl() {
    let fixture = Fixture::new();
    let session = fixture
        .auth
        .open_local_session(fixture.user_id, audit_event(), false, fixture.proof().await)
        .await
        .expect("open session");
    let now = Utc::now() + Duration::hours(1);

    let (_, refreshed) = fixture
        .auth
        .refresh_session(session.id, now)
        .await
        .expect("refresh")
        .expect("active session refreshes");

    assert_eq!(
        refreshed.expires_at,
        now + Duration::seconds(SESSION_TTL_SECONDS as i64)
    );
    let extends = fixture.sessions.extends();
    assert_eq!(extends.len(), 1);
    assert_eq!(extends[0].session_id, session.id);
    assert_eq!(
        extends[0].requested_expires_at,
        now + Duration::seconds(SESSION_TTL_SECONDS as i64)
    );
}

#[tokio::test]
async fn remembered_refresh_is_capped_at_the_absolute_deadline() {
    let fixture = Fixture::new();
    let session = fixture
        .auth
        .open_local_session(fixture.user_id, audit_event(), true, fixture.proof().await)
        .await
        .expect("open remembered session");
    let absolute_deadline = session.remember_until.expect("absolute deadline");
    let now = absolute_deadline - Duration::minutes(10);

    let (_, refreshed) = fixture
        .auth
        .refresh_session(session.id, now)
        .await
        .expect("refresh")
        .expect("remembered session refreshes until its deadline");

    assert_eq!(refreshed.expires_at, absolute_deadline);
    assert_eq!(refreshed.remember_until, Some(absolute_deadline));
    assert_eq!(
        fixture.sessions.stored().expires_at,
        absolute_deadline,
        "stored expiry must not pass the absolute deadline"
    );
    let extends = fixture.sessions.extends();
    assert_eq!(extends.len(), 1);
    assert_eq!(extends[0].session_id, session.id);
    assert_eq!(
        extends[0].requested_expires_at, absolute_deadline,
        "the requested extension is clamped to the absolute deadline"
    );
}

#[tokio::test]
async fn remembered_refresh_does_not_shrink_to_the_inactivity_ttl() {
    let fixture = Fixture::new();
    let session = fixture
        .auth
        .open_local_session(fixture.user_id, audit_event(), true, fixture.proof().await)
        .await
        .expect("open remembered session");
    let now = Utc::now() + Duration::minutes(5);

    let (_, refreshed) = fixture
        .auth
        .refresh_session(session.id, now)
        .await
        .expect("refresh")
        .expect("remembered session refreshes");

    assert_eq!(
        refreshed.expires_at,
        session
            .remember_until
            .expect("absolute remembered deadline"),
        "an early refresh must keep the whole remembered lifetime"
    );
    assert_eq!(refreshed.expires_at, session.expires_at);
}

#[tokio::test]
async fn refresh_refuses_to_report_success_when_the_update_matched_no_row() {
    let fixture = Fixture::new();
    let session = fixture
        .auth
        .open_local_session(fixture.user_id, audit_event(), true, fixture.proof().await)
        .await
        .expect("open remembered session");
    fixture.sessions.revoke_before_extend();

    let result = fixture
        .auth
        .refresh_session(session.id, Utc::now())
        .await
        .expect("refresh must not fail");

    assert!(
        result.is_none(),
        "a guarded update that matched no active row is an expired session, not a refresh"
    );
    assert!(fixture.sessions.stored().revoked_at.is_some());
}

#[tokio::test]
async fn expired_remembered_session_is_not_revived_by_refresh() {
    let fixture = Fixture::new();
    let session = fixture
        .auth
        .open_local_session(fixture.user_id, audit_event(), true, fixture.proof().await)
        .await
        .expect("open remembered session");
    let absolute_deadline = session.remember_until.expect("absolute deadline");

    let result = fixture
        .auth
        .refresh_session(session.id, absolute_deadline + Duration::seconds(1))
        .await
        .expect("refresh must not fail");

    assert!(result.is_none());
    assert!(fixture.sessions.extends().is_empty());
}

#[tokio::test]
async fn inactive_user_cannot_refresh_a_remembered_session() {
    let fixture = Fixture::new();
    let session = fixture
        .auth
        .open_local_session(fixture.user_id, audit_event(), true, fixture.proof().await)
        .await
        .expect("open remembered session");
    fixture.set_user_status("inactive");

    let result = fixture
        .auth
        .refresh_session(session.id, Utc::now())
        .await
        .expect("refresh must not fail");

    assert!(result.is_none());
    assert!(fixture.sessions.extends().is_empty());
}

// ---------------------------------------------------------------------------
// Logout
// ---------------------------------------------------------------------------

#[tokio::test]
async fn logout_revokes_a_remembered_session() {
    let fixture = Fixture::new();
    let session = fixture
        .auth
        .open_local_session(fixture.user_id, audit_event(), true, fixture.proof().await)
        .await
        .expect("open remembered session");

    fixture
        .auth
        .logout(session.id, Utc::now())
        .await
        .expect("logout");

    assert!(fixture.sessions.stored().revoked_at.is_some());
    let resolved = fixture
        .auth
        .resolve_session(session.id, Utc::now())
        .await
        .expect("resolve");
    assert!(
        resolved.is_none(),
        "a revoked remembered session stays revoked"
    );
}

// ---------------------------------------------------------------------------
// Password change
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_session_opened_under_the_current_password_keeps_resolving() {
    let fixture = Fixture::new();
    let session = fixture
        .auth
        .open_local_session(fixture.user_id, audit_event(), false, fixture.proof().await)
        .await
        .expect("open session");

    let resolved = fixture
        .auth
        .resolve_session(session.id, Utc::now())
        .await
        .expect("resolve");

    assert!(
        resolved.is_some(),
        "a session opened after the stored password change must stay usable"
    );
}

#[tokio::test]
async fn a_session_opened_before_the_stored_password_stops_resolving() {
    let fixture = Fixture::new();
    let session = fixture
        .auth
        .open_local_session(fixture.user_id, audit_event(), true, fixture.proof().await)
        .await
        .expect("open remembered session");

    // The credential is replaced after this session was minted: that is exactly
    // the state a password change leaves behind if its revocation never reached
    // this row.
    fixture
        .credentials
        .set_password_changed_at(session.created_at + Duration::seconds(1));

    let resolved = fixture
        .auth
        .resolve_session(session.id, Utc::now())
        .await
        .expect("resolve");

    assert!(
        resolved.is_none(),
        "a session opened under the previous password must not survive the change"
    );

    let refreshed = fixture
        .auth
        .refresh_session(session.id, Utc::now())
        .await
        .expect("refresh must not fail");
    assert!(
        refreshed.is_none(),
        "refresh must not revive a session the password change invalidated"
    );
}

#[tokio::test]
async fn a_sign_in_verified_before_a_committed_reset_cannot_mint_a_session() {
    let fixture = Fixture::new();

    // The reset writes its new credential at T0 but has not committed, so the
    // password check below still reads the committed previous credential — the
    // interleaving a timestamp fence cannot see, because the sign-in starts after
    // the reset and the reset commits after the check.
    fixture.credentials.begin_reset(REPLACED_PASSWORD);
    let proof = fixture
        .auth
        .authenticate_local(USERNAME, PASSWORD)
        .await
        .expect("the committed previous password verifies")
        .proof;
    fixture.credentials.commit_reset(&fixture.sessions);

    let stale_audit_event = audit_event();
    let audit_id = stale_audit_event.id;
    let issued = fixture
        .auth
        .open_local_session(fixture.user_id, stale_audit_event, false, proof)
        .await;

    assert!(
        issued.is_err(),
        "a receipt from the superseded credential must not mint a session"
    );
    assert!(
        fixture.sessions.created().is_empty(),
        "no session row may be written for a stale receipt"
    );
    assert!(
        !fixture.sessions.audits().contains(&audit_id),
        "no success audit event may be recorded for a stale receipt"
    );

    // The reset's password is the account's credential now and signs in normally.
    let current = fixture
        .auth
        .authenticate_local(USERNAME, REPLACED_PASSWORD)
        .await
        .expect("the reset password verifies");
    let session = fixture
        .auth
        .open_local_session(fixture.user_id, audit_event(), false, current.proof)
        .await
        .expect("the current credential issues a session");
    assert!(
        fixture
            .auth
            .resolve_session(session.id, Utc::now())
            .await
            .expect("resolve")
            .is_some(),
        "an ordinary current-password sign-in must work"
    );

    // A further reset ends the session it can see.
    fixture.commit_password_reset("Remembered-User-3!");
    assert!(
        fixture
            .auth
            .resolve_session(session.id, Utc::now())
            .await
            .expect("resolve")
            .is_none(),
        "a reset after issuance must revoke the new session"
    );
}

#[tokio::test]
async fn a_local_sign_in_refuses_an_account_disabled_after_verification() {
    let fixture = Fixture::new();
    let proof = fixture.proof().await;
    fixture.set_user_status("inactive");

    let audit_event = audit_event();
    let audit_id = audit_event.id;
    let issued = fixture
        .auth
        .open_local_session(fixture.user_id, audit_event, false, proof)
        .await;

    assert!(issued.is_err(), "a disabled account must not be admitted");
    assert!(
        fixture.sessions.created().is_empty(),
        "a disabled account must leave no session row"
    );
    assert!(
        !fixture.sessions.audits().contains(&audit_id),
        "a disabled account must leave no success audit event"
    );
}

#[tokio::test]
async fn a_local_sign_in_refuses_an_account_converted_to_a_federated_source() {
    let fixture = Fixture::new();
    let proof = fixture.proof().await;
    fixture
        .users
        .set_identity("oidc", Some("subject-converted"));

    assert!(
        fixture
            .auth
            .open_local_session(fixture.user_id, audit_event(), false, proof)
            .await
            .is_err(),
        "an old credential row must not admit a converted account"
    );
    assert!(fixture.sessions.created().is_empty());
}

#[tokio::test]
async fn a_federated_sign_in_refuses_a_retargeted_external_identity() {
    let fixture = Fixture::new();
    fixture.users.set_identity("oidc", Some("subject-a"));
    let authenticated = fixture
        .auth
        .authenticate_oidc("subject-a", None, None, &[], OidcProvisioningMode::Manual)
        .await
        .expect("the federated account signs in");
    fixture.users.set_identity("oidc", Some("subject-b"));

    assert!(
        fixture
            .auth
            .open_federated_session(
                authenticated.user.id,
                audit_event(),
                false,
                authenticated.proof,
            )
            .await
            .is_err(),
        "a retargeted account must not be admitted under the old subject"
    );
    assert!(fixture.sessions.created().is_empty());
}
