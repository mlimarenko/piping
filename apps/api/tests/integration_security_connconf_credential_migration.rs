//! PIP-637: the startup migration moves saved `connconf_record` credential
//! literals into the encrypted field-secret store before the listener binds.
//!
//! `AppState::build` calls `AppState::migrate_record_credentials`, which drives
//! the same application-layer owner the record routes write through. These tests
//! call that entrypoint directly against an isolated PostgreSQL database, so the
//! behaviour under test is the startup path itself, not a test-only migration:
//!
//! * a record saved with a plaintext credential ends up with a bound reference,
//!   and the value survives byte for byte — including surrounding spaces and a
//!   PEM-shaped key that ends in a newline — through the authorized reveal;
//! * neither the record row nor any response keeps the literal;
//! * a second pass writes nothing: no new secret, no rotation, no `updated_at`
//!   change;
//! * a record the migration cannot complete rolls back as a whole and fails the
//!   pass, while an earlier record of the same pass stays migrated and a later
//!   one stays untouched.
//!
//! Requires isolated PostgreSQL and Redis; run with
//! `cargo test -p piping-backend --test integration_security_connconf_credential_migration -- --ignored`.

mod common;

#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::http::StatusCode;
use common::{request, unique_suffix};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type TestResult<T = ()> = Result<T, BoxError>;

const RECORDS: &str = "/api/v1/connection-config/records";

/// A password with meaningful leading and trailing spaces.
const SPACED_PASSWORD: &str = "  pip637-spaced-canary  ";

/// PEM-shaped key material whose final newline is part of the value.
const PEM_PRIVATE_KEY: &str =
    "-----BEGIN OPENSSH PRIVATE KEY-----\npip637-pem-canary\n-----END OPENSSH PRIVATE KEY-----\n";

async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    cookie: &str,
) -> TestResult<(StatusCode, Value)> {
    let (status, bytes) = request(app, method, path, None, Some(cookie)).await?;
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, body))
}

/// A record written before the credential projection existed: the parameter tree
/// still holds the credential value itself.
async fn insert_legacy_record(pool: &PgPool, name: &str, params: Value) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO connconf_record (id, name, description, protocol, base_record_id, enabled, params) \
         VALUES ($1, $2, 'saved before the credential projection', 'ssh', NULL, true, $3)",
    )
    .bind(id)
    .bind(name)
    .bind(params)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn stored_params(pool: &PgPool, record_id: Uuid) -> TestResult<Value> {
    let text: String = sqlx::query_scalar("SELECT params::text FROM connconf_record WHERE id = $1")
        .bind(record_id)
        .fetch_one(pool)
        .await?;
    Ok(serde_json::from_str(&text)?)
}

async fn stored_params_text(pool: &PgPool, record_id: Uuid) -> TestResult<String> {
    Ok(
        sqlx::query_scalar("SELECT params::text FROM connconf_record WHERE id = $1")
            .bind(record_id)
            .fetch_one(pool)
            .await?,
    )
}

async fn updated_at(pool: &PgPool, record_id: Uuid) -> TestResult<String> {
    Ok(
        sqlx::query_scalar("SELECT updated_at::text FROM connconf_record WHERE id = $1")
            .bind(record_id)
            .fetch_one(pool)
            .await?,
    )
}

async fn bindings(pool: &PgPool, record_id: Uuid) -> TestResult<Vec<(String, Uuid)>> {
    Ok(sqlx::query_as::<_, (String, Uuid)>(
        "SELECT field_key, secret_id FROM secret_usage_binding \
         WHERE consumer_type = 'connection_config:record' AND consumer_id = $1 \
         ORDER BY field_key",
    )
    .bind(record_id)
    .fetch_all(pool)
    .await?)
}

async fn usage_binding_ids(pool: &PgPool, record_id: Uuid) -> TestResult<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM secret_usage_binding \
         WHERE consumer_type = 'connection_config:record' AND consumer_id = $1 \
         ORDER BY field_key",
    )
    .bind(record_id)
    .fetch_all(pool)
    .await?)
}

/// `secrets_variable` rows the field-intent service created for this record.
async fn field_secret_ids(pool: &PgPool, record_id: Uuid) -> TestResult<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM secrets_variable WHERE key LIKE '%' || $1::text || '%' ORDER BY id",
    )
    .bind(record_id)
    .fetch_all(pool)
    .await?)
}

async fn ciphertext(pool: &PgPool, secret_id: Uuid) -> TestResult<String> {
    Ok(
        sqlx::query_scalar("SELECT encrypted_value FROM secrets_store WHERE secret_id = $1")
            .bind(secret_id)
            .fetch_one(pool)
            .await?,
    )
}

fn revealed_value(reveal: &Value, path: &str) -> Option<String> {
    reveal
        .get("fields")
        .and_then(Value::as_array)?
        .iter()
        .find(|field| field.get("path").and_then(Value::as_str) == Some(path))
        .and_then(|field| field.get("value"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// The startup pass moves a saved literal into encrypted storage, keeps its bytes
/// exactly, leaves no literal behind, and writes nothing on a second pass.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn startup_migration_encrypts_saved_literals_without_changing_their_bytes() -> TestResult {
    let harness = isolated_app::harness("pip637_migrate", 9).await?;
    let pool = harness.state.db_pool.clone();
    let app = harness.app.clone();
    let admin = harness.cookie.clone();

    let record_id = insert_legacy_record(
        &pool,
        &format!("pip637-migrate-{}", unique_suffix()),
        json!({
            "host": "legacy.example",
            "port": 2222,
            "credentials": {
                "username": "ops",
                "password": SPACED_PASSWORD,
                "private_key": PEM_PRIVATE_KEY,
            },
        }),
    )
    .await?;

    // The fixture really is pre-migration: literals at rest, no binding at all.
    assert!(bindings(&pool, record_id).await?.is_empty());
    assert!(field_secret_ids(&pool, record_id).await?.is_empty());
    let before = stored_params_text(&pool, record_id).await?;
    assert!(before.contains("pip637-spaced-canary"));
    assert!(before.contains("pip637-pem-canary"));

    let migration = harness.state.migrate_record_credentials().await?;
    assert!(
        migration.records_migrated >= 1,
        "the pass must migrate the legacy record: {migration:?}"
    );
    assert_eq!(
        migration.fields_migrated, 2,
        "both credential leaves migrate: {migration:?}"
    );

    // Only references remain in the parameter tree, and they are the bindings.
    let params = stored_params(&pool, record_id).await?;
    let bound = bindings(&pool, record_id).await?;
    assert_eq!(
        bound
            .iter()
            .map(|(key, _)| key.as_str())
            .collect::<Vec<_>>(),
        vec!["credentials.password", "credentials.private_key"]
    );
    for (field_key, secret_id) in &bound {
        let leaf = params
            .pointer(&format!("/{}", field_key.replace('.', "/")))
            .and_then(Value::as_str);
        assert_eq!(
            leaf,
            Some(secret_id.to_string().as_str()),
            "params.{field_key} must reference its binding"
        );
        let encrypted = ciphertext(&pool, *secret_id).await?;
        assert!(!encrypted.contains("canary"));
    }
    let after = stored_params_text(&pool, record_id).await?;
    assert!(!after.contains("pip637-spaced-canary"));
    assert!(!after.contains("pip637-pem-canary"));
    assert!(!after.contains("BEGIN OPENSSH"));

    // Non-credential parameters and record metadata survive the pass.
    assert_eq!(params.pointer("/host"), Some(&json!("legacy.example")));
    assert_eq!(params.pointer("/port"), Some(&json!(2222)));
    assert_eq!(params.pointer("/credentials/username"), Some(&json!("ops")));
    let (name, description, enabled, owner_user_id): (String, String, bool, Option<Uuid>) =
        sqlx::query_as(
            "SELECT name, description, enabled, owner_user_id FROM connconf_record WHERE id = $1",
        )
        .bind(record_id)
        .fetch_one(&pool)
        .await?;
    assert!(name.starts_with("pip637-migrate-"));
    assert_eq!(description, "saved before the credential projection");
    assert!(enabled);
    assert_eq!(owner_user_id, None, "a shared record stays shared");

    // The saved value still resolves for a principal with secret authority, byte
    // for byte: surrounding spaces and the key's trailing newline included.
    let (status, record) = call(&app, "GET", &format!("{RECORDS}/{record_id}"), &admin).await?;
    assert_eq!(status, StatusCode::OK, "read record: {record}");
    assert!(!record.to_string().contains("pip637-spaced-canary"));
    assert!(!record.to_string().contains("pip637-pem-canary"));
    assert_eq!(
        record
            .pointer("/params/credentials/password")
            .and_then(Value::as_str),
        bound
            .iter()
            .find(|(key, _)| key == "credentials.password")
            .map(|(_, secret_id)| secret_id.to_string())
            .as_deref()
    );

    let (status, reveal) = call(
        &app,
        "GET",
        &format!("{RECORDS}/{record_id}/credentials"),
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "authorized reveal: {reveal}");
    assert_eq!(
        revealed_value(&reveal, "credentials.password"),
        Some(SPACED_PASSWORD.to_string())
    );
    assert_eq!(
        revealed_value(&reveal, "credentials.private_key"),
        Some(PEM_PRIVATE_KEY.to_string())
    );

    // A second pass is a no-op: no secret, no rotation, no touched row.
    let secret_ids = field_secret_ids(&pool, record_id).await?;
    let usage_ids = usage_binding_ids(&pool, record_id).await?;
    let stamp = updated_at(&pool, record_id).await?;
    let repeat = harness.state.migrate_record_credentials().await?;
    assert_eq!(repeat.records_migrated, 0, "second pass: {repeat:?}");
    assert_eq!(repeat.fields_migrated, 0, "second pass: {repeat:?}");
    assert_eq!(field_secret_ids(&pool, record_id).await?, secret_ids);
    assert_eq!(usage_binding_ids(&pool, record_id).await?, usage_ids);
    assert_eq!(updated_at(&pool, record_id).await?, stamp);

    isolated_app::shutdown(harness).await
}

/// A record the pass cannot migrate rolls back as a whole; the pass fails, an
/// earlier record stays migrated and a later record stays untouched.
///
/// The failure is injected with the state the intent service refuses: a usage
/// binding for one of the record's fields owned by a different scope, so the
/// first field of the same record has already been applied when the second is
/// refused.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn a_record_that_cannot_migrate_rolls_back_and_stops_the_pass() -> TestResult {
    let harness = isolated_app::harness("pip637_migrate_fail", 10).await?;
    let pool = harness.state.db_pool.clone();
    let admin_user_id: Uuid =
        sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
            .bind(common::TEST_ADMIN_USERNAME)
            .fetch_one(&pool)
            .await?;

    let suffix = unique_suffix();
    let clean = insert_legacy_record(
        &pool,
        &format!("pip637-migrate-a-clean-{suffix}"),
        json!({"credentials": {"username": "ops", "password": "  clean-canary  "}}),
    )
    .await?;
    let failing = insert_legacy_record(
        &pool,
        &format!("pip637-migrate-b-failing-{suffix}"),
        json!({"credentials": {
            "username": "ops",
            "password": "first-field-canary",
            "private_key": "second-field-canary",
        }}),
    )
    .await?;
    let untouched = insert_legacy_record(
        &pool,
        &format!("pip637-migrate-c-after-{suffix}"),
        json!({"credentials": {"username": "ops", "password": "after-canary"}}),
    )
    .await?;

    // Injected obstruction on the record's second credential field: an existing
    // usage binding for that field under a foreign owner scope.
    let foreign_secret_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO secrets_variable (id, key, kind, retire_with_field_usage) \
         VALUES ($1, $2, 'field', false)",
    )
    .bind(foreign_secret_id)
    .bind(format!("secret-field/{foreign_secret_id}/injected"))
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO secret_usage_binding \
             (id, consumer_type, consumer_id, field_key, owner_scope_type, owner_scope_id, secret_id) \
         VALUES ($1, 'connection_config:record', $2, 'credentials.private_key', 'user', $3, $4)",
    )
    .bind(Uuid::now_v7())
    .bind(failing)
    .bind(admin_user_id)
    .bind(foreign_secret_id)
    .execute(&pool)
    .await?;
    let failing_before = stored_params_text(&pool, failing).await?;
    let untouched_before = stored_params_text(&pool, untouched).await?;

    let error = harness
        .state
        .migrate_record_credentials()
        .await
        .expect_err("a record that cannot migrate must fail the startup pass");
    assert!(
        error.to_string().contains(&failing.to_string()),
        "the failure names the record that could not migrate: {error}"
    );

    // The earlier record of the same pass is committed and safe.
    let clean_params = stored_params(&pool, clean).await?;
    let clean_binding = bindings(&pool, clean).await?;
    assert_eq!(clean_binding.len(), 1, "clean record is migrated");
    assert_eq!(clean_binding[0].0, "credentials.password");
    assert_eq!(
        clean_params
            .pointer("/credentials/password")
            .and_then(Value::as_str),
        Some(clean_binding[0].1.to_string().as_str())
    );
    assert_eq!(field_secret_ids(&pool, clean).await?.len(), 1);

    // The failing record kept its tree untouched and wrote no secret of its own.
    assert_eq!(stored_params_text(&pool, failing).await?, failing_before);
    assert!(
        field_secret_ids(&pool, failing).await?.is_empty(),
        "the partially applied field must roll back with the record"
    );
    let failing_bindings = bindings(&pool, failing).await?;
    assert_eq!(
        failing_bindings,
        vec![("credentials.private_key".to_string(), foreign_secret_id)],
        "the obstructing binding is neither replaced nor deleted"
    );
    assert!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM secrets_store WHERE secret_id = $1")
            .bind(foreign_secret_id)
            .fetch_one(&pool)
            .await?
            == 0,
        "the migration writes no value for the obstructed binding"
    );

    // A record after the failure was never reached.
    assert_eq!(
        stored_params_text(&pool, untouched).await?,
        untouched_before
    );
    assert!(bindings(&pool, untouched).await?.is_empty());
    assert!(field_secret_ids(&pool, untouched).await?.is_empty());

    isolated_app::shutdown(harness).await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn startup_migration_completes_with_a_single_database_connection() -> TestResult {
    let harness = isolated_app::harness("pip637_connconf_single_pool", 10).await?;
    let id = insert_legacy_record(
        &harness.state.db_pool,
        &format!("single-pool-{}", unique_suffix()),
        json!({"credentials": {"username": "operator", "password": SPACED_PASSWORD}}),
    )
    .await?;
    let single = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(2))
        .connect(&harness.state.settings.database.url)
        .await?;
    let rebuilt = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        piping_backend::app::AppState::build(
            harness.state.settings.clone(),
            single.clone(),
            harness.state.redis.clone(),
        ),
    )
    .await??;
    assert!(
        !stored_params_text(&single, id)
            .await?
            .contains(SPACED_PASSWORD),
        "startup must migrate without borrowing a second pooled connection"
    );
    assert_eq!(bindings(&single, id).await?.len(), 1);
    assert_eq!(
        rebuilt.migrate_record_credentials().await?.records_migrated,
        0
    );
    drop(rebuilt);
    single.close().await;
    isolated_app::shutdown(harness).await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn startup_refuses_a_malformed_credential_leaf_without_partial_writes() -> TestResult {
    let harness = isolated_app::harness("pip637_connconf_invalid_leaf", 11).await?;
    let params = json!({"credentials": {"username": "operator", "private_key": 123}});
    let id = insert_legacy_record(
        &harness.state.db_pool,
        &format!("invalid-leaf-{}", unique_suffix()),
        params.clone(),
    )
    .await?;
    let startup = piping_backend::app::AppState::build(
        harness.state.settings.clone(),
        harness.state.db_pool.clone(),
        harness.state.redis.clone(),
    )
    .await;
    assert!(
        startup.is_err(),
        "startup must not skip an invalid credential leaf"
    );
    assert_eq!(stored_params(&harness.state.db_pool, id).await?, params);
    assert!(bindings(&harness.state.db_pool, id).await?.is_empty());
    isolated_app::shutdown(harness).await
}
