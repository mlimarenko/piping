//! Real-PostgreSQL proof for the provisioning discovery path.
//!
//! Activating a policy must create bindings for inventory objects that already
//! exist, and a later inventory insert must create its first binding without
//! any Zabbix call. A pre-seeded binding test does not cover either case.

mod common;

use piping_monitoring::application::provisioning as service;
use piping_monitoring::domain::provisioning::PolicySpec;
use uuid::Uuid;

struct Fixture {
    site_id: Uuid,
    other_site_id: Uuid,
    role_id: Uuid,
    device_type_id: Uuid,
}

async fn migrate() -> Result<sqlx::PgPool, Box<dyn std::error::Error + Send + Sync>> {
    let pool = common::build_test_db_pool().await?;
    piping_backend::storage::database::migrations::run_migrations(&pool)
        .await
        .map_err(|error| format!("run migrations: {error}"))?;
    Ok(pool)
}

async fn seed_fixture(
    pool: &sqlx::PgPool,
) -> Result<Fixture, Box<dyn std::error::Error + Send + Sync>> {
    let run = Uuid::now_v7().simple().to_string();
    let site_id = Uuid::now_v7();
    let other_site_id = Uuid::now_v7();
    for (id, name) in [(site_id, "site-a"), (other_site_id, "site-b")] {
        let slug = format!("provisioning-{run}-{name}");
        sqlx::query(
            r#"
            INSERT INTO dcim_site
                (id, name, slug, status, facility, description, physical_address,
                 shipping_address, comments, custom_field_data, tags)
            VALUES ($1, $2, $3, 'active', '', '', '', '', '', '{}'::jsonb, '{}'::text[])
            "#,
        )
        .bind(id)
        .bind(format!("Provisioning {run} {name}"))
        .bind(slug)
        .execute(pool)
        .await?;
    }
    let role_id = Uuid::now_v7();
    sqlx::query(
        r#"
        INSERT INTO dcim_devicerole
            (id, name, slug, color, vm_role, description, level, lft, rght, tree_id,
             comments, custom_field_data, tags)
        VALUES ($1, $2, $3, '9e9e9e', false, '', 0, 0, 0, 0, '', '{}'::jsonb, '{}'::text[])
        "#,
    )
    .bind(role_id)
    .bind(format!("Provisioning role {run}"))
    .bind(format!("provisioning-role-{run}"))
    .execute(pool)
    .await?;
    let manufacturer_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_manufacturer (id, name, slug, description, comments, custom_field_data, tags)
         VALUES ($1, $2, $3, '', '', '{}'::jsonb, '{}'::text[])",
    )
    .bind(manufacturer_id)
    .bind(format!("Provisioning vendor {run}"))
    .bind(format!("provisioning-vendor-{run}"))
    .execute(pool)
    .await?;
    let device_type_id = Uuid::now_v7();
    sqlx::query(
        r#"
        INSERT INTO dcim_devicetype
            (id, model, slug, part_number, u_height, is_full_depth, front_image, rear_image,
             comments, manufacturer_id, description, console_port_template_count,
             console_server_port_template_count, power_port_template_count,
             power_outlet_template_count, interface_template_count, front_port_template_count,
             rear_port_template_count, device_bay_template_count, module_bay_template_count,
             inventory_item_template_count, exclude_from_utilization, device_count,
             custom_field_data, tags)
        VALUES ($1, $2, $3, '', 1, true, '', '', '', $4, '', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                false, 0, '{}'::jsonb, '{}'::text[])
        "#,
    )
    .bind(device_type_id)
    .bind(format!("Provisioning model {run}"))
    .bind(format!("provisioning-model-{run}"))
    .bind(manufacturer_id)
    .execute(pool)
    .await?;
    Ok(Fixture {
        site_id,
        other_site_id,
        role_id,
        device_type_id,
    })
}

async fn insert_device(
    pool: &sqlx::PgPool,
    fixture: &Fixture,
    site_id: Uuid,
    name: &str,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let id = Uuid::now_v7();
    sqlx::query(
        r#"
        INSERT INTO dcim_device
            (id, name, serial, status, comments, role_id, device_type_id, site_id,
             description, console_port_count, console_server_port_count, power_port_count,
             power_outlet_count, interface_count, front_port_count, rear_port_count,
             device_bay_count, module_bay_count, inventory_item_count, custom_field_data, tags)
        VALUES ($1, $2, '', 'active', '', $3, $4, $5, '', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, '{}'::jsonb, '{}'::text[])
        "#,
    )
    .bind(id)
    .bind(name)
    .bind(fixture.role_id)
    .bind(fixture.device_type_id)
    .bind(site_id)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn binding_count(
    pool: &sqlx::PgPool,
    source_id: Uuid,
    object_id: Uuid,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM monitoring_host_binding WHERE query_source_id = $1 AND object_id = $2",
    )
    .bind(source_id)
    .bind(object_id)
    .fetch_one(pool)
    .await
}

async fn pending_work_count(
    pool: &sqlx::PgPool,
    source_id: Uuid,
    object_id: Uuid,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        r#"
        SELECT count(*) FROM monitoring_provisioning_work w
        JOIN monitoring_host_binding b ON b.id = w.binding_id
        WHERE b.query_source_id = $1 AND b.object_id = $2
          AND w.state IN ('pending', 'leased', 'failed', 'uncertain')
        "#,
    )
    .bind(source_id)
    .bind(object_id)
    .fetch_one(pool)
    .await
}

#[tokio::test]
#[ignore = "requires database (run with local dev Postgres)"]
async fn activation_and_inventory_insert_create_first_bindings()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let pool = migrate().await?;
    let fixture = seed_fixture(&pool).await?;
    let run = Uuid::now_v7().simple().to_string();
    let source_id = Uuid::now_v7();
    let secret_id = Uuid::now_v7();
    sqlx::query(
        r#"
        INSERT INTO monitoring_query_source
            (id, name, slug, query_url, timeout_ms, enabled, source_type, options)
        VALUES ($1, $2, $3, 'https://zabbix.example/api_jsonrpc.php', 3000, true, 'zabbix', '{}'::jsonb)
        "#,
    )
    .bind(source_id)
    .bind(format!("Provisioning source {run}"))
    .bind(format!("provisioning-source-{run}"))
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO secrets_variable (id, key, kind) VALUES ($1, $2, 'named')")
        .bind(secret_id)
        .bind(format!("provisioning-secret-{run}"))
        .execute(&pool)
        .await?;
    sqlx::query(
        r#"
        INSERT INTO monitoring_zabbix_catalog
            (query_source_id, api_version, groups, templates, proxies, proxy_groups)
        VALUES ($1, '7.0.0', '[{"id":"2","name":"Linux"}]'::jsonb, '[]'::jsonb,
                '[]'::jsonb, '[]'::jsonb)
        "#,
    )
    .bind(source_id)
    .execute(&pool)
    .await?;

    let existing = insert_device(
        &pool,
        &fixture,
        fixture.site_id,
        "existing-before-activation",
    )
    .await?;
    let outside = insert_device(&pool, &fixture, fixture.other_site_id, "outside-policy").await?;

    let spec: PolicySpec = serde_json::from_value(serde_json::json!({
        "display_name_template": "{name}",
        "groups": {"add": ["2"]},
        "interfaces": [{"role":"agent","use_ip":true,"port":10050}]
    }))?;
    let policy = service::create_policy(
        &pool,
        service::PolicyInput {
            query_source_id: source_id,
            scope_type: "site".to_string(),
            scope_id: Some(fixture.site_id),
            name: Some(format!("Provisioning policy {run}")),
            enabled: true,
            spec,
        },
    )
    .await?;
    service::set_writer_credential(&pool, source_id, Some(secret_id)).await?;
    service::activate_policy(&pool, policy.id, policy.revision, true).await?;

    let sweep = service::discovery_sweep(&pool).await?;
    assert!(
        sweep.created >= 1,
        "activation must bind existing matching objects"
    );
    assert_eq!(binding_count(&pool, source_id, existing).await?, 1);
    assert_eq!(binding_count(&pool, source_id, outside).await?, 0);
    assert_eq!(pending_work_count(&pool, source_id, existing).await?, 1);

    let new_device = insert_device(
        &pool,
        &fixture,
        fixture.site_id,
        "inserted-after-activation",
    )
    .await?;
    let sweep = service::discovery_sweep(&pool).await?;
    assert!(
        sweep.created >= 1,
        "inventory insert must bind the new object"
    );
    assert_eq!(binding_count(&pool, source_id, new_device).await?, 1);
    assert_eq!(pending_work_count(&pool, source_id, new_device).await?, 1);

    // No Zabbix was contacted: the test only wrote inventory/policy rows and ran
    // the local discovery sweep. Bindings carry no hostid until reconcile.
    let hostid: Option<String> = sqlx::query_scalar(
        "SELECT zabbix_hostid FROM monitoring_host_binding WHERE query_source_id = $1 AND object_id = $2",
    )
    .bind(source_id)
    .bind(new_device)
    .fetch_one(&pool)
    .await?;
    assert!(hostid.is_none());
    let vm = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO virtualization_virtualmachine
         (id, name, custom_field_data, status, comments, description,
          interface_count, virtual_disk_count, serial, start_on_boot, site_id, role_id)
         VALUES ($1, $2, '{}', 'active', '', '', 0, 0, '', 'inherit', $3, $4)",
    )
    .bind(vm)
    .bind(format!("provisioning-vm-{run}"))
    .bind(fixture.site_id)
    .bind(fixture.role_id)
    .execute(&pool)
    .await?;
    service::discovery_sweep(&pool).await?;
    assert_eq!(binding_count(&pool, source_id, vm).await?, 1);
    assert_eq!(pending_work_count(&pool, source_id, vm).await?, 1);
    service::discovery_sweep(&pool).await?;
    assert_eq!(binding_count(&pool, source_id, vm).await?, 1);
    sqlx::query(
        "UPDATE monitoring_host_binding SET retired_at = now(), state = 'retired'
         WHERE query_source_id = $1 AND object_id = $2",
    )
    .bind(source_id)
    .bind(new_device)
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE dcim_device SET name = name || '-renamed' WHERE id = $1")
        .bind(new_device)
        .execute(&pool)
        .await?;
    service::discovery_sweep(&pool).await?;
    assert_eq!(
        binding_count(&pool, source_id, new_device).await?,
        1,
        "retirement must not be undone by automatic rediscovery of the same inventory object",
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires database (run with local dev Postgres)"]
async fn no_writer_policy_creates_no_binding()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let pool = migrate().await?;
    let fixture = seed_fixture(&pool).await?;
    let run = Uuid::now_v7().simple().to_string();
    let source_id = Uuid::now_v7();
    sqlx::query(
        r#"
        INSERT INTO monitoring_query_source
            (id, name, slug, query_url, timeout_ms, enabled, source_type, options)
        VALUES ($1, $2, $3, 'https://zabbix.example/api_jsonrpc.php', 3000, true, 'zabbix', '{}'::jsonb)
        "#,
    )
    .bind(source_id)
    .bind(format!("Provisioning source {run}"))
    .bind(format!("provisioning-source-{run}"))
    .execute(&pool)
    .await?;
    let device = insert_device(&pool, &fixture, fixture.site_id, "inactive-policy-object").await?;
    let spec: PolicySpec = serde_json::from_value(serde_json::json!({
        "display_name_template": "{name}",
        "groups": {"add": ["2"]}
    }))?;
    service::create_policy(
        &pool,
        service::PolicyInput {
            query_source_id: source_id,
            scope_type: "site".to_string(),
            scope_id: Some(fixture.site_id),
            name: Some(format!("Inactive provisioning policy {run}")),
            enabled: true,
            spec,
        },
    )
    .await?;
    let sweep = service::discovery_sweep(&pool).await?;
    assert_eq!(sweep.created, 0);
    assert_eq!(binding_count(&pool, source_id, device).await?, 0);
    Ok(())
}
