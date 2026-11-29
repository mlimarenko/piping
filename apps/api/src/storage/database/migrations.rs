use std::{env, path::PathBuf, time::Duration};

use futures_util::future::BoxFuture;
use sqlx::{
    Connection, PgConnection, PgPool,
    migrate::{AppliedMigration, Migrate, MigrateError, Migration, Migrator},
};

use piping_inventory_domain::errors::AppError;

const SITE_ASN_VERSION: i64 = 57;

// Pin the immutable private SQL without embedding it in public builds.
const SITE_ASN_CHECKSUM: &str = "07673c76e93bd64a5efdd011c65175fbf4ba65b4f7176b5adb3b5fdc851af9fc0ec3dba3a9031c3e3320d41b0afaedf7";

const SITE_ASN_GUARD_BEFORE: &str = include_str!("site_asn_guard_before.sql");
const SITE_ASN_GUARD_AFTER: &str = include_str!("site_asn_guard_after.sql");

/// Runs database migrations.
///
/// Resolution order:
/// 1) `PIPING_MIGRATIONS_DIR` (if set)
/// 2) `/app/migrations` (container runtime)
/// 3) `./migrations` (local dev)
///
/// `0001_init.sql` is the consolidated baseline (see `migrations/README.md`).
/// Future schema changes append forward deltas to the 1.0 baseline.
/// SQLx applies the full ordered set.
///
/// This runs the resolved migrations and nothing else. Missing applied versions
/// or checksum conflicts fail closed. Pre-1.0 installations require the explicit
/// offline maintenance transition before startup; runtime never re-stamps history.
pub async fn run_migrations(pool: &PgPool) -> Result<(), AppError> {
    let migrations_path = env::var("PIPING_MIGRATIONS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let container_default = PathBuf::from("/app/migrations");
            if container_default.exists() {
                container_default
            } else {
                PathBuf::from("./migrations")
            }
        });

    let migrator = Migrator::new(migrations_path.as_path())
        .await
        .map_err(|e| AppError::Database(format!("Failed to load migrations: {}", e)))?;

    // SQLx can leave a session lock held on failure. Close the connection instead of reusing it.
    let mut connection = pool.acquire().await?;
    connection.close_on_drop();
    migrator
        .run_direct(None, &mut InventoryMigrator(&mut connection), false)
        .await
        .map_err(|e| AppError::Database(format!("Migration failed: {}", e)))
}

struct InventoryMigrator<'c>(&'c mut PgConnection);

impl Migrate for InventoryMigrator<'_> {
    fn create_schema_if_not_exists<'e>(
        &'e mut self,
        schema_name: &'e str,
    ) -> BoxFuture<'e, Result<(), MigrateError>> {
        self.0.create_schema_if_not_exists(schema_name)
    }

    fn ensure_migrations_table<'e>(
        &'e mut self,
        table_name: &'e str,
    ) -> BoxFuture<'e, Result<(), MigrateError>> {
        self.0.ensure_migrations_table(table_name)
    }

    fn dirty_version<'e>(
        &'e mut self,
        table_name: &'e str,
    ) -> BoxFuture<'e, Result<Option<i64>, MigrateError>> {
        self.0.dirty_version(table_name)
    }

    fn list_applied_migrations<'e>(
        &'e mut self,
        table_name: &'e str,
    ) -> BoxFuture<'e, Result<Vec<AppliedMigration>, MigrateError>> {
        self.0.list_applied_migrations(table_name)
    }

    fn lock(&mut self) -> BoxFuture<'_, Result<(), MigrateError>> {
        self.0.lock()
    }

    fn unlock(&mut self) -> BoxFuture<'_, Result<(), MigrateError>> {
        self.0.unlock()
    }

    fn apply<'e>(
        &'e mut self,
        table_name: &'e str,
        migration: &'e Migration,
    ) -> BoxFuture<'e, Result<Duration, MigrateError>> {
        if migration.version == SITE_ASN_VERSION {
            Box::pin(apply_site_asn(self.0, table_name, migration))
        } else {
            self.0.apply(table_name, migration)
        }
    }

    fn revert<'e>(
        &'e mut self,
        table_name: &'e str,
        migration: &'e Migration,
    ) -> BoxFuture<'e, Result<Duration, MigrateError>> {
        self.0.revert(table_name, migration)
    }
}

async fn apply_site_asn(
    connection: &mut PgConnection,
    table_name: &str,
    migration: &Migration,
) -> Result<Duration, MigrateError> {
    if migration.no_tx || hex::encode(migration.checksum.as_ref()) != SITE_ASN_CHECKSUM {
        return Err(site_asn_refusal(
            "unexpected Site–ASN migration bytes or transaction mode",
        ));
    }
    if table_name != "_sqlx_migrations" {
        return Err(site_asn_refusal(
            "Site–ASN migration requires the public inventory and SQLx ledger",
        ));
    }
    let mut tx = connection.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .execute(&mut *tx)
        .await?;
    sqlx::raw_sql(SITE_ASN_GUARD_BEFORE)
        .execute(&mut *tx)
        .await?;
    // The array clear is not a user edit. SQLx's apply uses a savepoint and its
    // ledger row commits with the transfer and the restored trigger state.
    let elapsed = Migrate::apply(&mut *tx, table_name, migration).await?;
    sqlx::raw_sql(SITE_ASN_GUARD_AFTER)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(elapsed)
}

fn site_asn_refusal(reason: &str) -> MigrateError {
    MigrateError::ExecuteMigration(sqlx::Error::Protocol(reason.to_owned()), SITE_ASN_VERSION)
}
