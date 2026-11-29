//! Account-credential-plane authentication boundary (PIP-637).
//!
//! The account plane — personal API tokens, own credential sets and own
//! password — is reachable only by an interactive browser session. A narrow
//! personal API token is an authenticated principal with a real `user_id`, and
//! RBAC alone would let it mint a broader token, revoke the narrow one, or edit
//! the credential sets and password that protect the account. These tests drive
//! the real HTTP surface with a narrow PAT and prove that every account-plane
//! call is refused before any read or write, while the same calls through the
//! browser cookie still succeed.
//!
//! Requires isolated PostgreSQL and Redis; run with
//! `cargo test -p piping-backend --test integration_security_account_session -- --ignored --test-threads=1`.

mod common;

use axum::Router;
use axum::http::StatusCode;
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, build_test_redis,
    login_and_get_cookie, request_with_auth, unique_suffix,
};
use piping_backend::api::rest::routes::login_throttle::ACCOUNT_ATTEMPT_LIMIT;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const TOKENS_PATH: &str = "/api/v1/user/settings/api-tokens";
const CREDENTIALS_PATH: &str = "/api/v1/user/settings/credentials";
const PASSWORD_PATH: &str = "/api/v1/user/settings/password";
const ME_PATH: &str = "/api/v1/auth/me";

struct AccountUser {
    id: Uuid,
    username: String,
    password: String,
    cookie: String,
}

/// Creates an isolated local user whose password is the shared test password,
/// so a login and a password re-verification both work without touching the
/// admin account.
async fn seed_account_user(
    app: &Router,
    pool: &PgPool,
    label: &str,
) -> Result<AccountUser, Box<dyn std::error::Error + Send + Sync>> {
    let id = Uuid::now_v7();
    let username = format!("pip637-{label}-{}", unique_suffix());
    let email = format!("{username}@test.local");
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) VALUES ($1, $2, $3, 'active', 'local')",
    )
    .bind(id)
    .bind(&username)
    .bind(&email)
    .execute(pool)
    .await?;
    sqlx::query(
        r#"
        INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at)
        SELECT $1, c.password_hash, now()
        FROM auth_user_credential c
        JOIN identity_user u ON u.id = c.user_id
        WHERE u.username = $2
        "#,
    )
    .bind(id)
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    let cookie = login_and_get_cookie(app, &username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("account user login")?;
    Ok(AccountUser {
        id,
        username,
        password: TEST_ADMIN_PASSWORD.to_string(),
        cookie,
    })
}

async fn invalidate_policy_cache() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut redis = build_test_redis().await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    Ok(())
}

/// Grants one `(action, resource_type)` capability to one user.
async fn grant(
    pool: &PgPool,
    user_id: Uuid,
    action: &str,
    resource_type: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    sqlx::query(
        r#"
        INSERT INTO rbac_policy
            (id, name, effect, actions, resource_types, constraints, subjects, resources, enabled)
        VALUES ($1, $2, 'allow', $3, $4, NULL, $5, '["*"]'::jsonb, true)
        "#,
    )
    .bind(Uuid::now_v7())
    .bind(format!("pip637-account-{}", Uuid::now_v7()))
    .bind(json!([action]))
    .bind(json!([resource_type]))
    .bind(json!([format!("user:{user_id}")]))
    .execute(pool)
    .await?;
    invalidate_policy_cache().await
}

/// Issues a narrow `read:inventory` PAT through the browser session and
/// returns its id and raw value.
async fn issue_narrow_pat(
    app: &Router,
    cookie: &str,
) -> Result<(Uuid, String), Box<dyn std::error::Error + Send + Sync>> {
    let body = json!({
        "name": format!("pip637-narrow-{}", unique_suffix()),
        "scopes": [{"action": "read", "resource_type": "inventory", "resource_pattern": "*"}],
    })
    .to_string();
    let (status, response) =
        request_with_auth(app, "POST", TOKENS_PATH, Some(&body), Some(cookie), None).await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "browser session must mint the narrow PAT: {}",
        String::from_utf8_lossy(&response)
    );
    let payload: Value = serde_json::from_slice(&response)?;
    let id = payload["id"]
        .as_str()
        .ok_or("created token has no id")?
        .parse::<Uuid>()?;
    let value = payload["token_value"]
        .as_str()
        .ok_or("created token has no value")?
        .to_string();
    Ok((id, value))
}

fn assert_account_session_required(status: StatusCode, response: &[u8]) {
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a personal API token must be refused: {}",
        String::from_utf8_lossy(response)
    );
    assert!(
        String::from_utf8_lossy(response).contains("ACCOUNT_SESSION_REQUIRED"),
        "the refusal must come from the account-session boundary, not RBAC: {}",
        String::from_utf8_lossy(response)
    );
}

async fn password_hash(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    Ok(
        sqlx::query_scalar("SELECT password_hash FROM auth_user_credential WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(pool)
            .await?,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn narrow_pat_cannot_reach_the_account_credential_plane()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let admin = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin login")?;
    let admin_id: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
        .bind(TEST_ADMIN_USERNAME)
        .fetch_one(&state.db_pool)
        .await?;
    let (token_id, pat) = issue_narrow_pat(&app, &admin).await?;

    // A browser-session credential set gives the PAT a real mutation target.
    let original_name = format!("pip637-session-set-{}", unique_suffix());
    let create_set = json!({
        "protocol": "ssh",
        "name": original_name,
        "params": {"credentials": {"username": "synthetic"}},
        "is_default": false,
    })
    .to_string();
    let (status, response) = request_with_auth(
        &app,
        "POST",
        CREDENTIALS_PATH,
        Some(&create_set),
        Some(&admin),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "browser session must create a credential set: {}",
        String::from_utf8_lossy(&response)
    );
    let created: Value = serde_json::from_slice(&response)?;
    let set_id = created["id"]
        .as_str()
        .ok_or("credential set id")?
        .parse::<Uuid>()?;

    let token_count_before: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM auth_user_api_token WHERE user_id = $1")
            .bind(admin_id)
            .fetch_one(&state.db_pool)
            .await?;
    let (set_name_before, set_default_before): (String, bool) = sqlx::query_as(
        "SELECT name, is_default FROM connections_user_credential_set WHERE id = $1",
    )
    .bind(set_id)
    .fetch_one(&state.db_pool)
    .await?;
    let hash_before = password_hash(&state.db_pool, admin_id).await?;

    // Minting a broader token: the escalation the narrow PAT must never reach.
    let broad = json!({
        "name": format!("pip637-broad-{}", unique_suffix()),
        "scopes": [
            {"action": "update", "resource_type": "inventory", "resource_pattern": "*"},
            {"action": "delete", "resource_type": "inventory", "resource_pattern": "*"},
        ],
    })
    .to_string();
    let (status, response) =
        request_with_auth(&app, "POST", TOKENS_PATH, Some(&broad), None, Some(&pat)).await?;
    assert_account_session_required(status, &response);

    // Listing and revoking through the token.
    let (status, response) =
        request_with_auth(&app, "GET", TOKENS_PATH, None, None, Some(&pat)).await?;
    assert_account_session_required(status, &response);

    let (status, response) = request_with_auth(
        &app,
        "POST",
        &format!("{TOKENS_PATH}/{token_id}/revoke"),
        None,
        None,
        Some(&pat),
    )
    .await?;
    assert_account_session_required(status, &response);

    // Own credential sets: create, update, default switch and delete.
    let (status, response) = request_with_auth(
        &app,
        "POST",
        CREDENTIALS_PATH,
        Some(&create_set),
        None,
        Some(&pat),
    )
    .await?;
    assert_account_session_required(status, &response);

    let update_body = json!({
        "name": format!("pip637-pat-mutated-{}", unique_suffix()),
        "params": {"credentials": {"username": "pat"}},
    })
    .to_string();
    let (status, response) = request_with_auth(
        &app,
        "PUT",
        &format!("{CREDENTIALS_PATH}/{set_id}"),
        Some(&update_body),
        None,
        Some(&pat),
    )
    .await?;
    assert_account_session_required(status, &response);

    let (status, response) = request_with_auth(
        &app,
        "POST",
        &format!("{CREDENTIALS_PATH}/{set_id}/default"),
        None,
        None,
        Some(&pat),
    )
    .await?;
    assert_account_session_required(status, &response);

    let (status, response) = request_with_auth(
        &app,
        "DELETE",
        &format!("{CREDENTIALS_PATH}/{set_id}"),
        None,
        None,
        Some(&pat),
    )
    .await?;
    assert_account_session_required(status, &response);

    // Own password: a correct current password in the body must not matter.
    let password_body = json!({
        "current_password": TEST_ADMIN_PASSWORD,
        "new_password": format!("Pat-Chosen-{}!", unique_suffix()),
    })
    .to_string();
    let (status, response) = request_with_auth(
        &app,
        "PUT",
        PASSWORD_PATH,
        Some(&password_body),
        None,
        Some(&pat),
    )
    .await?;
    assert_account_session_required(status, &response);

    // No denied call may have changed state.
    let token_count_after: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM auth_user_api_token WHERE user_id = $1")
            .bind(admin_id)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(
        token_count_after, token_count_before,
        "a refused token mint must not create a token row"
    );
    let token_status: String =
        sqlx::query_scalar("SELECT status FROM auth_user_api_token WHERE id = $1")
            .bind(token_id)
            .fetch_one(&state.db_pool)
            .await?;
    assert_eq!(token_status, "active", "a refused revoke must not revoke");
    let (set_name_after, set_default_after): (String, bool) = sqlx::query_as(
        "SELECT name, is_default FROM connections_user_credential_set WHERE id = $1",
    )
    .bind(set_id)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(
        set_name_after, set_name_before,
        "a refused credential-set update must not change the row"
    );
    assert_eq!(
        set_default_after, set_default_before,
        "a refused default switch must not change the row"
    );
    assert_eq!(
        password_hash(&state.db_pool, admin_id).await?,
        hash_before,
        "the password credential must be unchanged"
    );

    // The browser session remains a full positive path.
    let (status, response) =
        request_with_auth(&app, "GET", TOKENS_PATH, None, Some(&admin), None).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "browser session must list tokens: {}",
        String::from_utf8_lossy(&response)
    );
    let (status, response) = request_with_auth(
        &app,
        "POST",
        &format!("{TOKENS_PATH}/{token_id}/revoke"),
        None,
        Some(&admin),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "browser session must revoke a token: {}",
        String::from_utf8_lossy(&response)
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn pat_cannot_change_own_password_but_browser_session_can()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let user = seed_account_user(&app, &state.db_pool, "password").await?;
    grant(&state.db_pool, user.id, "READ", "INVENTORY").await?;
    let (_token_id, pat) = issue_narrow_pat(&app, &user.cookie).await?;
    let hash_before = password_hash(&state.db_pool, user.id).await?;

    let pat_body = json!({
        "current_password": user.password,
        "new_password": format!("Pat-Chosen-{}!", unique_suffix()),
    })
    .to_string();
    let (status, response) = request_with_auth(
        &app,
        "PUT",
        PASSWORD_PATH,
        Some(&pat_body),
        None,
        Some(&pat),
    )
    .await?;
    assert_account_session_required(status, &response);
    assert_eq!(
        password_hash(&state.db_pool, user.id).await?,
        hash_before,
        "a refused PAT change must not touch the credential"
    );
    assert!(
        login_and_get_cookie(&app, &user.username, &user.password)
            .await
            .is_some(),
        "the original password must still open a session"
    );

    // A second device session proves the successful change ends every session,
    // including the one that made the request.
    let other_cookie = login_and_get_cookie(&app, &user.username, &user.password)
        .await
        .ok_or("second account login")?;
    let new_password = format!("Changed-{}!", unique_suffix());
    let cookie_body = json!({
        "current_password": user.password,
        "new_password": new_password,
    })
    .to_string();
    let (status, response) = request_with_auth(
        &app,
        "PUT",
        PASSWORD_PATH,
        Some(&cookie_body),
        Some(&user.cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "browser session must change the password: {}",
        String::from_utf8_lossy(&response)
    );

    for (label, cookie) in [("changing", &user.cookie), ("other", &other_cookie)] {
        let (status, _) = request_with_auth(&app, "GET", ME_PATH, None, Some(cookie), None).await?;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "the {label} session must not survive the password change"
        );
    }
    assert!(
        login_and_get_cookie(&app, &user.username, &new_password)
            .await
            .is_some(),
        "the new password must open a fresh session"
    );
    assert!(
        login_and_get_cookie(&app, &user.username, &user.password)
            .await
            .is_none(),
        "the old password must stop working"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn repeated_wrong_current_password_is_bounded()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let user = seed_account_user(&app, &state.db_pool, "throttle").await?;
    let hash_before = password_hash(&state.db_pool, user.id).await?;

    let wrong_body = json!({
        "current_password": format!("Wrong-{}!", unique_suffix()),
        "new_password": format!("Chosen-{}!", unique_suffix()),
    })
    .to_string();

    // The account bucket admits ten failures inside its window.
    for attempt in 1..=ACCOUNT_ATTEMPT_LIMIT {
        let (status, response) = request_with_auth(
            &app,
            "PUT",
            PASSWORD_PATH,
            Some(&wrong_body),
            Some(&user.cookie),
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "attempt {attempt} must be a refused verification: {}",
            String::from_utf8_lossy(&response)
        );
    }

    let (status, response) = request_with_auth(
        &app,
        "PUT",
        PASSWORD_PATH,
        Some(&wrong_body),
        Some(&user.cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "the next guess must be bounded: {}",
        String::from_utf8_lossy(&response)
    );

    // Even a correct current password is refused while the bucket is exhausted:
    // the bound runs before verification, not after it.
    let correct_body = json!({
        "current_password": user.password,
        "new_password": format!("Chosen-{}!", unique_suffix()),
    })
    .to_string();
    let (status, response) = request_with_auth(
        &app,
        "PUT",
        PASSWORD_PATH,
        Some(&correct_body),
        Some(&user.cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "the bound must apply before the password check: {}",
        String::from_utf8_lossy(&response)
    );
    assert_eq!(
        password_hash(&state.db_pool, user.id).await?,
        hash_before,
        "no bounded attempt may change the credential"
    );
    Ok(())
}
