//! Full native selector state must survive reads through the shared storage owner.
mod common;

use piping_inventory_domain::inventory::infrastructure::persistence::repositories::native::dataflow_repository::SqlxDataflowRepository;
use serde_json::json;
use sqlx::{Postgres, migrate::MigrateDatabase};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL 18"]
async fn selector_storage_preserves_builtin_modes_scope_ips_and_positions() -> TestResult {
    let mut url = url::Url::parse(&common::database_url())?;
    url.set_path(&format!("/selector_storage_{}", Uuid::now_v7().simple()));
    let url = url.to_string();
    Postgres::create_database(&url).await?;
    let pool = sqlx::PgPool::connect(&url).await?;
    let result = async {
        sqlx::migrate::Migrator::new(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("migrations")
                .as_path(),
        )
        .await?
        .run(&pool)
        .await?;
        let flow = Uuid::now_v7();
        let region = Uuid::now_v7();
        let ip = Uuid::now_v7();
        let tag = Uuid::now_v7();
        let builtin = Uuid::now_v7();
        let selected = Uuid::now_v7();
        let scoped = Uuid::now_v7();
        let mut tx = pool.begin().await?;
        sqlx::query("INSERT INTO inventory_dataflow (id, name) VALUES ($1, 'selector-storage')")
            .bind(flow)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO dcim_region (id, name, slug, description, comments, custom_field_data, lft, rght, tree_id, level) VALUES ($1, 'selector-region', 'selector-region', '', '', '{}', 1, 2, 1, 0)")
            .bind(region).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO ipam_ipaddress (id, address, status, dns_name, description, comments, custom_field_data) VALUES ($1, '192.0.2.1/32', 'active', '', '', '', '{}')")
            .bind(ip).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO inventory_tag (id, name, slug) VALUES ($1, 'selector-tag', 'selector-tag')")
            .bind(tag).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO inventory_dataflow_selector (id, dataflow_id, side, position, object_type) VALUES ($1, $2, 'source', 3, 'all')")
            .bind(builtin).bind(flow).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO inventory_dataflow_selector (id, dataflow_id, side, position, object_type, region_id, address_mode) VALUES ($1, $2, 'destination', 7, 'dcim.region', $3, 'selected')")
            .bind(selected).bind(flow).bind(region).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO inventory_dataflow_selector_ip (selector_id, ipaddress_id) VALUES ($1, $2)")
            .bind(selected).bind(ip).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO inventory_dataflow_selector (id, dataflow_id, side, position, object_type, tag_id, address_mode, tag_object_type) VALUES ($1, $2, 'destination', 11, 'extras.tag', $3, 'all', 'dcim.device')")
            .bind(scoped).bind(flow).bind(tag).execute(&mut *tx).await?;
        tx.commit().await?;

        let repository = SqlxDataflowRepository::new(pool.clone());
        let fetched = repository.get(flow).await?.ok_or("missing flow")?;
        assert_eq!(serde_json::to_value(&fetched.sources)?, json!([{
            "object_type": "all", "object_id": null,
            "address_mode": "default", "ipaddresses": []
        }]));
        assert_eq!(serde_json::to_value(&fetched.destinations)?, json!([
            {"object_type": "dcim.region", "object_id": region,
             "address_mode": "selected", "ipaddresses": [ip]},
            {"object_type": "extras.tag", "object_id": tag,
             "address_mode": "all", "ipaddresses": [], "tag_object_type": "dcim.device"}
        ]));
        let rows: Vec<(Uuid, i16)> = sqlx::query_as(
            "SELECT id, position FROM inventory_dataflow_selector WHERE dataflow_id = $1 ORDER BY position",
        ).bind(flow).fetch_all(&pool).await?;
        assert_eq!(rows, vec![(builtin, 3), (selected, 7), (scoped, 11)]);
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    }.await;
    pool.close().await;
    let cleanup = Postgres::force_drop_database(&url).await;
    result?;
    cleanup?;
    Ok(())
}
