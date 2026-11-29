//! Minimal schema for the ledger-decision scenarios in `unowned_tests`.
//!
//! Those scenarios exercise the crate-private field-decision entry points
//! (`decide_field`, `collected_field_decision`) with arbitrary stored
//! provenance, which has no public repository call. They therefore stay in this
//! crate and need only the collected-field ledger plus the run/run-group rows
//! that authorize an existing observation. The public ingest scenarios and
//! their full schema live with the playbook-owned ingest composition. Both
//! fixtures use the same SQL definitions for their overlapping tables.

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

use super::*;

pub(super) async fn test_pool() -> PgPool {
    let database_url = std::env::var("PIPING_DATABASE__URL").expect(
        "these tests are #[ignore]d because they need PostgreSQL; run them with \
         PIPING_DATABASE__URL set (coverage:backend does, `make run-up` does locally)",
    );
    PgPoolOptions::new()
        .max_connections(2)
        .connect(&database_url)
        .await
        .expect("connect to test PostgreSQL")
}

pub(super) async fn create_test_schema(pool: &PgPool) -> String {
    let schema = format!("unowned_facts_{}", Uuid::now_v7().simple());
    let mut query = sqlx::QueryBuilder::<Postgres>::new("CREATE SCHEMA ");
    query.push(&schema);
    query
        .build()
        .execute(pool)
        .await
        .expect("create test schema");
    schema
}

pub(super) async fn scoped_pool(schema: &str) -> PgPool {
    let url = std::env::var("PIPING_DATABASE__URL").expect("database url");
    let scoped_schema = schema.to_string();
    PgPoolOptions::new()
        .max_connections(2)
        .after_connect(move |connection, _| {
            let schema = scoped_schema.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .expect("connect scoped unowned-facts pool")
}

pub(super) async fn drop_test_schema(pool: &PgPool, schema: &str) {
    let mut query = sqlx::QueryBuilder::<Postgres>::new("DROP SCHEMA ");
    query.push(schema).push(" CASCADE");
    query.build().execute(pool).await.expect("drop test schema");
}

pub(super) async fn create_ledger_tables(pool: &PgPool, schema: &str) {
    for statement in [
        format!(
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/collected_facts/ledger.sql"
            )),
            schema = schema
        ),
        format!(
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/collected_facts/run_group.sql"
            )),
            schema = schema
        ),
        format!(
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/collected_facts/run.sql"
            )),
            schema = schema
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(pool)
            .await
            .expect("create unowned-facts test object");
    }
}
