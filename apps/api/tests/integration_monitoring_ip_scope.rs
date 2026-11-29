//! PIP-424 second unit: an explicit `ip_address` assignment reaches every
//! monitoring assignment owner.
//!
//! The scope predicate lives in SQL on four assignment tables, so this suite
//! executes those queries against a freshly migrated database instead of only
//! testing the in-memory matcher.

mod common;

use piping_monitoring::infrastructure::persistence::{
    self as monitoring_persistence, HostScopeIds,
};
use sqlx::migrate::MigrateDatabase;
use sqlx::{PgPool, Postgres};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn isolated_pool(prefix: &str) -> TestResult<(PgPool, String)> {
    let mut url = url::Url::parse(&common::database_url())?;
    url.set_path(&format!("/{prefix}_{}", Uuid::now_v7().simple()));
    let url = url.to_string();
    <Postgres as MigrateDatabase>::create_database(&url).await?;
    let pool = PgPool::connect(&url).await?;
    sqlx::migrate::Migrator::new(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("migrations")
            .as_path(),
    )
    .await?
    .run(&pool)
    .await?;
    Ok((pool, url))
}

#[tokio::test]
#[ignore = "requires PIPING_DATABASE__URL with CREATEDB"]
async fn ip_address_scope_is_resolved_by_every_assignment_owner() -> TestResult {
    let (pool, url) = isolated_pool("pip424_scope").await?;
    let result = run(&pool).await;
    let _ = <Postgres as MigrateDatabase>::force_drop_database(&url).await;
    result
}

async fn run(pool: &PgPool) -> TestResult {
    let ip_id = Uuid::now_v7();
    let exporter_id: Uuid =
        sqlx::query_scalar("SELECT id FROM monitoring_exporter WHERE slug = 'node' LIMIT 1")
            .fetch_one(pool)
            .await?;

    // One address-scoped profile with the migrated node exporter.
    let profile_id: Uuid = sqlx::query_scalar(
        "INSERT INTO monitoring_profile (name, slug) VALUES ('ip', 'ip-scope') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO monitoring_profile_item (profile_id, exporter_id, enabled, sort_order) \
         VALUES ($1, $2, true, 0)",
    )
    .bind(profile_id)
    .bind(exporter_id)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO monitoring_profile_assignment (profile_id, scope_type, scope_id) \
         VALUES ($1, 'ip_address', $2)",
    )
    .bind(profile_id)
    .bind(ip_id)
    .execute(pool)
    .await?;

    let query_source_id: Uuid = sqlx::query_scalar(
        "INSERT INTO monitoring_query_source (name, slug, source_type, query_url) \
         VALUES ('ip-prom', 'ip-scope-prom', 'prometheus', 'http://prom.example/api/v1/query') \
         RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO monitoring_query_source_assignment (query_source_id, scope_type, scope_id) \
         VALUES ($1, 'ip_address', $2)",
    )
    .bind(query_source_id)
    .bind(ip_id)
    .execute(pool)
    .await?;

    let alert_source_id: Uuid = sqlx::query_scalar(
        "INSERT INTO monitoring_alert_source (name, source_type, query_url) \
         VALUES ('ip-alerts', 'alertmanager', 'http://am.example/api/v2/alerts') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO monitoring_alert_source_assignment (alert_source_id, scope_type, scope_id) \
         VALUES ($1, 'ip_address', $2)",
    )
    .bind(alert_source_id)
    .bind(ip_id)
    .execute(pool)
    .await?;

    let metric_set_id: Uuid = sqlx::query_scalar(
        "INSERT INTO monitoring_metric_set (name, slug) VALUES ('ip-set', 'ip-scope-set') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO monitoring_metric_set_assignment (metric_set_id, scope_type, scope_id) \
         VALUES ($1, 'ip_address', $2)",
    )
    .bind(metric_set_id)
    .bind(ip_id)
    .execute(pool)
    .await?;

    let host_ids = [ip_id];
    let empty: [Uuid; 0] = [];
    let scopes = HostScopeIds {
        host_ids: &host_ids,
        site_ids: &empty,
        tenant_ids: &empty,
        role_ids: &empty,
    };

    let mut connection = pool.acquire().await?;
    let profiles =
        monitoring_persistence::fetch_profile_assignments_for_hosts(&mut connection, scopes)
            .await?;
    drop(connection);

    let ip_profiles = profiles
        .iter()
        .filter(|assignment| assignment.scope_type == "ip_address")
        .collect::<Vec<_>>();
    assert_eq!(ip_profiles.len(), 1);
    assert_eq!(ip_profiles[0].scope_id, Some(ip_id));

    let queries =
        monitoring_persistence::fetch_query_source_assignments_for_hosts(pool, scopes).await?;
    assert_eq!(
        queries
            .iter()
            .filter(|assignment| assignment.scope_type == "ip_address"
                && assignment.scope_id == Some(ip_id))
            .count(),
        1
    );

    let alerts =
        monitoring_persistence::fetch_alert_source_assignments_for_hosts(pool, scopes).await?;
    assert_eq!(
        alerts
            .iter()
            .filter(|assignment| assignment.scope_type == "ip_address"
                && assignment.scope_id == Some(ip_id))
            .count(),
        1
    );

    let metric_sets =
        monitoring_persistence::fetch_metric_set_assignments_for_hosts(pool, scopes).await?;
    assert_eq!(
        metric_sets
            .iter()
            .filter(|assignment| assignment.scope_type == "ip_address"
                && assignment.scope_id == Some(ip_id))
            .count(),
        1
    );

    Ok(())
}
