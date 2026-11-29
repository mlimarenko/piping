//! PIP-637: connection-config record params never disclose or store a
//! plaintext credential.
//!
//! `connconf_record.params` is the connect-time parameter tree. A credential
//! leaf (`credentials.password`/`private_key`/`passphrase`) must be a
//! `connection_config:record` secret reference — the same binding the connect
//! fence, the effective-config resolver and the reveal endpoint read — and never
//! a stored literal.
//!
//! These tests drive the real HTTP routes against an isolated PostgreSQL
//! database and prove three behaviours:
//!
//! * a literal sent on create is materialized into the encrypted secret store,
//!   only its reference is persisted, and no ordinary response (create, read,
//!   list, effective) echoes the literal;
//! * a caller without secret authority sees only the reference and its
//!   presence, while an explicit secret grant reveals the saved value;
//! * a row saved before this rule keeps its working credential through an
//!   unrelated edit (it is migrated, not deleted) and that credential is
//!   encrypted afterwards.
//!
//! Requires isolated PostgreSQL and Redis; run with
//! `cargo test -p piping-backend --test integration_security_connconf_credential_params -- --ignored`.

mod common;

#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::http::StatusCode;
use common::{request, seed_device, unique_suffix};
use piping_backend::contexts::connection_config::{
    ConnConfProtocol, ConnConfRecordCredentialService, NewConnConfRecord,
    SqlxConnConfRecordRepository, UpdateConnConfRecord,
};
use piping_inventory_domain::secrets::application::{
    ApplySecretFieldIntentInput, SecretFieldIntent,
};
use piping_inventory_domain::secrets::infrastructure::SqlxSecretRepository;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type TestResult<T = ()> = Result<T, BoxError>;

const RECORDS: &str = "/api/v1/connection-config/records";
const PLAINTEXT: &str = "pip637-plaintext-canary";

async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    payload: Option<Value>,
    cookie: &str,
) -> TestResult<(StatusCode, Value)> {
    let payload = payload.map(|value| value.to_string());
    let (status, bytes) = request(app, method, path, payload.as_deref(), Some(cookie)).await?;
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, body))
}

async fn invalidate_policy_cache(redis: &mut redis::aio::ConnectionManager) -> TestResult {
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(redis)
        .await?;
    Ok(())
}

async fn grant(
    pool: &PgPool,
    redis: &mut redis::aio::ConnectionManager,
    user_id: Uuid,
    action: &str,
    resource_type: &str,
) -> TestResult {
    sqlx::query(
        r#"
        INSERT INTO rbac_policy
            (id, name, effect, actions, resource_types, constraints, subjects, resources, enabled)
        VALUES ($1, $2, 'allow', $3, $4, NULL, $5, '["*"]'::jsonb, true)
        "#,
    )
    .bind(Uuid::now_v7())
    .bind(format!("pip637-connconf-{}", unique_suffix()))
    .bind(json!([action]))
    .bind(json!([resource_type]))
    .bind(json!([format!("user:{user_id}")]))
    .execute(pool)
    .await?;
    invalidate_policy_cache(redis).await
}

/// Create a local user that can log in with the seeded admin password and holds
/// only the grants the test gives it.
async fn create_user(app: &axum::Router, pool: &PgPool, label: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let username = format!("pip637-connconf-{label}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) \
         VALUES ($1, $2, $3, 'active', 'local')",
    )
    .bind(id)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at) \
         SELECT $1, c.password_hash, now() FROM auth_user_credential c \
         JOIN identity_user u ON u.id = c.user_id WHERE u.username = $2",
    )
    .bind(id)
    .bind(common::TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    let cookie = common::login_and_get_cookie(app, &username, common::TEST_ADMIN_PASSWORD)
        .await
        .ok_or("restricted user login")?;
    Ok((id, cookie))
}

async fn credential_binding_secret(pool: &PgPool, record_id: Uuid) -> TestResult<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT secret_id FROM secret_usage_binding \
         WHERE consumer_type = 'connection_config:record' AND consumer_id = $1 \
           AND field_key = 'credentials.password'",
    )
    .bind(record_id)
    .fetch_optional(pool)
    .await?)
}

async fn stored_params_text(pool: &PgPool, record_id: Uuid) -> TestResult<String> {
    Ok(
        sqlx::query_scalar("SELECT params::text FROM connconf_record WHERE id = $1")
            .bind(record_id)
            .fetch_one(pool)
            .await?,
    )
}

async fn stored_ciphertext(pool: &PgPool, secret_id: Uuid) -> TestResult<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT encrypted_value FROM secrets_store WHERE secret_id = $1")
            .bind(secret_id)
            .fetch_optional(pool)
            .await?,
    )
}

fn record_id_from(record: &Value) -> TestResult<Uuid> {
    let raw = record
        .get("id")
        .and_then(Value::as_str)
        .ok_or("record response missing string `id`")?;
    Ok(Uuid::parse_str(raw)?)
}

fn password_of(record: &Value) -> Option<&str> {
    record
        .pointer("/params/credentials/password")
        .and_then(Value::as_str)
}

/// A literal credential sent to the record API is stored as an encrypted secret
/// reference, and neither the record responses nor the effective-config response
/// echo it.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn connconf_credentials_are_stored_as_references_and_never_echoed() -> TestResult {
    let harness = isolated_app::harness("pip637_connconf", 6).await?;
    let pool = harness.state.db_pool.clone();
    let app = harness.app.clone();
    let admin = harness.cookie.clone();

    let (device_id, _) = seed_device(&pool, "pip637-connconf").await?;

    let (status, created) = call(
        &app,
        "POST",
        RECORDS,
        Some(json!({
            "name": format!("connconf-credential-{}", unique_suffix()),
            "protocol": "ssh",
            "params": {
                "host": "host.example",
                "port": 22,
                "credentials": { "username": "ops", "password": PLAINTEXT },
            },
        })),
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "create record: {}", created);
    let record_id = record_id_from(&created)?;

    // The create response carries a reference, never the value.
    assert!(!created.to_string().contains(PLAINTEXT));
    let reference = password_of(&created)
        .ok_or("create response must keep the credential reference")?
        .to_string();
    Uuid::parse_str(&reference)?;

    // The value lives in the encrypted store behind the record's own binding.
    let secret_id = credential_binding_secret(&pool, record_id)
        .await?
        .ok_or("create must bind the credential to the record")?;
    assert_eq!(secret_id.to_string(), reference);
    let encrypted = stored_ciphertext(&pool, secret_id)
        .await?
        .ok_or("create must store the credential value")?;
    assert!(!encrypted.contains(PLAINTEXT));
    assert!(
        !stored_params_text(&pool, record_id)
            .await?
            .contains(PLAINTEXT),
        "record params must not persist the plaintext credential"
    );

    let conflicting_name = format!("connconf-conflict-{}", unique_suffix());
    let (status, _) = call(
        &app,
        "POST",
        RECORDS,
        Some(json!({"name": conflicting_name, "protocol": "ssh", "params": {}})),
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = call(
        &app,
        "PUT",
        &format!("{RECORDS}/{record_id}"),
        Some(json!({
            "name": conflicting_name,
            "params": {"credentials": {"username": "ops", "password": "rejected-rotation-canary"}}
        })),
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        stored_ciphertext(&pool, secret_id).await?,
        Some(encrypted.clone()),
        "a failed record write must roll back the credential change"
    );
    assert_eq!(
        credential_binding_secret(&pool, record_id).await?,
        Some(secret_id)
    );

    // Ordinary reads of the record and of the list stay reference-only.
    let (status, single) =
        call(&app, "GET", &format!("{RECORDS}/{record_id}"), None, &admin).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!single.to_string().contains(PLAINTEXT));
    assert_eq!(password_of(&single), Some(reference.as_str()));

    let (status, listed) = call(&app, "GET", RECORDS, None, &admin).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!listed.to_string().contains(PLAINTEXT));

    // A dangling reference is refused rather than stored as if it were a
    // password: the binding, not the value's shape, is the authority.
    let (status, _) = call(
        &app,
        "POST",
        RECORDS,
        Some(json!({
            "name": format!("connconf-dangling-{}", unique_suffix()),
            "protocol": "ssh",
            "params": { "credentials": { "username": "ops", "password": Uuid::now_v7().to_string() } },
        })),
        &admin,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an unbound secret reference must be refused"
    );

    // The effective-config response resolves the same record and must not turn
    // the reference back into a value either.
    let (status, _) = call(
        &app,
        "POST",
        "/api/v1/connection-config/assignments",
        Some(json!({
            "record_id": record_id.to_string(),
            "scope_type": "device",
            "scope_id": device_id.to_string(),
        })),
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let (status, effective) = call(
        &app,
        "GET",
        &format!("/api/v1/connection-config/effective/{device_id}?protocol=ssh"),
        None,
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "effective config: {effective}");
    assert!(!effective.to_string().contains(PLAINTEXT));
    assert_eq!(
        effective
            .pointer("/params/credentials/password")
            .and_then(Value::as_str),
        Some(reference.as_str())
    );

    let (status, child) = call(
        &app,
        "POST",
        RECORDS,
        Some(json!({
            "name": format!("connconf-unset-{}", unique_suffix()),
            "protocol": "ssh",
            "base_record_id": record_id,
            "params": {"credentials": {"password": {"unset": true}}}
        })),
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        child.pointer("/params/credentials/password"),
        Some(&json!({"unset": true}))
    );
    let child_id = record_id_from(&child)?;
    let (status, _) = call(
        &app,
        "POST",
        "/api/v1/connection-config/assignments",
        Some(json!({
            "record_id": child_id,
            "scope_type": "device",
            "scope_id": device_id,
            "weight": 100
        })),
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let (status, effective) = call(
        &app,
        "GET",
        &format!("/api/v1/connection-config/effective/{device_id}?protocol=ssh"),
        None,
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        effective.pointer("/params/credentials/password").is_none(),
        "a child clear must remove the inherited bound credential"
    );

    let (status, cleared) = call(
        &app,
        "PUT",
        &format!("{RECORDS}/{record_id}"),
        Some(json!({"params": {"credentials": {"username": "ops", "password": ""}}})),
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(password_of(&cleared).is_none());
    assert!(
        credential_binding_secret(&pool, record_id).await?.is_none(),
        "an explicit clear must retire the binding as well as the params reference"
    );

    isolated_app::shutdown(harness).await
}

/// Reading the record needs config-context authority; seeing the saved value
/// additionally needs explicit secret authority, and only the reveal endpoint
/// answers it.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn connconf_reveal_needs_secret_authority_on_top_of_config_read() -> TestResult {
    let harness = isolated_app::harness("pip637_connconf_reveal", 7).await?;
    let pool = harness.state.db_pool.clone();
    let app = harness.app.clone();
    let admin = harness.cookie.clone();

    let (status, created) = call(
        &app,
        "POST",
        RECORDS,
        Some(json!({
            "name": format!("connconf-reveal-{}", unique_suffix()),
            "protocol": "ssh",
            "params": {
                "host": "host.example",
                "credentials": { "username": "ops", "password": PLAINTEXT },
            },
        })),
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "create record: {created}");
    let record_id = record_id_from(&created)?;
    let reveal_uri = format!("{RECORDS}/{record_id}/credentials");

    let (reader_id, reader) = create_user(&app, &pool, "reader").await?;
    let mut cache = harness.state.redis.clone();
    grant(&pool, &mut cache, reader_id, "READ", "CONFIG_CONTEXT").await?;

    let (status, record) = call(
        &app,
        "GET",
        &format!("{RECORDS}/{record_id}"),
        None,
        &reader,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "config reader may read the record");
    assert!(!record.to_string().contains(PLAINTEXT));

    let (status, reveal) = call(&app, "GET", &reveal_uri, None, &reader).await?;
    assert_eq!(status, StatusCode::OK, "restricted reveal: {reveal}");
    assert_eq!(reveal.get("can_view_secrets"), Some(&json!(false)));
    let fields = reveal
        .get("fields")
        .and_then(Value::as_array)
        .ok_or("reveal must report the credential field")?;
    assert_eq!(
        fields
            .first()
            .and_then(|field| field.get("path"))
            .and_then(Value::as_str),
        Some("credentials.password")
    );
    assert_eq!(
        fields.first().and_then(|field| field.get("value")),
        Some(&Value::Null)
    );
    assert!(!reveal.to_string().contains(PLAINTEXT));

    // Reading secret metadata still does not authorize revealing the value.
    grant(&pool, &mut cache, reader_id, "READ", "SECRET_VARIABLE").await?;
    let (status, reveal) = call(&app, "GET", &reveal_uri, None, &reader).await?;
    assert_eq!(status, StatusCode::OK, "metadata-only reveal: {reveal}");
    assert_eq!(reveal.get("can_view_secrets"), Some(&json!(false)));
    assert!(!reveal.to_string().contains(PLAINTEXT));

    // Explicit secret authority is what reveals the value.
    grant(&pool, &mut cache, reader_id, "SECRET", "SECRET_VARIABLE").await?;
    let (status, reveal) = call(&app, "GET", &reveal_uri, None, &reader).await?;
    assert_eq!(status, StatusCode::OK, "authorized reveal: {reveal}");
    assert_eq!(reveal.get("can_view_secrets"), Some(&json!(true)));
    assert_eq!(
        reveal.pointer("/fields/0/value").and_then(Value::as_str),
        Some(PLAINTEXT)
    );

    isolated_app::shutdown(harness).await
}

/// A credential saved before this rule keeps working: an unrelated edit
/// migrates it into encrypted storage instead of deleting it.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn connconf_unrelated_edit_preserves_and_encrypts_a_saved_literal() -> TestResult {
    let harness = isolated_app::harness("pip637_connconf_legacy", 8).await?;
    let pool = harness.state.db_pool.clone();
    let app = harness.app.clone();
    let admin = harness.cookie.clone();

    let (device_id, _) = seed_device(&pool, "pip637-legacy").await?;

    // A row written before the projection: the literal sits in `params`.
    let record_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO connconf_record (id, name, description, protocol, base_record_id, enabled, params) \
         VALUES ($1, $2, '', 'ssh', NULL, true, $3)",
    )
    .bind(record_id)
    .bind(format!("legacy-credential-{}", unique_suffix()))
    .bind(json!({
        "host": "host.example",
        "port": 22,
        "credentials": { "username": "ops", "password": PLAINTEXT },
    }))
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO connconf_assignment (id, record_id, scope_type, scope_id, enabled) \
         VALUES ($1, $2, 'device', $3, true)",
    )
    .bind(Uuid::now_v7())
    .bind(record_id)
    .bind(device_id)
    .execute(&pool)
    .await?;

    // The stored literal is not disclosed by an ordinary read.
    let uri = format!("{RECORDS}/{record_id}");
    let (status, stored) = call(&app, "GET", &uri, None, &admin).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!stored.to_string().contains(PLAINTEXT));
    assert_eq!(password_of(&stored), None);

    // An unrelated edit that cannot see the hidden value must not delete it.
    let (status, updated) = call(
        &app,
        "PUT",
        &uri,
        Some(json!({ "params": { "host": "host.example", "port": 2223 } })),
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "unrelated edit: {updated}");

    let secret_id = credential_binding_secret(&pool, record_id)
        .await?
        .ok_or("the carried credential must be materialized")?;
    let reference = secret_id.to_string();
    assert_eq!(
        password_of(&updated),
        Some(reference.as_str()),
        "the record must carry the new reference"
    );
    assert!(!updated.to_string().contains(PLAINTEXT));
    let params_text = stored_params_text(&pool, record_id).await?;
    assert!(!params_text.contains(PLAINTEXT));
    let encrypted = stored_ciphertext(&pool, secret_id)
        .await?
        .ok_or("the migrated credential must keep its value")?;
    assert!(!encrypted.contains(PLAINTEXT));

    // The value survived the migration and is still usable under authority.
    let (status, reveal) = call(
        &app,
        "GET",
        &format!("{RECORDS}/{record_id}/credentials"),
        None,
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "authorized reveal: {reveal}");
    assert_eq!(
        reveal.pointer("/fields/0/value").and_then(Value::as_str),
        Some(PLAINTEXT),
        "an unrelated edit must not destroy the saved credential"
    );

    let (status, effective) = call(
        &app,
        "GET",
        &format!("/api/v1/connection-config/effective/{device_id}?protocol=ssh"),
        None,
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "effective config: {effective}");
    assert!(!effective.to_string().contains(PLAINTEXT));

    isolated_app::shutdown(harness).await
}

// ----------------------------------------------------------------------------
// Lock order under contention
// ----------------------------------------------------------------------------
//
// A record write and a generic field-secret write touch the same record. The
// canonical order is catalog share, sorted owner advisory, identity, consumer
// row, secret variable; a record write that locked its row first would wait for
// the advisory a field-secret writer already holds, while that writer waits for
// the row — a deadlock. These tests put the real writers against the same locks
// from separate single-connection sessions and check which lock each one holds
// while it waits.

/// How long a gated writer may take to reach the lock under test.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// A pool that is exactly one session, so a blocked writer cannot hide in it.
async fn one_connection_pool(url: &str) -> TestResult<PgPool> {
    Ok(sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(url)
        .await?)
}

/// The one session of a single-connection pool, taken before the write starts so
/// the observations below name that session and not an arbitrary backend.
async fn session_pid(pool: &PgPool) -> TestResult<i32> {
    Ok(sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(pool)
        .await?)
}

/// Wait until exactly `pid` is queued for an advisory lock in this database.
async fn await_advisory_wait(pool: &PgPool, pid: i32) -> TestResult<()> {
    let deadline = tokio::time::Instant::now() + LOCK_WAIT;
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE pid = $1 AND locktype = 'advisory' \
             AND NOT granted AND database = (SELECT oid FROM pg_database \
             WHERE datname = current_database()))",
        )
        .bind(pid)
        .fetch_one(pool)
        .await?;
        if waiting {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("session {pid} never queued for an advisory lock").into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Whether the owner advisory lock of `scope` is held right now.
///
/// A competing transaction asks for the same key with
/// `pg_try_advisory_xact_lock`; the catalog share lock uses a different key, so a
/// refusal can only come from the owner lock itself. The probe transaction is
/// rolled back at once, releasing anything it obtained.
async fn owner_advisory_is_held(
    pool: &PgPool,
    scope_type: &str,
    scope_id: Uuid,
) -> TestResult<bool> {
    let mut probe = pool.begin().await?;
    let acquired: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("secret-owner/{scope_type}/{scope_id}"))
            .fetch_one(&mut *probe)
            .await?;
    probe.rollback().await?;
    Ok(!acquired)
}

/// Whether no transaction holds a conflicting lock on `connconf_record` `id`.
///
/// PostgreSQL keeps an uncontended row lock on the tuple header rather than in
/// `pg_locks`, so their absence proves nothing; this asks the native row directly
/// with `FOR UPDATE NOWAIT` from an independent transaction and rolls back at
/// once. `55P03` means a conflicting lock is held.
async fn connconf_record_is_free(pool: &PgPool, id: Uuid) -> TestResult<bool> {
    native_row_probe(
        pool,
        "SELECT id FROM connconf_record WHERE id = $1 FOR UPDATE NOWAIT",
        id,
    )
    .await
}

/// The same probe for the identity row a personal record's credentials belong to.
async fn identity_user_is_free(pool: &PgPool, id: Uuid) -> TestResult<bool> {
    native_row_probe(
        pool,
        "SELECT id FROM identity_user WHERE id = $1 FOR UPDATE NOWAIT",
        id,
    )
    .await
}

async fn native_row_probe(pool: &PgPool, query: &'static str, id: Uuid) -> TestResult<bool> {
    let mut probe = pool.begin().await?;
    let locked = sqlx::query(query)
        .bind(id)
        .fetch_optional(&mut *probe)
        .await;
    probe.rollback().await?;
    match locked {
        Ok(_) => Ok(true),
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("55P03") => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Wait until `pid` is queued for a row lock on `relation`.
///
/// A blocked row lock shows either as a waiting tuple lock on the relation or as
/// a wait on the holder's transaction, depending on which lock entry the waiter
/// stopped at.
async fn row_waiter(pool: &PgPool, pid: i32, relation: &str) -> TestResult<()> {
    let deadline = tokio::time::Instant::now() + LOCK_WAIT;
    loop {
        let queued: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks l LEFT JOIN pg_class c ON c.oid = l.relation \
             WHERE l.pid = $1 AND NOT l.granted \
               AND (l.locktype = 'transactionid' OR (l.locktype = 'tuple' AND c.relname = $2)))",
        )
        .bind(pid)
        .bind(relation)
        .fetch_one(pool)
        .await?;
        if queued {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("session {pid} never queued for a row lock on {relation}").into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

async fn record_rows_named(pool: &PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM connconf_record WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

/// The binding of one credential field, as its owner scope.
async fn binding_owner(
    pool: &PgPool,
    record_id: Uuid,
    field_key: &str,
) -> TestResult<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT owner_scope_type || ':' || owner_scope_id::text FROM secret_usage_binding \
         WHERE consumer_type = 'connection_config:record' AND consumer_id = $1 \
           AND field_key = $2",
    )
    .bind(record_id)
    .bind(field_key)
    .fetch_optional(pool)
    .await?)
}

/// A shared record whose `credentials.passphrase` is a bound secret reference, so
/// an update that omits the field produces a Clear intent.
async fn seed_bound_passphrase_record(pool: &PgPool) -> TestResult<Uuid> {
    let record_id = Uuid::now_v7();
    let secret_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO secrets_variable (id, key, kind, retire_with_field_usage) \
         VALUES ($1, $2, 'field', false)",
    )
    .bind(secret_id)
    .bind(format!("secret-field/{secret_id}/pip637-lock-order"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO connconf_record (id, name, description, protocol, base_record_id, enabled, params) \
         VALUES ($1, $2, '', 'ssh', NULL, true, $3)",
    )
    .bind(record_id)
    .bind(format!("pip637-lock-order-{}", unique_suffix()))
    .bind(json!({
        "host": "before.example",
        "credentials": { "username": "ops", "passphrase": secret_id.to_string() },
    }))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO secret_usage_binding \
             (id, consumer_type, consumer_id, field_key, owner_scope_type, owner_scope_id, secret_id) \
         VALUES ($1, 'connection_config:record', $2, 'credentials.passphrase', \
                 'connection_config', $2, $3)",
    )
    .bind(Uuid::now_v7())
    .bind(record_id)
    .bind(secret_id)
    .execute(pool)
    .await?;
    Ok(record_id)
}

/// An update that clears a credential and a generic field-secret writer take the
/// same locks in the same order.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn record_update_and_field_apply_queue_on_the_owner_advisory_not_the_row() -> TestResult {
    let harness = isolated_app::harness("pip637_connconf_lock_order", 11).await?;
    let pool = harness.state.db_pool.clone();
    let url = harness.state.settings.database.url.clone();
    let record_id = seed_bound_passphrase_record(&pool).await?;

    let observation = one_connection_pool(&url).await?;
    let gate_pool = one_connection_pool(&url).await?;
    let writer_pool = one_connection_pool(&url).await?;
    let writer_pid = session_pid(&writer_pool).await?;
    let task_pool = writer_pool.clone();
    let records = SqlxConnConfRecordRepository::new(task_pool.clone());
    let secrets = SqlxSecretRepository::new(task_pool.clone());
    let intents = harness.state.services.secret_field_intents.clone();

    // The owner advisory a record write has to take, held by another session.
    let mut gate = gate_pool.begin().await?;
    harness
        .state
        .services
        .secret_field_intents
        .lock_field_owners_in_transaction(&mut gate, &[("connection_config", record_id)])
        .await?;

    let writer = tokio::spawn(async move {
        let service =
            ConnConfRecordCredentialService::new(&task_pool, &records, &secrets, &intents);
        let update = UpdateConnConfRecord {
            params: Some(json!({"host": "after.example", "credentials": {"username": "ops"}})),
            ..UpdateConnConfRecord::default()
        };
        service.update_record(record_id, &update).await
    });

    // It waits for the advisory while no native transaction can conflict with the
    // record row: the probe asks the row itself, because an uncontended row lock
    // lives on the tuple header and not in `pg_locks`.
    await_advisory_wait(&observation, writer_pid).await?;
    assert!(
        connconf_record_is_free(&observation, record_id).await?,
        "the record write must queue for the owner advisory before its row"
    );

    gate.commit().await?;
    let cleared = writer
        .await??
        .ok_or("the gated record update must return the record")?;
    assert!(!cleared.params.to_string().contains("passphrase"));
    assert!(
        binding_owner(&pool, record_id, "credentials.passphrase")
            .await?
            .is_none(),
        "the cleared credential loses its binding"
    );

    // The canonical writer reaches the same row from the advisory side: it holds
    // its advisory locks and queues for the row a second session holds.
    let mut row_gate = gate_pool.begin().await?;
    sqlx::query("SELECT id FROM connconf_record WHERE id = $1 FOR UPDATE")
        .bind(record_id)
        .fetch_optional(&mut *row_gate)
        .await?;
    let apply_pool = one_connection_pool(&url).await?;
    let mut apply_transaction = apply_pool.begin().await?;
    let apply_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *apply_transaction)
        .await?;
    let apply_intents = harness.state.services.secret_field_intents.clone();
    let apply = tokio::spawn(async move {
        let inputs = vec![ApplySecretFieldIntentInput {
            consumer_type: "connection_config:record".to_string(),
            consumer_id: record_id,
            owner_scope_type: "connection_config".to_string(),
            owner_scope_id: record_id,
            field_key: "credentials.password".to_string(),
            intent: SecretFieldIntent::Set,
            value: Some("pip637-lock-order-canary".to_string()),
            secret_id: None,
        }];
        let states = apply_intents
            .apply_intents_in_transaction(&mut apply_transaction, inputs)
            .await?;
        apply_transaction.commit().await?;
        Ok::<usize, piping_inventory_domain::errors::AppError>(states.len())
    });
    row_waiter(&observation, apply_pid, "connconf_record").await?;
    assert!(
        owner_advisory_is_held(&observation, "connection_config", record_id).await?,
        "the field write holds the owner advisory before it queues for the record row"
    );

    row_gate.commit().await?;
    assert_eq!(apply.await??, 1);
    assert_eq!(
        binding_owner(&pool, record_id, "credentials.password").await?,
        Some(format!("connection_config:{record_id}")),
        "the field write completes against the same record"
    );

    observation.close().await;
    gate_pool.close().await;
    writer_pool.close().await;
    apply_pool.close().await;
    isolated_app::shutdown(harness).await
}

/// A personal record create takes its owner advisory before the identity
/// foreign-key lock its insert requests.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn personal_record_create_takes_the_owner_advisory_before_the_identity_lock() -> TestResult {
    let harness = isolated_app::harness("pip637_connconf_create_order", 12).await?;
    let pool = harness.state.db_pool.clone();
    let url = harness.state.settings.database.url.clone();
    let owner: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
        .bind(common::TEST_ADMIN_USERNAME)
        .fetch_one(&pool)
        .await?;
    let name = format!("pip637-create-order-{}", unique_suffix());

    let observation = one_connection_pool(&url).await?;
    let advisory_pool = one_connection_pool(&url).await?;
    let identity_pool = one_connection_pool(&url).await?;
    let writer_pool = one_connection_pool(&url).await?;
    let writer_pid = session_pid(&writer_pool).await?;
    let task_pool = writer_pool.clone();
    let records = SqlxConnConfRecordRepository::new(task_pool.clone());
    let secrets = SqlxSecretRepository::new(task_pool.clone());
    let intents = harness.state.services.secret_field_intents.clone();

    // The owner advisory the create has to take, held by another session.
    let mut advisory_gate = advisory_pool.begin().await?;
    harness
        .state
        .services
        .secret_field_intents
        .lock_field_owners_in_transaction(&mut advisory_gate, &[("user", owner)])
        .await?;

    let create_name = name.clone();
    let writer = tokio::spawn(async move {
        let service =
            ConnConfRecordCredentialService::new(&task_pool, &records, &secrets, &intents);
        let input = NewConnConfRecord {
            name: create_name,
            description: None,
            protocol: ConnConfProtocol::Ssh,
            base_record_id: None,
            enabled: None,
            owner_user_id: Some(owner),
            params: Some(json!({
                "host": "owner.example",
                "credentials": { "username": "ops", "password": "pip637-owner-canary" },
            })),
        };
        service.create_record(&input).await
    });

    // The create queues for the owner advisory without having inserted yet, so an
    // independent transaction can lock the identity row it would need: an insert
    // first would hold the identity key-share and this probe would fail with
    // 55P03.
    await_advisory_wait(&observation, writer_pid).await?;
    assert!(
        identity_user_is_free(&observation, owner).await?,
        "the create must queue for its owner advisory before the identity lock"
    );
    assert_eq!(
        record_rows_named(&observation, &name).await?,
        0,
        "the create must not insert its row before the owner advisory"
    );

    // The identity step a canonical writer holds after its advisory, taken now
    // because the create holds nothing on that row yet.
    let mut identity_gate = identity_pool.begin().await?;
    sqlx::query("SELECT id FROM identity_user WHERE id = $1 FOR UPDATE")
        .bind(owner)
        .fetch_optional(&mut *identity_gate)
        .await?;

    // Released, it proceeds to the identity step and queues there, still holding
    // its own advisory and still without a row of its own.
    advisory_gate.commit().await?;
    row_waiter(&observation, writer_pid, "identity_user").await?;
    assert!(
        owner_advisory_is_held(&observation, "user", owner).await?,
        "the create holds its own owner advisory while it waits for the identity row"
    );
    assert_eq!(
        record_rows_named(&observation, &name).await?,
        0,
        "the create must not insert its row before the identity lock"
    );

    identity_gate.commit().await?;
    let created = writer.await??;
    assert_eq!(created.owner_user_id, Some(owner));
    assert_eq!(
        binding_owner(&pool, created.id, "credentials.password").await?,
        Some(format!("user:{owner}")),
        "a personal record's credentials stay in its owner's scope"
    );

    observation.close().await;
    advisory_pool.close().await;
    identity_pool.close().await;
    writer_pool.close().await;
    isolated_app::shutdown(harness).await
}
