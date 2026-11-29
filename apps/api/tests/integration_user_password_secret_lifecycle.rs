//! Integration tests for user local password secret lifecycle.
//!
//! Requires PostgreSQL and Redis (e.g. `make run-up`). Run with:
//! `cargo test --test integration_user_password_secret_lifecycle -- --ignored`

mod common;

use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, login_and_get_cookie,
};
use piping_inventory_domain::secrets::application::SecretStore;
use piping_inventory_domain::secrets::application::{
    ApplySecretFieldIntentInput, SecretFieldIntent, SecretFieldIntentService,
};
use piping_inventory_domain::secrets::infrastructure::DbSecretStore;
use piping_inventory_domain::secrets::infrastructure::SqlxSecretRepository;
use sqlx::Row;
use std::sync::Arc;
use uuid::Uuid;

const USER_PASSWORD_SECRET_CONSUMER_TYPE: &str = "user_auth_password";
const USER_PASSWORD_SECRET_FIELD_KEY: &str = "local_password";

async fn load_user_password_secret_id(
    db: &sqlx::PgPool,
    user_id: Uuid,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let row = sqlx::query(
        r#"
        SELECT secret_id, owner_scope_type, owner_scope_id
        FROM secret_usage_binding
        WHERE consumer_type = $1
          AND consumer_id = $2
          AND field_key = $3
        "#,
    )
    .bind(USER_PASSWORD_SECRET_CONSUMER_TYPE)
    .bind(user_id)
    .bind(USER_PASSWORD_SECRET_FIELD_KEY)
    .fetch_one(db)
    .await
    .map_err(|e| format!("secret_usage_binding row: {e}"))?;

    let owner_scope_type: String = row
        .try_get("owner_scope_type")
        .map_err(|e| format!("owner_scope_type: {e}"))?;
    let owner_scope_id: Uuid = row
        .try_get("owner_scope_id")
        .map_err(|e| format!("owner_scope_id: {e}"))?;
    assert_eq!(owner_scope_type, "user");
    assert_eq!(owner_scope_id, user_id);

    Ok(row
        .try_get("secret_id")
        .map_err(|e| format!("secret_id: {e}"))?)
}

async fn load_secret_value(
    db: &sqlx::PgPool,
    secret_id: Uuid,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let store = DbSecretStore::new(db.clone());
    Ok(store
        .get_secret(secret_id)
        .await
        .map_err(|e| format!("secret store get_secret: {e}"))?)
}

/// Digest of the stored ciphertext, so a rolled-back rotation is visible even
/// when the plaintext happens to be equal.
async fn mirror_ciphertext(
    db: &sqlx::PgPool,
    secret_id: Uuid,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    Ok(sqlx::query_scalar(
        "SELECT md5(encrypted_value::text) FROM secrets_store WHERE secret_id = $1",
    )
    .bind(secret_id)
    .fetch_one(db)
    .await?)
}

#[tokio::test]
#[ignore] // Requires PostgreSQL + Redis; run with: cargo test --test integration_user_password_secret_lifecycle -- --ignored
async fn manual_and_generated_password_rotation_writes_through_secret_engine_and_auth_works()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await.expect("app state");
    let db_pool = state.db_pool.clone();
    let app = piping_backend::app::build_router(state);

    let admin_cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .expect("admin login");

    let suffix = common::unique_suffix();
    let username = format!("user-pass-lifecycle-{}", suffix);
    let initial_password = "Abcd1234";

    let create_body = serde_json::json!({
        "username": username,
        "email": format!("{}@test.local", username),
        "status": "active",
        "auth_source": "local",
        "credential": {
            "mode": "manual",
            "password": initial_password
        }
    })
    .to_string();
    let (status, body) = common::request(
        &app,
        "POST",
        "/api/v1/admin/access-control/users",
        Some(&create_body),
        Some(&admin_cookie),
    )
    .await
    .expect("create user");
    assert_eq!(status, axum::http::StatusCode::OK);

    let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
    let user_id: Uuid = json
        .get("id")
        .and_then(|value| value.as_str())
        .and_then(|raw| Uuid::parse_str(raw).ok())
        .expect("user id");

    // Manual password should be stored via secret engine binding.
    let secret_id = load_user_password_secret_id(&db_pool, user_id).await?;
    let stored = load_secret_value(&db_pool, secret_id).await?;
    assert_eq!(stored, initial_password);

    let user_cookie = login_and_get_cookie(&app, &username, initial_password).await;
    assert!(user_cookie.is_some(), "manual password login must succeed");

    // Rotate password via generated mode and ensure secret store matches returned value.
    let rotate_body = serde_json::json!({
        "mode": "generate"
    })
    .to_string();
    let (status, body) = common::request(
        &app,
        "PUT",
        &format!("/api/v1/admin/access-control/users/{}/password", user_id),
        Some(&rotate_body),
        Some(&admin_cookie),
    )
    .await
    .expect("rotate password");
    assert_eq!(status, axum::http::StatusCode::OK);

    let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
    let generated_password = json
        .get("generated_password")
        .and_then(|value| value.as_str())
        .expect("generated_password");

    // Secret id should remain stable; value should update.
    let secret_id_after = load_user_password_secret_id(&db_pool, user_id).await?;
    assert_eq!(secret_id_after, secret_id);
    let rotated = load_secret_value(&db_pool, secret_id_after).await?;
    assert_eq!(rotated, generated_password);

    let old_cookie = login_and_get_cookie(&app, &username, initial_password).await;
    assert!(
        old_cookie.is_none(),
        "old password should no longer authenticate after rotation"
    );
    let new_cookie = login_and_get_cookie(&app, &username, generated_password).await;
    assert!(
        new_cookie.is_some(),
        "generated rotated password login must succeed"
    );

    // User deletion cascades native personal records/credential sets. Capture
    // and retire their fields in the same transaction, not after FK deletion.
    let set_id = Uuid::now_v7();
    let record_id = Uuid::now_v7();
    sqlx::query("INSERT INTO connections_user_credential_set (id, user_id, protocol, name) VALUES ($1, $2, 'ssh', 'synthetic-owned-set')")
        .bind(set_id).bind(user_id).execute(&db_pool).await?;
    sqlx::query("INSERT INTO connconf_record (id, owner_user_id, protocol, name) VALUES ($1, $2, 'ssh', 'synthetic-owned-record')")
        .bind(record_id).bind(user_id).execute(&db_pool).await?;
    let fields =
        SecretFieldIntentService::new(Arc::new(SqlxSecretRepository::new(db_pool.clone())));
    let mut child_secrets = Vec::new();
    for (consumer_type, consumer_id, field_key) in [
        ("user_connection_credential_set", set_id, "ssh_password"),
        (
            "connection_config:record",
            record_id,
            "credentials.password",
        ),
    ] {
        let field = fields
            .apply_intent(ApplySecretFieldIntentInput {
                consumer_type: consumer_type.into(),
                consumer_id,
                field_key: field_key.into(),
                owner_scope_type: "user".into(),
                owner_scope_id: user_id,
                intent: SecretFieldIntent::Set,
                value: Some("synthetic-child-value".into()),
                secret_id: None,
            })
            .await?;
        child_secrets.push(field.secret_id.expect("owned child secret"));
    }

    let (status, _) = common::request(
        &app,
        "DELETE",
        &format!("/api/v1/admin/access-control/users/{}", user_id),
        None,
        Some(&admin_cookie),
    )
    .await
    .expect("delete user");
    assert_eq!(status, axum::http::StatusCode::OK);
    for (table, id) in [
        ("connections_user_credential_set", set_id),
        ("connconf_record", record_id),
    ] {
        let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT count(*) FROM ");
        query.push(table).push(" WHERE id = $1");
        let remaining: i64 = query
            .build_query_scalar()
            .bind(id)
            .fetch_one(&db_pool)
            .await?;
        assert_eq!(remaining, 0, "owned child resource remains in {table}");
    }
    child_secrets.push(secret_id);
    for secret_id in child_secrets {
        for table in [
            "secrets_variable",
            "secrets_store",
            "secrets_binding",
            "secret_usage_binding",
        ] {
            let column = if table == "secrets_variable" {
                "id"
            } else {
                "secret_id"
            };
            let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT count(*) FROM ");
            query.push(table).push(" WHERE ").push(column).push(" = $1");
            let remaining: i64 = query
                .build_query_scalar()
                .bind(secret_id)
                .fetch_one(&db_pool)
                .await?;
            assert_eq!(remaining, 0, "deleted user's password remains in {table}");
        }
    }
    Ok(())
}

/// A self-service change carries the receipt of the credential that just
/// verified. An administrative reset that commits after that check wins: the
/// change must be refused, and because the hash, the session revocation and the
/// secret mirror are one transaction, the mirror must still hold the reset
/// password.
#[tokio::test]
#[ignore] // Requires PostgreSQL + Redis
async fn self_service_change_after_a_committed_reset_rotates_nothing()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await.expect("app state");
    let db_pool = state.db_pool.clone();
    let app = piping_backend::app::build_router(state.clone());

    let admin_cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .expect("admin login");

    let username = format!("user-pass-fenced-{}", common::unique_suffix());
    let initial_password = "Fenced-Initial-1!";
    let create_body = serde_json::json!({
        "username": username,
        "email": format!("{}@test.local", username),
        "status": "active",
        "auth_source": "local",
        "credential": {
            "mode": "manual",
            "password": initial_password
        }
    })
    .to_string();
    let (status, body) = common::request(
        &app,
        "POST",
        "/api/v1/admin/access-control/users",
        Some(&create_body),
        Some(&admin_cookie),
    )
    .await
    .expect("create user");
    assert_eq!(status, axum::http::StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
    let user_id: Uuid = json
        .get("id")
        .and_then(|value| value.as_str())
        .and_then(|raw| Uuid::parse_str(raw).ok())
        .expect("user id");

    // The user proves the current password...
    let proof = state
        .services
        .auth
        .verify_local_password_for_user(user_id, initial_password)
        .await
        .expect("current password verifies");

    // ...then an administrative reset commits before the change is applied.
    let reset_password = "Fenced-Reset-2!";
    state
        .services
        .access_control_admin
        .set_local_password_manual(user_id, reset_password)
        .await
        .expect("administrative reset");

    // The mirror as the committed reset left it: one secret, one binding, one
    // ciphertext. The refused change rotates all three inside its transaction
    // before the credential write is refused, so all three must roll back.
    let secret_id_before = load_user_password_secret_id(&db_pool, user_id).await?;
    let ciphertext_before = mirror_ciphertext(&db_pool, secret_id_before).await?;
    let secrets_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM secrets_variable")
        .fetch_one(&db_pool)
        .await?;
    assert!(
        login_and_get_cookie(&app, &username, reset_password)
            .await
            .is_some(),
        "the reset password must sign in"
    );
    let live_session: Uuid = sqlx::query_scalar(
        "SELECT id FROM auth_session WHERE user_id = $1 AND revoked_at IS NULL ORDER BY created_at DESC LIMIT 1",
    )
    .bind(user_id)
    .fetch_one(&db_pool)
    .await?;

    let attempted = state
        .services
        .access_control_admin
        .change_own_password(user_id, "Attacker-Chosen-3!", &proof)
        .await;
    assert!(
        attempted.is_err(),
        "a superseded current-password proof must not overwrite the reset"
    );

    let revoked_at: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT revoked_at FROM auth_session WHERE id = $1")
            .bind(live_session)
            .fetch_one(&db_pool)
            .await?;
    assert!(
        revoked_at.is_none(),
        "the refused change must not revoke a session the reset admitted"
    );
    assert_eq!(
        load_user_password_secret_id(&db_pool, user_id).await?,
        secret_id_before,
        "the refused change must not re-point the mirror binding"
    );
    assert_eq!(
        mirror_ciphertext(&db_pool, secret_id_before).await?,
        ciphertext_before,
        "the refused change must roll back the mirror ciphertext it wrote"
    );
    let secrets_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM secrets_variable")
        .fetch_one(&db_pool)
        .await?;
    assert_eq!(
        secrets_after, secrets_before,
        "the refused change must not leave an orphan secret"
    );

    assert!(
        login_and_get_cookie(&app, &username, reset_password)
            .await
            .is_some(),
        "the reset password must still sign in"
    );
    assert!(
        login_and_get_cookie(&app, &username, initial_password)
            .await
            .is_none(),
        "the replaced password must not come back"
    );
    assert!(
        login_and_get_cookie(&app, &username, "Attacker-Chosen-3!")
            .await
            .is_none(),
        "the refused change must not install its password"
    );

    let secret_id = load_user_password_secret_id(&db_pool, user_id).await?;
    assert_eq!(
        load_secret_value(&db_pool, secret_id).await?,
        reset_password,
        "a refused change must not rotate the password secret mirror"
    );

    let _ = common::request(
        &app,
        "DELETE",
        &format!("/api/v1/admin/access-control/users/{}", user_id),
        None,
        Some(&admin_cookie),
    )
    .await;
    Ok(())
}

/// The mirror is applied first inside the password-change transaction, so a
/// refusal from the mirror — here a synthetic usage row whose persisted owner no
/// longer matches the account — arrives before the hash and the session
/// revocation are written. The change must fail and leave the hash, the
/// sessions and the mirror untouched, with no orphan secret.
#[tokio::test]
#[ignore] // Requires PostgreSQL + Redis
async fn a_refused_secret_mirror_write_leaves_hash_sessions_and_mirror_untouched()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await.expect("app state");
    let db_pool = state.db_pool.clone();
    let app = piping_backend::app::build_router(state.clone());

    let admin_cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .expect("admin login");
    let admin_user_id: Uuid =
        sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
            .bind(TEST_ADMIN_USERNAME)
            .fetch_one(&db_pool)
            .await?;

    let username = format!("user-pass-rollback-{}", common::unique_suffix());
    let initial_password = "Rollback-Initial-1!";
    let attempted_password = "Rollback-Attempted-2!";
    let create_body = serde_json::json!({
        "username": username,
        "email": format!("{}@test.local", username),
        "status": "active",
        "auth_source": "local",
        "credential": {
            "mode": "manual",
            "password": initial_password
        }
    })
    .to_string();
    let (status, body) = common::request(
        &app,
        "POST",
        "/api/v1/admin/access-control/users",
        Some(&create_body),
        Some(&admin_cookie),
    )
    .await
    .expect("create user");
    assert_eq!(status, axum::http::StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
    let user_id: Uuid = json
        .get("id")
        .and_then(|value| value.as_str())
        .and_then(|raw| Uuid::parse_str(raw).ok())
        .expect("user id");

    let user_cookie = login_and_get_cookie(&app, &username, initial_password).await;
    assert!(user_cookie.is_some(), "the seeded password must sign in");
    let session_id: Uuid =
        sqlx::query_scalar("SELECT id FROM auth_session WHERE user_id = $1 AND revoked_at IS NULL")
            .bind(user_id)
            .fetch_one(&db_pool)
            .await?;

    let secret_id = load_user_password_secret_id(&db_pool, user_id).await?;
    assert_eq!(
        load_secret_value(&db_pool, secret_id).await?,
        initial_password
    );
    let secrets_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM secrets_variable")
        .fetch_one(&db_pool)
        .await?;

    // Synthetic fixture state: the persisted field usage claims a different
    // owner, so the mirror write is refused before the credential write runs.
    sqlx::query(
        r#"
        UPDATE secret_usage_binding
        SET owner_scope_id = $2
        WHERE consumer_type = 'user_auth_password'
          AND consumer_id = $1
          AND field_key = 'local_password'
        "#,
    )
    .bind(user_id)
    .bind(admin_user_id)
    .execute(&db_pool)
    .await?;

    let reset = state
        .services
        .access_control_admin
        .set_local_password_manual(user_id, attempted_password)
        .await;
    assert!(
        reset.is_err(),
        "a mirror write failure must fail the password change"
    );

    // Hash, revocation and mirror all stayed as they were.
    let persisted_secret: Uuid = sqlx::query_scalar(
        r#"
        SELECT secret_id
        FROM secret_usage_binding
        WHERE consumer_type = 'user_auth_password'
          AND consumer_id = $1
          AND field_key = 'local_password'
        "#,
    )
    .bind(user_id)
    .fetch_one(&db_pool)
    .await?;
    assert_eq!(
        persisted_secret, secret_id,
        "the failed change must not re-point the mirror"
    );
    assert_eq!(
        load_secret_value(&db_pool, secret_id).await?,
        initial_password,
        "the failed change must not rotate the mirror value"
    );
    let secrets_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM secrets_variable")
        .fetch_one(&db_pool)
        .await?;
    assert_eq!(
        secrets_after, secrets_before,
        "the failed change must not leave an orphan secret"
    );

    let revoked_at: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT revoked_at FROM auth_session WHERE id = $1")
            .bind(session_id)
            .fetch_one(&db_pool)
            .await?;
    assert!(
        revoked_at.is_none(),
        "the failed change must not revoke the account's sessions"
    );

    assert!(
        login_and_get_cookie(&app, &username, initial_password)
            .await
            .is_some(),
        "the original password must still work after the rolled-back change"
    );
    assert!(
        login_and_get_cookie(&app, &username, attempted_password)
            .await
            .is_none(),
        "the rolled-back password must never become valid"
    );

    // Restore the synthetic owner so user deletion retires the mirror normally.
    sqlx::query(
        r#"
        UPDATE secret_usage_binding
        SET owner_scope_id = $1
        WHERE consumer_type = 'user_auth_password'
          AND consumer_id = $1
          AND field_key = 'local_password'
        "#,
    )
    .bind(user_id)
    .execute(&db_pool)
    .await?;
    let _ = common::request(
        &app,
        "DELETE",
        &format!("/api/v1/admin/access-control/users/{}", user_id),
        None,
        Some(&admin_cookie),
    )
    .await;
    Ok(())
}
