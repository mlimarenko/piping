//! Real-owner secret conservation across the forward 0048 migration.
//!
//! Creates one secret through the canonical `SecretFieldIntentService`, applies
//! the native SQLx migration 0048, and compares value, ciphertext, binding and
//! row count as booleans without printing any secret or cipher bytes.
//!
//! Requires an exclusively owned PostgreSQL fixture.

mod common;

use std::sync::Arc;

use base64::Engine as _;
use sqlx::{PgPool, migrate::MigrateDatabase, postgres::Postgres};
use uuid::Uuid;

use piping_inventory_domain::secrets::application::consumer_type::{
    FHRP_AUTH_KEY_FIELD, INVENTORY_FHRP_GROUP_CONSUMER_TYPE,
};
use piping_inventory_domain::secrets::application::{
    ApplySecretFieldIntentInput, SecretFieldIntent, SecretFieldIntentService, SecretStore,
};
use piping_inventory_domain::secrets::infrastructure::crypto::configure_cipher_key_material_ref;
use piping_inventory_domain::secrets::infrastructure::{
    DbSecretStore, SecretRepository, SqlxSecretRepository,
};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn intent(id: Uuid, value: &str) -> ApplySecretFieldIntentInput {
    ApplySecretFieldIntentInput {
        consumer_type: INVENTORY_FHRP_GROUP_CONSUMER_TYPE.into(),
        consumer_id: id,
        owner_scope_type: INVENTORY_FHRP_GROUP_CONSUMER_TYPE.into(),
        owner_scope_id: id,
        field_key: FHRP_AUTH_KEY_FIELD.into(),
        intent: SecretFieldIntent::Set,
        value: Some(value.into()),
        secret_id: None,
    }
}

#[tokio::test]
#[ignore = "requires an exclusively owned PostgreSQL fixture"]
async fn secret_value_cipher_binding_and_count_survive_0048() -> TestResult {
    let mut key = [0u8; 32];
    openssl::rand::rand_bytes(&mut key)?;
    configure_cipher_key_material_ref(&format!(
        "inline:{}",
        base64::engine::general_purpose::STANDARD.encode(key)
    ))?;

    let base = common::database_url();
    let mut url = url::Url::parse(&base)?;
    url.set_path(&format!(
        "/pip465_secret_conservation_{}",
        Uuid::now_v7().simple()
    ));
    let url = url.to_string();
    <Postgres as MigrateDatabase>::create_database(&url).await?;
    let pool = PgPool::connect(&url).await?;

    let result = run(&pool).await;
    pool.close().await;
    <Postgres as MigrateDatabase>::force_drop_database(&url).await?;
    result
}

async fn run(pool: &PgPool) -> TestResult {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let migrations = manifest_dir.join("migrations");
    let prefix = tempfile::tempdir()?;
    for entry in std::fs::read_dir(&migrations)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(version) = name
            .split('_')
            .next()
            .and_then(|prefix| prefix.parse::<u32>().ok())
        else {
            continue;
        };
        if version <= 47 && name.ends_with(".sql") {
            std::fs::copy(entry.path(), prefix.path().join(&name))?;
        }
    }
    sqlx::migrate::Migrator::new(prefix.path())
        .await?
        .run(pool)
        .await?;

    let group = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_fhrpgroup (id, group_id, name, protocol, custom_field_data, description, comments) \
         VALUES ($1, 42, $2, 'vrrp3', '{}'::jsonb, '', '')",
    )
    .bind(group)
    .bind(format!("secret-conservation-{group}"))
    .execute(pool)
    .await?;

    let repository = Arc::new(SqlxSecretRepository::new(pool.clone()));
    let service = SecretFieldIntentService::new(repository.clone());
    let value = format!("synthetic-{}", Uuid::now_v7());
    let secret_id = service
        .apply_intent(intent(group, &value))
        .await?
        .secret_id
        .expect("secret binding");
    let binding_before = repository
        .get_usage_binding(
            INVENTORY_FHRP_GROUP_CONSUMER_TYPE,
            group,
            FHRP_AUTH_KEY_FIELD,
        )
        .await?
        .expect("usage binding");
    let cipher_before: String =
        sqlx::query_scalar("SELECT encrypted_value FROM secrets_store WHERE secret_id=$1")
            .bind(secret_id)
            .fetch_one(pool)
            .await?;
    let count_before: i64 = sqlx::query_scalar("SELECT count(*) FROM secrets_store")
        .fetch_one(pool)
        .await?;
    let value_before = DbSecretStore::new(pool.clone())
        .get_secret(secret_id)
        .await?;

    sqlx::migrate::Migrator::new(migrations.as_path())
        .await?
        .run(pool)
        .await?;

    let value_after = DbSecretStore::new(pool.clone())
        .get_secret(secret_id)
        .await?;
    let binding_after = repository
        .get_usage_binding(
            INVENTORY_FHRP_GROUP_CONSUMER_TYPE,
            group,
            FHRP_AUTH_KEY_FIELD,
        )
        .await?
        .expect("usage binding after 0048");
    let cipher_after: String =
        sqlx::query_scalar("SELECT encrypted_value FROM secrets_store WHERE secret_id=$1")
            .bind(secret_id)
            .fetch_one(pool)
            .await?;
    let count_after: i64 = sqlx::query_scalar("SELECT count(*) FROM secrets_store")
        .fetch_one(pool)
        .await?;
    let ledger: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations WHERE success")
        .fetch_one(pool)
        .await?;

    assert_eq!(value_after, value);
    assert_eq!(value_before, value_after);
    assert_eq!(cipher_after, cipher_before);
    assert_eq!(count_after, count_before);
    assert_eq!(binding_after.secret_id, binding_before.secret_id);
    assert_eq!(
        binding_after.owner_scope_type,
        binding_before.owner_scope_type
    );
    assert_eq!(binding_after.owner_scope_id, binding_before.owner_scope_id);
    assert_eq!(ledger, 48);
    Ok(())
}
