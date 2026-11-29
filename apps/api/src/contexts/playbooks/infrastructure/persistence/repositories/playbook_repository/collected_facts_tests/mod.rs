//! In-crate database tests for the collected-facts ingest composition.
//!
//! Child-scan certification, the job-token binding and the ingest receipt are
//! playbook-owned, so these tests live next to that composition and certify
//! through the real `PlaybookChildScanAuthority`. They drive the inventory
//! library's public repository/DTO surface and observe the resulting SQL; the
//! fixtures below are the single owner of the test DDL.
//!
//! They are `#[ignore]`d because they need PostgreSQL: run them with
//! `make -C apps/api test` (or `cargo test --workspace -- --include-ignored`)
//! and `PIPING_DATABASE__URL` set.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::Barrier;
use uuid::Uuid;

use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::native::collected_facts_repository::{
    CollectedFactsCollectionOutcome, CollectedFactsCollectionReason,
    CollectedFactsCollectionStatus, CollectedFactsGroupStatus,
};
use piping_inventory_domain::inventory::infrastructure::persistence::{
    CollectedDiskFacts, CollectedFactsIngestRequest, CollectedFactsIngestResponse,
    CollectedFactsInventoryKind, CollectedFactsWritePolicy, CollectedHardwareFacts,
    CollectedInterfaceFacts, CollectedPlatformFacts, SqlxCollectedFactsRepository,
};

use super::{PlaybookChildScanAuthority, ingest_collected_facts_with_receipt};

mod ingestion_tests;
mod presence_tests;

/// Pool for the tests below, which are `#[ignore]`d because they need a
/// database. Absent configuration is a failure, not a skip: returning
/// `None` here made every one of them report success while asserting
/// nothing, which is exactly how a suite stops being evidence.
pub(super) async fn test_pool() -> PgPool {
    let database_url = std::env::var("PIPING_DATABASE__URL").expect(
        "these tests are #[ignore]d because they need PostgreSQL; run them with \
         PIPING_DATABASE__URL set (coverage:backend does, `make run-up` does locally)",
    );
    PgPoolOptions::new()
        .max_connections(6)
        .connect(&database_url)
        .await
        .expect("connect to test PostgreSQL")
}

pub(super) async fn create_test_schema(pool: &PgPool) -> String {
    let schema = format!("collected_facts_{}", Uuid::now_v7().simple());
    let mut query = sqlx::QueryBuilder::<Postgres>::new("CREATE SCHEMA ");
    query.push(&schema);
    query
        .build()
        .execute(pool)
        .await
        .expect("create test schema");
    schema
}

async fn create_platform_table(pool: &PgPool, schema: &str) {
    let mut query = sqlx::QueryBuilder::<Postgres>::new("CREATE TABLE ");
    query.push(schema).push(
        r#".dcim_platform (
            id uuid PRIMARY KEY,
            custom_field_data jsonb NOT NULL,
            name varchar(100) NOT NULL,
            slug varchar(100) NOT NULL,
            description varchar(200) NOT NULL,
            manufacturer_id uuid,
            level integer NOT NULL,
            lft integer NOT NULL,
            rght integer NOT NULL,
            tree_id integer NOT NULL,
            comments text NOT NULL,
            CONSTRAINT dcim_platform_manufacturer_name
                UNIQUE (manufacturer_id, name),
            CONSTRAINT dcim_platform_manufacturer_slug
                UNIQUE (manufacturer_id, slug)
        )
        "#,
    );
    query
        .build()
        .execute(pool)
        .await
        .expect("create platform test table");
    let mut query = sqlx::QueryBuilder::<Postgres>::new("CREATE UNIQUE INDEX dcim_platform_name_");
    query
        .push(schema)
        .push(" ON ")
        .push(schema)
        .push(".dcim_platform (name) WHERE manufacturer_id IS NULL");
    query
        .build()
        .execute(pool)
        .await
        .expect("create platform name index");
    let mut query = sqlx::QueryBuilder::<Postgres>::new("CREATE UNIQUE INDEX dcim_platform_slug_");
    query
        .push(schema)
        .push(" ON ")
        .push(schema)
        .push(".dcim_platform (slug) WHERE manufacturer_id IS NULL");
    query
        .build()
        .execute(pool)
        .await
        .expect("create platform slug index");
}

async fn set_search_path(tx: &mut Transaction<'_, Postgres>, schema: &str) {
    sqlx::query("SELECT set_config('search_path', $1, true)")
        .bind(schema)
        .execute(&mut **tx)
        .await
        .expect("set test search path");
}

pub(super) async fn drop_test_schema(pool: &PgPool, schema: &str) {
    let mut query = sqlx::QueryBuilder::<Postgres>::new("DROP SCHEMA ");
    query.push(schema).push(" CASCADE");
    query.build().execute(pool).await.expect("drop test schema");
}

fn platform(name: &str, slug: &str) -> CollectedPlatformFacts {
    CollectedPlatformFacts {
        name: Some(name.to_string()),
        slug: Some(slug.to_string()),
    }
}

async fn wait_for_transaction_lock(pool: &PgPool, application_name: &str) -> bool {
    for _ in 0..200 {
        let waiting = sqlx::query_scalar::<_, bool>(
            r#"
            SELECT EXISTS (
                SELECT 1
                FROM pg_stat_activity
                WHERE application_name = $1
                  AND wait_event_type = 'Lock'
            )
            "#,
        )
        .bind(application_name)
        .fetch_one(pool)
        .await
        .expect("inspect resolver wait state");
        if waiting {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

fn group_status(
    response: &CollectedFactsIngestResponse,
    group: &str,
) -> Option<(CollectedFactsGroupStatus, Option<String>)> {
    response
        .groups
        .iter()
        .find(|outcome| outcome.group == group)
        .map(|outcome| (outcome.write.status, outcome.write.reason.clone()))
}

/// A write policy with every group disabled except the one under test.
pub(super) fn write_only(group: &str) -> CollectedFactsWritePolicy {
    let mut policy = CollectedFactsWritePolicy {
        write_platform: false,
        write_device_type: false,
        write_serial: false,
        write_resources: false,
        write_interfaces: false,
        write_ip_addresses: false,
        write_mac_addresses: false,
        write_virtual_disks: false,
        write_ansible_custom_fields: false,
    };
    match group {
        "platform" => policy.write_platform = true,
        "device_type" => policy.write_device_type = true,
        "serial" => policy.write_serial = true,
        "resources" => policy.write_resources = true,
        "interfaces" => policy.write_interfaces = true,
        "virtual_disks" => policy.write_virtual_disks = true,
        "ansible" => policy.write_ansible_custom_fields = true,
        other => unreachable!("unknown collected-facts group {other}"),
    }
    policy
}

pub(super) async fn create_collected_facts_tables(pool: &PgPool, schema: &str) {
    for statement in [
        format!(
            "CREATE TABLE {schema}.dcim_device (
                id uuid PRIMARY KEY,
                platform_id uuid,
                device_type_id uuid,
                serial varchar(50),
                local_context_data jsonb,
                primary_ip4_id uuid
            )"
        ),
        format!(
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../crates/inventory-domain/tests/fixtures/collected_facts/ledger.sql"
            )),
            schema = schema
        ),
        format!(
            "CREATE FUNCTION {schema}.dcim_acquire_hardware_graph()
             RETURNS void LANGUAGE sql AS 'SELECT 1'"
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(pool)
            .await
            .expect("create collected facts test object");
    }
}

pub(super) async fn create_virtualization_tables(pool: &PgPool, schema: &str) {
    for statement in [
        format!(
            "CREATE TABLE {schema}.virtualization_virtualmachine (
                id uuid PRIMARY KEY,
                platform_id uuid,
                serial varchar(50),
                vcpus numeric(6,2),
                memory integer,
                disk integer,
                local_context_data jsonb,
                primary_ip4_id uuid
            )"
        ),
        format!(
            "CREATE TABLE {schema}.virtualization_virtualdisk (
                id uuid PRIMARY KEY,
                custom_field_data jsonb NOT NULL,
                name varchar(64) NOT NULL,
                description varchar(200) NOT NULL,
                size integer NOT NULL CHECK (size >= 0),
                virtual_machine_id uuid NOT NULL,
                CONSTRAINT virtualization_virtualdisk_unique_virtual_machine_name
                    UNIQUE (virtual_machine_id, name)
            )"
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(pool)
            .await
            .expect("create virtualization test object");
    }
}

pub(super) async fn scoped_pool(schema: &str) -> PgPool {
    scoped_pool_with_application_name(schema, None).await
}

/// Same pool, with a fixed `application_name` a concurrent test can observe
/// in `pg_stat_activity` while the connection waits on a lock.
pub(super) async fn scoped_pool_named(schema: &str, application_name: &str) -> PgPool {
    scoped_pool_with_application_name(schema, Some(application_name)).await
}

async fn scoped_pool_with_application_name(schema: &str, application_name: Option<&str>) -> PgPool {
    let url = std::env::var("PIPING_DATABASE__URL").expect("database url");
    let scoped_schema = schema.to_string();
    let scoped_name = application_name.map(str::to_string);
    PgPoolOptions::new()
        .max_connections(2)
        .after_connect(move |connection, _| {
            let schema = scoped_schema.clone();
            let name = scoped_name.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
                    .execute(&mut *connection)
                    .await?;
                if let Some(name) = name {
                    sqlx::query("SELECT set_config('application_name', $1, false)")
                        .bind(name)
                        .execute(&mut *connection)
                        .await?;
                }
                Ok(())
            })
        })
        .connect(&url)
        .await
        .expect("connect scoped collected-facts pool")
}

pub(super) async fn create_interface_tables(pool: &PgPool, schema: &str) {
    for statement in [
        format!(
            "CREATE TABLE {schema}.inventory_content_type (
                id uuid PRIMARY KEY,
                app_label text NOT NULL,
                model text NOT NULL
            )"
        ),
        format!(
            "CREATE TABLE {schema}.dcim_interface (
                id uuid PRIMARY KEY,
                custom_field_data jsonb NOT NULL DEFAULT '{{}}'::jsonb,
                name varchar(64) NOT NULL,
                label text NOT NULL DEFAULT '',
                description text NOT NULL DEFAULT '',
                mark_connected boolean NOT NULL DEFAULT false,
                enabled boolean NOT NULL DEFAULT true,
                _name varchar(64) NOT NULL,
                type varchar(50) NOT NULL DEFAULT 'other',
                mgmt_only boolean NOT NULL DEFAULT false,
                device_id uuid NOT NULL,
                mtu integer,
                primary_mac_address_id uuid,
                CONSTRAINT dcim_interface_unique_device_name UNIQUE (device_id, name)
            )"
        ),
        format!(
            "CREATE TABLE {schema}.virtualization_vminterface (
                id uuid PRIMARY KEY,
                custom_field_data jsonb NOT NULL DEFAULT '{{}}'::jsonb,
                enabled boolean NOT NULL DEFAULT true,
                mtu integer,
                name varchar(64) NOT NULL,
                _name varchar(64) NOT NULL,
                description text NOT NULL DEFAULT '',
                virtual_machine_id uuid NOT NULL,
                primary_mac_address_id uuid,
                CONSTRAINT virtualization_vminterface_unique_virtual_machine_name
                    UNIQUE (virtual_machine_id, name)
            )"
        ),
        format!(
            "CREATE TABLE {schema}.ipam_ipaddress (
                id uuid PRIMARY KEY,
                custom_field_data jsonb NOT NULL DEFAULT '{{}}'::jsonb,
                address inet NOT NULL,
                status text NOT NULL,
                role text,
                assigned_object_id uuid,
                dns_name text NOT NULL DEFAULT '',
                description text NOT NULL DEFAULT '',
                assigned_object_type_id uuid,
                comments text NOT NULL DEFAULT ''
            )"
        ),
        format!(
            "CREATE TABLE {schema}.dcim_macaddress (
                id uuid PRIMARY KEY,
                custom_field_data jsonb NOT NULL DEFAULT '{{}}'::jsonb,
                mac_address macaddr NOT NULL,
                assigned_object_type_id uuid,
                assigned_object_id uuid,
                description text NOT NULL DEFAULT '',
                comments text NOT NULL DEFAULT ''
            )"
        ),
        format!(
            "INSERT INTO {schema}.inventory_content_type (id, app_label, model) VALUES
                (uuidv7(), 'dcim', 'interface'),
                (uuidv7(), 'virtualization', 'vminterface')"
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(pool)
            .await
            .expect("create interface test object");
    }
}

pub(super) async fn create_job_token_tables(pool: &PgPool, schema: &str) {
    for statement in [
        // `launch_spec` and `requested_by_user_id` are nullable because the
        // real `PlaybookChildScanAuthority` reads them: a group without a
        // launch snapshot or principal is simply not certified, not an error.
        format!(
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../crates/inventory-domain/tests/fixtures/collected_facts/run_group.sql"
            )),
            schema = schema
        ),
        format!(
            "CREATE TABLE {schema}.playbook_project_revision (project_id uuid, revision_id uuid, tree_sha256 text, entries jsonb, PRIMARY KEY(project_id, revision_id))"
        ),
        format!(
            "CREATE TABLE {schema}.playbook_run_event (id uuid PRIMARY KEY DEFAULT uuidv7(), run_group_id uuid NOT NULL, run_id uuid, host text, event_sequence bigint NOT NULL, event_kind text NOT NULL, event_type text NOT NULL, message text, payload jsonb NOT NULL DEFAULT '{{}}', server_verified_ingest boolean NOT NULL DEFAULT false, created_at timestamptz NOT NULL DEFAULT now())"
        ),
        format!(
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../crates/inventory-domain/tests/fixtures/collected_facts/run.sql"
            )),
            schema = schema
        ),
        format!(
            "CREATE TABLE {schema}.playbook_job_token (
                id uuid PRIMARY KEY,
                run_id uuid NOT NULL,
                target_kind text NOT NULL,
                target_id uuid NOT NULL,
                source_kind text NOT NULL,
                source_id uuid NOT NULL,
                status text NOT NULL,
                revoked_at timestamp with time zone,
                expires_at timestamp with time zone NOT NULL,
                metadata jsonb NOT NULL
            )"
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(pool)
            .await
            .expect("create job token test object");
    }
}

async fn register_historical_source(
    pool: &PgPool,
    group_id: Uuid,
    run_id: Uuid,
    target_id: Uuid,
    kind: CollectedFactsInventoryKind,
    inventory_id: Uuid,
) {
    sqlx::query("INSERT INTO playbook_run_group (id) VALUES ($1)")
        .bind(group_id)
        .execute(pool)
        .await
        .expect("insert historical run group");
    sqlx::query("INSERT INTO playbook_run (id, run_group_id, target_kind, target_id, source_kind, source_id) VALUES ($1, $2, 'connection_target', $3, $4, $5)")
        .bind(run_id)
        .bind(group_id)
        .bind(target_id)
        .bind(kind.as_token())
        .bind(inventory_id)
        .execute(pool)
        .await
        .expect("insert historical host run");
}

fn observation_time(offset_seconds: i64) -> DateTime<Utc> {
    let base = Utc::now().timestamp() - 3600;
    DateTime::<Utc>::from_timestamp(base + offset_seconds, 0)
        .expect("whole-second observation time")
}

async fn collected_facts_device_fixture() -> (PgPool, PgPool, String, Uuid) {
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_collected_facts_tables(&pool, &schema).await;
    create_interface_tables(&pool, &schema).await;
    create_job_token_tables(&pool, &schema).await;
    let scoped = scoped_pool(&schema).await;
    let device_id = Uuid::now_v7();
    sqlx::query("INSERT INTO dcim_device (id) VALUES ($1)")
        .bind(device_id)
        .execute(&scoped)
        .await
        .expect("insert device");
    (pool, scoped, schema, device_id)
}

fn interface_facts(
    name: &str,
    mac: Option<&str>,
    label: Option<&str>,
    ipv4: Option<&str>,
) -> CollectedInterfaceFacts {
    CollectedInterfaceFacts {
        name: name.to_string(),
        mac: mac.map(ToOwned::to_owned),
        label: label.map(ToOwned::to_owned),
        addresses: ipv4.into_iter().map(ToOwned::to_owned).collect(),
        ..Default::default()
    }
}

fn device_ingest_request(
    device_id: Uuid,
    run_group_id: Uuid,
    observed_at: DateTime<Utc>,
    interfaces: Vec<CollectedInterfaceFacts>,
    serial: Option<&str>,
) -> CollectedFactsIngestRequest {
    CollectedFactsIngestRequest {
        run_group_id,
        run_id: run_group_id,
        connection_target_id: run_group_id,
        inventory_kind: CollectedFactsInventoryKind::Device,
        inventory_id: device_id,
        target_name: Some("host".to_string()),
        platform: None,
        hardware: serial.map(|serial| CollectedHardwareFacts {
            serial: Some(serial.to_string()),
            ..Default::default()
        }),
        interfaces: Some(interfaces),
        virtual_disks: None,
        write_policy: CollectedFactsWritePolicy::default(),
        collection: HashMap::new(),
        observed_at: Some(observed_at),
        raw_facts: None,
    }
}

async fn register_device_source(pool: &PgPool, run_group: Uuid, device_id: Uuid) {
    register_historical_source(
        pool,
        run_group,
        run_group,
        run_group,
        CollectedFactsInventoryKind::Device,
        device_id,
    )
    .await;
}

fn device_interface_request(
    device_id: Uuid,
    run_group_id: Uuid,
    addresses: &[&str],
) -> CollectedFactsIngestRequest {
    CollectedFactsIngestRequest {
        run_group_id,
        run_id: Uuid::now_v7(),
        connection_target_id: Uuid::now_v7(),
        inventory_kind: CollectedFactsInventoryKind::Device,
        inventory_id: device_id,
        target_name: None,
        platform: None,
        hardware: None,
        interfaces: Some(vec![CollectedInterfaceFacts {
            name: "eth0".to_string(),
            label: Some("eth0".to_string()),
            description: None,
            interface_type: None,
            enabled: Some(true),
            mtu: Some(1500),
            mac: Some("02:00:00:00:00:10".to_string()),
            addresses: addresses.iter().map(|value| value.to_string()).collect(),
        }]),
        virtual_disks: None,
        write_policy: CollectedFactsWritePolicy::default(),
        collection: HashMap::new(),
        observed_at: None,
        raw_facts: None,
    }
}

async fn stored_addresses(pool: &PgPool, device_id: Uuid) -> Vec<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT address::text FROM ipam_ipaddress
         WHERE assigned_object_id = (SELECT id FROM dcim_interface WHERE device_id = $1)
         ORDER BY address",
    )
    .bind(device_id)
    .fetch_all(pool)
    .await
    .expect("read stored interface addresses")
}

async fn assert_unassigned_address_rejected(stale: bool) {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let ip_id = Uuid::now_v7();
    let run_group = Uuid::now_v7();
    let recorded_at = observation_time(20);
    sqlx::query("INSERT INTO ipam_ipaddress (id, address, status, description) VALUES ($1, '10.0.0.5/24', 'active', 'manual')")
        .bind(ip_id).execute(&scoped).await.expect("insert unassigned address");
    if stale {
        register_device_source(&scoped, run_group, device_id).await;
        sqlx::query("INSERT INTO inventory_collected_field (inventory_kind, inventory_id, field_key, source_kind, source_id, observed_at, observed_value, absent) VALUES ('device', $1, $2, 'run_group', $3, $4, $5, false)")
            .bind(device_id).bind(format!("ip.{ip_id}.address"))
            .bind(run_group).bind(recorded_at).bind(json!("10.0.0.5/24"))
            .execute(&scoped).await.expect("seed address provenance");
    }
    let response =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority))
            .ingest(device_ingest_request(
                device_id,
                run_group,
                recorded_at - chrono::Duration::seconds(10),
                vec![interface_facts("eth0", None, None, Some("10.0.0.5/24"))],
                None,
            ))
            .await
            .expect("ingest unassigned address");
    let group = response
        .groups
        .iter()
        .find(|group| group.group == "ip_addresses")
        .expect("IP group");
    assert_eq!(response.ip_address_count, 0);
    assert_eq!(
        (group.write.status, group.write.updated, group.write.skipped),
        (CollectedFactsGroupStatus::Skipped, 0, 1)
    );
    assert_eq!(
        group.write.reason.as_deref(),
        Some(if stale { "stale" } else { "manual_override" })
    );
    let (assigned, address, description): (Option<Uuid>, String, String) = sqlx::query_as(
        "SELECT assigned_object_id, address::text, description FROM ipam_ipaddress WHERE id = $1",
    )
    .bind(ip_id)
    .fetch_one(&scoped)
    .await
    .expect("read unassigned address");
    assert_eq!(
        (assigned, address.as_str(), description.as_str()),
        (None, "10.0.0.5/24", "manual")
    );
    let primary: Option<Uuid> =
        sqlx::query_scalar("SELECT primary_ip4_id FROM dcim_device WHERE id = $1")
            .bind(device_id)
            .fetch_one(&scoped)
            .await
            .expect("read primary");
    assert_eq!(primary, None);
    let ledger: Vec<(Value, DateTime<Utc>)> = sqlx::query_as(
        "SELECT observed_value, observed_at FROM inventory_collected_field WHERE inventory_id = $1 AND field_key = $2",
    ).bind(device_id).bind(format!("ip.{ip_id}.address"))
        .fetch_all(&scoped).await.expect("read address ledger");
    assert_eq!(
        ledger,
        if stale {
            vec![(json!("10.0.0.5/24"), recorded_at)]
        } else {
            vec![]
        }
    );
    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}
