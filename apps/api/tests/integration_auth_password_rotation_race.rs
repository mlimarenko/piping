//! Password reset versus local session issuance (`POST /api/v1/auth/login`).
//!
//! A local sign-in verifies a stored credential and only later writes its
//! session row. A reset that started before that verification and commits before
//! the row exists is invisible to any timestamp comparison — the sign-in began
//! after the stored change instant — so these tests drive the real repositories
//! and prove issuance itself is bound to the credential the password check
//! matched.
//!
//! Requires PostgreSQL and Redis; run with:
//! `cargo test --test integration_auth_password_rotation_race -- --ignored`

mod common;

use axum::http::StatusCode;
use chrono::Utc;
use serde_json::json;
use uuid::Uuid;

use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, login_and_get_cookie, request,
    unique_suffix,
};
use piping_inventory_domain::audit::domain::AuditEvent;

const INITIAL_PASSWORD: &str = "Rotation-Race-Initial-1!";
const RESET_PASSWORD: &str = "Rotation-Race-Reset-2!";
const SECOND_RESET_PASSWORD: &str = "Rotation-Race-Reset-3!";

fn signin_audit_event() -> AuditEvent {
    AuditEvent {
        id: Uuid::now_v7(),
        event_type: "auth.signin".to_string(),
        actor_id: None,
        actor_kind: "user".to_string(),
        target_type: None,
        target_id: None,
        metadata: json!({}),
        created_at: Utc::now(),
    }
}

/// Creates a local user through the admin API with a known password.
async fn seed_local_user(
    app: &axum::Router,
    admin_cookie: &str,
    password: &str,
) -> Result<(Uuid, String), Box<dyn std::error::Error + Send + Sync>> {
    let username = format!("rotation-race-{}", unique_suffix());
    let body = json!({
        "username": username,
        "email": format!("{username}@test.local"),
        "status": "active",
        "auth_source": "local",
        "credential": { "mode": "manual", "password": password },
    })
    .to_string();
    let (status, response) = request(
        app,
        "POST",
        "/api/v1/admin/access-control/users",
        Some(&body),
        Some(admin_cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "seed user: {}",
        String::from_utf8_lossy(&response)
    );
    let payload: serde_json::Value = serde_json::from_slice(&response)?;
    let id = payload
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or("created user has no id")?;
    Ok((Uuid::parse_str(id)?, username))
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn a_reset_that_commits_between_verification_and_issuance_cannot_mint_a_session()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let admin_cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin login")?;
    let (user_id, username) = seed_local_user(&app, &admin_cookie, INITIAL_PASSWORD).await?;

    // A live session of the account. Holding its row lock keeps the reset below
    // uncommitted for as long as this test needs, and gives that reset a session
    // to revoke.
    assert!(
        login_and_get_cookie(&app, &username, INITIAL_PASSWORD)
            .await
            .is_some(),
        "the seeded password must sign in"
    );
    // The gate keeps its own connection: the application pool is deliberately
    // small, and the verification below needs a second one while the reset holds
    // the first.
    let gate_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&common::database_url())
        .await?;
    let mut reset_gate = gate_pool.begin().await?;
    let locked_session: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM auth_session WHERE user_id = $1 AND revoked_at IS NULL FOR UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut *reset_gate)
    .await?;
    assert!(
        locked_session.is_some(),
        "the sign-in must have left a live session row to hold"
    );

    // T0: the reset writes its new credential and waits here, uncommitted.
    let reset_gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *reset_gate)
        .await?;
    let reset_state = state.clone();
    let reset = tokio::spawn(async move {
        reset_state
            .services
            .access_control_admin
            .set_local_password_manual(user_id, RESET_PASSWORD)
            .await
    });

    // The credential write is the statement before the revocation, so a reset
    // backend that reset_gate blocks on `auth_session` has already written the
    // new hash and not committed it. Waiting for that observed lock wait — not
    // for elapsed time — is what makes the check below read the old committed
    // hash instead of merely running before the reset started.
    let barrier_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut reset_is_blocked_by_gate = false;
    while tokio::time::Instant::now() < barrier_deadline {
        tokio::task::yield_now().await;
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM pg_stat_activity AS activity \
             WHERE activity.datname = current_database() \
               AND activity.pid <> pg_backend_pid() \
               AND $1 = ANY(pg_blocking_pids(activity.pid)) \
               AND activity.query ILIKE '%auth_session%'",
        )
        .bind(reset_gate_pid)
        // Separate autocommit reads avoid a transaction-cached activity snapshot.
        .fetch_one(&state.db_pool)
        .await?;
        if waiting > 0 {
            reset_is_blocked_by_gate = true;
            break;
        }
    }
    assert!(
        reset_is_blocked_by_gate,
        "the reset must write its credential and then wait on the session row this test holds"
    );

    // T1: the sign-in reads the still-committed previous credential and verifies
    // the previous password.
    let verification = state
        .services
        .auth
        .authenticate_local(&username, INITIAL_PASSWORD)
        .await
        .expect("the committed previous password verifies");

    // The reset commits and revokes every session it can see.
    reset_gate.commit().await?;
    reset.await??;

    // T2: issuance for the sign-in verified under T1 must fail: the credential it
    // matched is gone, so neither a session row nor a success audit event may be
    // written.
    let audit_event = signin_audit_event();
    let audit_id = audit_event.id;
    let issued = state
        .services
        .auth
        .open_local_session(user_id, audit_event, false, verification.proof)
        .await;
    assert!(
        issued.is_err(),
        "a receipt from the superseded credential must not mint a session"
    );

    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM auth_session WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(sessions, 1, "only the session the reset revoked may exist");
    let active_sessions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM auth_session WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(
        active_sessions, 0,
        "the reset ends the session it could see"
    );
    let audited: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_event WHERE id = $1")
        .bind(audit_id)
        .fetch_one(&state.db_pool)
        .await?;
    assert_eq!(
        audited, 0,
        "a refused issuance must not record a success audit event"
    );

    // The reset password is the account's credential now and signs in normally.
    assert!(
        login_and_get_cookie(&app, &username, RESET_PASSWORD)
            .await
            .is_some(),
        "the reset password must sign in"
    );
    assert!(
        login_and_get_cookie(&app, &username, INITIAL_PASSWORD)
            .await
            .is_none(),
        "the replaced password must stop working"
    );
    let current_session: Uuid = sqlx::query_scalar(
        "SELECT id FROM auth_session WHERE user_id = $1 AND revoked_at IS NULL ORDER BY created_at DESC LIMIT 1",
    )
    .bind(user_id)
    .fetch_one(&state.db_pool)
    .await?;
    assert!(
        state
            .services
            .auth
            .resolve_session(current_session, Utc::now())
            .await?
            .is_some(),
        "a session issued under the current credential resolves"
    );

    // A further reset ends the session that was issued after the first one.
    state
        .services
        .access_control_admin
        .set_local_password_manual(user_id, SECOND_RESET_PASSWORD)
        .await?;
    assert!(
        state
            .services
            .auth
            .resolve_session(current_session, Utc::now())
            .await?
            .is_none(),
        "a reset that lands after issuance must revoke the new session"
    );

    let _ = request(
        &app,
        "DELETE",
        &format!("/api/v1/admin/access-control/users/{user_id}"),
        None,
        Some(&admin_cookie),
    )
    .await;
    Ok(())
}

/// A security-relevant identity edit ends the account's live sessions in the same
/// transaction as the edit; a cosmetic profile edit does not.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn disabling_an_account_revokes_its_sessions_but_a_profile_edit_keeps_them()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let admin_cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin login")?;
    let (user_id, username) = seed_local_user(&app, &admin_cookie, INITIAL_PASSWORD).await?;
    assert!(
        login_and_get_cookie(&app, &username, INITIAL_PASSWORD)
            .await
            .is_some(),
        "the seeded password must sign in"
    );
    let session_id: Uuid =
        sqlx::query_scalar("SELECT id FROM auth_session WHERE user_id = $1 AND revoked_at IS NULL")
            .bind(user_id)
            .fetch_one(&state.db_pool)
            .await?;
    let user_path = format!("/api/v1/admin/access-control/users/{user_id}");

    let renamed = format!("{username}-renamed");
    let email = format!("{renamed}@test.local");
    for status in ["active", "inactive"] {
        let body = json!({
            "username": renamed,
            "email": email,
            "status": status,
            "auth_source": "local",
            "external_id": null,
        })
        .to_string();
        let (code, response) =
            request(&app, "PUT", &user_path, Some(&body), Some(&admin_cookie)).await?;
        assert_eq!(
            code,
            StatusCode::OK,
            "update to {status}: {}",
            String::from_utf8_lossy(&response)
        );

        let resolved = state
            .services
            .auth
            .resolve_session(session_id, Utc::now())
            .await?;
        if status == "active" {
            assert!(
                resolved.is_some(),
                "a cosmetic profile edit must keep the session usable"
            );
        } else {
            assert!(
                resolved.is_none(),
                "disabling the account must end the session issued before it"
            );
        }
    }

    let active_sessions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM auth_session WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(
        active_sessions, 0,
        "a disabled account keeps no live session"
    );

    let _ = request(&app, "DELETE", &user_path, None, Some(&admin_cookie)).await;
    Ok(())
}

/// A password replacement and a session issuance must not hold what each other
/// needs. The test plays the issuance half itself — identity shared, then the
/// credential shared — because that is the exact pair of locks `create_session`
/// takes before it inserts the row.
///
/// With the credential locked before the identity row, the replacement takes the
/// credential exclusively and then waits for the identity the test holds, while
/// the test's next step waits for the credential: a real deadlock both sides
/// abort from. With the canonical order the replacement takes the account's
/// secret-owner advisory lock and then waits on the identity row, so the
/// issuance half completes and the reset stays authoritative.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn a_password_replacement_and_an_issuance_share_one_lock_order()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let admin_cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin login")?;
    let (user_id, username) = seed_local_user(&app, &admin_cookie, INITIAL_PASSWORD).await?;
    assert!(
        login_and_get_cookie(&app, &username, INITIAL_PASSWORD)
            .await
            .is_some(),
        "the seeded password must sign in"
    );
    let pre_reset_session: Uuid =
        sqlx::query_scalar("SELECT id FROM auth_session WHERE user_id = $1 AND revoked_at IS NULL")
            .bind(user_id)
            .fetch_one(&state.db_pool)
            .await?;

    // The issuance half: identity row shared, then the credential row shared.
    // It holds its own connection so the application pool keeps one for the
    // replacement and one for the observer below.
    let issuance_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&common::database_url())
        .await?;
    let mut issuance = issuance_pool.begin().await?;
    let issuance_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *issuance)
        .await?;
    let identity_status: Option<String> =
        sqlx::query_scalar("SELECT status FROM identity_user WHERE id = $1 FOR SHARE")
            .bind(user_id)
            .fetch_optional(&mut *issuance)
            .await?;
    assert_eq!(identity_status.as_deref(), Some("active"));

    let reset_state = state.clone();
    let reset = tokio::spawn(async move {
        reset_state
            .services
            .access_control_admin
            .set_local_password_manual(user_id, RESET_PASSWORD)
            .await
    });

    // The replacement must be waiting on the identity row before it writes the
    // credential. A replacement that reaches the credential first is already on
    // the wrong side of the order and shows up here as a blocked credential read.
    // Observed in autocommit: a long-lived transaction may serve a cached activity
    // snapshot and never see the wait.
    let barrier_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut reset_waits_on_identity = false;
    while tokio::time::Instant::now() < barrier_deadline {
        tokio::task::yield_now().await;
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM pg_stat_activity AS activity \
             WHERE activity.datname = current_database() \
               AND activity.pid <> pg_backend_pid() \
               AND $1 = ANY(pg_blocking_pids(activity.pid)) \
               AND activity.query ILIKE '%identity_user%'",
        )
        .bind(issuance_pid)
        .fetch_one(&state.db_pool)
        .await?;
        if waiting > 0 {
            reset_waits_on_identity = true;
            break;
        }
    }
    assert!(
        reset_waits_on_identity,
        "the replacement must wait on the identity row before it writes the credential"
    );

    // Complete the issuance half while the replacement is still uncommitted. In
    // the wrong order this read waits on the replacement's credential lock and
    // the pair deadlocks; in the canonical order the credential is free.
    let stored_hash: Option<String> = sqlx::query_scalar(
        "SELECT password_hash FROM auth_user_credential WHERE user_id = $1 FOR SHARE",
    )
    .bind(user_id)
    .fetch_optional(&mut *issuance)
    .await
    .map_err(|error| format!("the issuance half must not wait on the replacement: {error}"))?;
    assert!(stored_hash.is_some());
    issuance
        .commit()
        .await
        .map_err(|error| format!("the issuance half must commit cleanly: {error}"))?;

    let reset_result = tokio::time::timeout(std::time::Duration::from_secs(30), reset)
        .await
        .map_err(|_| "the replacement must not hang behind the issuance locks")??;
    let credential = reset_result.map_err(|error| {
        format!("the replacement must not fail with a lock or database error: {error}")
    })?;
    assert_eq!(credential.user_id, user_id);

    // The reset stays authoritative and ends the session issued before it.
    assert!(
        login_and_get_cookie(&app, &username, RESET_PASSWORD)
            .await
            .is_some(),
        "the reset password must sign in"
    );
    assert!(
        login_and_get_cookie(&app, &username, INITIAL_PASSWORD)
            .await
            .is_none(),
        "the replaced password must stop working"
    );
    // The login above mints a new session, so the oracle is the captured
    // pre-reset row, not the number of live sessions.
    let revoked_at: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT revoked_at FROM auth_session WHERE id = $1")
            .bind(pre_reset_session)
            .fetch_one(&state.db_pool)
            .await?;
    assert!(
        revoked_at.is_some(),
        "the reset must end the session that existed before it committed"
    );

    let _ = request(
        &app,
        "DELETE",
        &format!("/api/v1/admin/access-control/users/{user_id}"),
        None,
        Some(&admin_cookie),
    )
    .await;
    Ok(())
}

/// Every other field-secret writer on this account takes the owner advisory lock
/// and only then the `identity_user` row. The password replacement must follow
/// that same order, so this test plays the other writer: advisory lock first,
/// then the identity row.
///
/// With the mirror applied after the credential write, the replacement holds the
/// identity row and waits for the advisory lock while the other writer holds the
/// advisory lock and waits for the identity row — a real deadlock. Applied in
/// the canonical order, the replacement waits on the advisory lock first, the
/// other writer's identity lock succeeds, and both finish without an error.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn a_password_replacement_follows_the_owner_advisory_lock_order()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let admin_cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin login")?;
    let (user_id, username) = seed_local_user(&app, &admin_cookie, INITIAL_PASSWORD).await?;
    assert!(
        login_and_get_cookie(&app, &username, INITIAL_PASSWORD)
            .await
            .is_some(),
        "the seeded password must sign in"
    );

    let pre_reset_session: Uuid =
        sqlx::query_scalar("SELECT id FROM auth_session WHERE user_id = $1 AND revoked_at IS NULL")
            .bind(user_id)
            .fetch_one(&state.db_pool)
            .await?;

    // The other writer's gate: the account's secret-owner advisory lock.
    let gate_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&common::database_url())
        .await?;
    let mut gate = gate_pool.begin().await?;
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("secret-owner/user/{user_id}"))
        .execute(&mut *gate)
        .await?;

    let reset_state = state.clone();
    let reset = tokio::spawn(async move {
        reset_state
            .services
            .access_control_admin
            .set_local_password_manual(user_id, RESET_PASSWORD)
            .await
    });

    // The replacement must ask for the owner advisory lock before it writes any
    // row: that is what makes the other writer's identity lock below safe.
    let barrier_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut reset_waits_on_advisory = false;
    while tokio::time::Instant::now() < barrier_deadline {
        tokio::task::yield_now().await;
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM pg_stat_activity AS activity \
             WHERE activity.datname = current_database() \
               AND activity.pid <> pg_backend_pid() \
               AND $1 = ANY(pg_blocking_pids(activity.pid)) \
               AND activity.query ILIKE '%pg_advisory_xact_lock%'",
        )
        .bind(gate_pid)
        // Separate autocommit reads avoid a transaction-cached activity snapshot.
        .fetch_one(&state.db_pool)
        .await?;
        if waiting > 0 {
            reset_waits_on_advisory = true;
            break;
        }
    }
    assert!(
        reset_waits_on_advisory,
        "the replacement must take the owner advisory lock before its native rows"
    );

    // The other writer's native lock step. In the wrong order this waits on the
    // replacement's identity row and the pair deadlocks.
    let other_writer_row: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM identity_user WHERE id = $1 FOR UPDATE")
            .bind(user_id)
            .fetch_optional(&mut *gate)
            .await
            .map_err(|error| {
                format!("the other writer must reach the identity row without waiting: {error}")
            })?;
    assert!(other_writer_row.is_some(), "the identity row must exist");
    gate.commit()
        .await
        .map_err(|error| format!("the other writer must commit cleanly: {error}"))?;

    let reset_result = tokio::time::timeout(std::time::Duration::from_secs(30), reset)
        .await
        .map_err(|_| "the replacement must not hang behind the owner advisory lock")??;
    reset_result.map_err(|error| {
        format!("the replacement must not fail with a lock or database error: {error}")
    })?;

    // The replacement is still authoritative and ends the earlier session.
    assert!(
        login_and_get_cookie(&app, &username, RESET_PASSWORD)
            .await
            .is_some(),
        "the reset password must sign in"
    );
    assert!(
        login_and_get_cookie(&app, &username, INITIAL_PASSWORD)
            .await
            .is_none(),
        "the replaced password must stop working"
    );
    let revoked_at: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT revoked_at FROM auth_session WHERE id = $1")
            .bind(pre_reset_session)
            .fetch_one(&state.db_pool)
            .await?;
    assert!(
        revoked_at.is_some(),
        "the replacement must end the session that existed before it"
    );

    let _ = request(
        &app,
        "DELETE",
        &format!("/api/v1/admin/access-control/users/{user_id}"),
        None,
        Some(&admin_cookie),
    )
    .await;
    Ok(())
}
