mod common;

use chrono::{Duration, Utc};
use piping_monitoring::application::latest_scalar::{
    LatestScalar, ScalarKey, generation, write,
};
use sqlx::PgPool;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

async fn visible_count(pool: &PgPool, host: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM monitoring_latest_scalar s JOIN monitoring_search_generation g ON g.singleton AND s.generation = g.generation WHERE s.device_id = $1 AND s.expires_at > now()")
        .bind(host).fetch_one(pool).await
}

#[tokio::test]
#[ignore = "requires PostgreSQL with the application migrations"]
async fn projection_vm_replacement_and_delete_do_not_touch_device() -> TestResult {
    let pool = common::build_test_db_pool().await?;
    piping_backend::storage::database::migrations::run_migrations(&pool).await?;
    let (device, _) = common::seed_device(&pool, "scalar-vm-device").await?;
    let vm = Uuid::now_v7();
    let source = Uuid::now_v7();
    let metric = Uuid::now_v7();
    let suffix = Uuid::now_v7().simple().to_string();
    sqlx::query("INSERT INTO virtualization_virtualmachine (id,custom_field_data,name,status,comments,description,interface_count,virtual_disk_count,serial,start_on_boot) VALUES ($1,'{}',$2,'active','','',0,0,'','inherit')")
        .bind(vm).bind(format!("scalar-vm-{suffix}")).execute(&pool).await?;
    sqlx::query("INSERT INTO monitoring_query_source (id,name,slug,query_url) VALUES ($1,$2,$2,'https://example.test/api/v1/query')")
        .bind(source).bind(format!("scalar-vm-source-{suffix}")).execute(&pool).await?;
    sqlx::query("INSERT INTO monitoring_metric_query (id,name,slug,query,default_show_in_list) VALUES ($1,$2,$2,'up',true)")
        .bind(metric).bind(format!("scalar-vm-metric-{suffix}")).execute(&pool).await?;
    let device_key = ScalarKey {
        device_id: Some(device),
        virtual_machine_id: None,
        metric_query_id: metric,
    };
    let vm_key = ScalarKey {
        device_id: None,
        virtual_machine_id: Some(vm),
        metric_query_id: metric,
    };
    let now = Utc::now();
    let scalar = |key, number| LatestScalar {
        key,
        query_source_id: source,
        value_type: "number",
        text_value: None,
        number_value: Some(number),
        boolean_value: None,
        label: None,
        observed_at: now,
        expires_at: now + Duration::minutes(1),
    };
    let g = generation(&pool).await?;
    assert!(
        write(
            &pool,
            g,
            Utc::now(),
            &[device_key.clone(), vm_key.clone()],
            &[
                scalar(device_key.clone(), 11.0),
                scalar(vm_key.clone(), 22.0)
            ]
        )
        .await?
    );
    assert!(
        write(
            &pool,
            g,
            Utc::now(),
            std::slice::from_ref(&vm_key),
            &[scalar(vm_key.clone(), 33.0)]
        )
        .await?
    );
    let rows: Vec<(Option<Uuid>, Option<Uuid>, f64)> = sqlx::query_as("SELECT device_id,virtual_machine_id,number_value FROM monitoring_latest_scalar WHERE metric_query_id=$1 ORDER BY number_value")
        .bind(metric).fetch_all(&pool).await?;
    assert_eq!(
        rows,
        vec![(Some(device), None, 11.0), (None, Some(vm), 33.0)]
    );
    assert!(write(&pool, g, Utc::now(), &[vm_key], &[]).await?);
    let rows: Vec<(Option<Uuid>, Option<Uuid>, f64)> = sqlx::query_as("SELECT device_id,virtual_machine_id,number_value FROM monitoring_latest_scalar WHERE metric_query_id=$1")
        .bind(metric).fetch_all(&pool).await?;
    assert_eq!(rows, vec![(Some(device), None, 11.0)]);
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL with the application migrations"]
async fn projection_replaces_successes_expires_and_cannot_revive_after_revoke() -> TestResult {
    let pool = common::build_test_db_pool().await?;
    piping_backend::storage::database::migrations::run_migrations(&pool).await?;
    let (host, _) = common::seed_device(&pool, "scalar").await?;
    let source = Uuid::now_v7();
    let first = Uuid::now_v7();
    let second = Uuid::now_v7();
    let suffix = Uuid::now_v7().simple().to_string();
    sqlx::query("INSERT INTO monitoring_query_source (id,name,slug,query_url) VALUES ($1,$2,$2,'https://example.test/api/v1/query')")
        .bind(source).bind(format!("scalar-{suffix}")).execute(&pool).await?;
    for (id, n) in [(first, "a"), (second, "b")] {
        sqlx::query("INSERT INTO monitoring_metric_query (id,name,slug,query,default_show_in_list) VALUES ($1,$2,$2,'up',true)")
            .bind(id).bind(format!("scalar-{suffix}-{n}")).execute(&pool).await?;
    }
    let assignment = Uuid::now_v7();
    sqlx::query("INSERT INTO monitoring_query_source_assignment (id,query_source_id,scope_type,scope_id) VALUES ($1,$2,'device',$3)")
        .bind(assignment).bind(source).bind(host).execute(&pool).await?;
    let keys = [first, second].map(|metric_query_id| ScalarKey {
        device_id: Some(host),
        virtual_machine_id: None,
        metric_query_id,
    });
    let now = Utc::now();
    let values = keys
        .iter()
        .map(|key| LatestScalar {
            key: key.clone(),
            query_source_id: source,
            value_type: "number",
            text_value: None,
            number_value: Some(42.5),
            boolean_value: None,
            label: Some("Load".into()),
            observed_at: now,
            expires_at: now + Duration::minutes(1),
        })
        .collect::<Vec<_>>();
    let g = generation(&pool).await?;
    assert!(write(&pool, g, Utc::now(), &keys, &values).await?);
    assert_eq!(visible_count(&pool, host).await?, 2);
    let actual: Vec<(f64, String)> = sqlx::query_as("SELECT number_value, label FROM monitoring_latest_scalar WHERE device_id=$1 ORDER BY metric_query_id").bind(host).fetch_all(&pool).await?;
    assert_eq!(actual, vec![(42.5, "Load".into()), (42.5, "Load".into())]);
    assert!(write(&pool, g, now - Duration::seconds(1), &keys, &[]).await?);
    assert_eq!(visible_count(&pool, host).await?, 2);

    // A failed source contributes no successful keys; it does not replace or refresh.
    assert!(write(&pool, g, Utc::now(), &[], &[]).await?);
    assert_eq!(visible_count(&pool, host).await?, 2);
    // A successful empty response removes the previous value for its pair.
    assert!(write(&pool, g, Utc::now(), &keys[..1], &[]).await?);
    assert_eq!(visible_count(&pool, host).await?, 1);
    sqlx::query("UPDATE monitoring_latest_scalar SET observed_at = now() - interval '2 minutes', expires_at = now() - interval '1 minute' WHERE device_id=$1")
        .bind(host).execute(&pool).await?;
    assert_eq!(visible_count(&pool, host).await?, 0);
    assert!(write(&pool, g, Utc::now(), &[], &[]).await?);
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM monitoring_latest_scalar WHERE device_id=$1")
            .bind(host)
            .fetch_one(&pool)
            .await?;
    assert_eq!(remaining, 0);

    assert!(write(&pool, g, Utc::now(), &keys, &values).await?);
    sqlx::query("UPDATE monitoring_query_source_assignment SET enabled=false WHERE id=$1")
        .bind(assignment)
        .execute(&pool)
        .await?;
    assert_eq!(visible_count(&pool, host).await?, 0);
    assert!(
        !write(&pool, g, Utc::now(), &keys, &values).await?,
        "old in-flight tick must not revive values"
    );
    let g = generation(&pool).await?;
    assert!(write(&pool, g, Utc::now(), &keys, &values).await?);
    sqlx::query("DELETE FROM monitoring_query_source_assignment WHERE id=$1")
        .bind(assignment)
        .execute(&pool)
        .await?;
    assert_eq!(visible_count(&pool, host).await?, 0);
    let g = generation(&pool).await?;
    assert!(write(&pool, g, Utc::now(), &keys, &values).await?);
    sqlx::query("UPDATE monitoring_metric_query SET enabled=false WHERE id=$1")
        .bind(first)
        .execute(&pool)
        .await?;
    assert_eq!(visible_count(&pool, host).await?, 0);
    let g = generation(&pool).await?;
    assert!(write(&pool, g, Utc::now(), &keys, &values).await?);
    sqlx::query("UPDATE monitoring_query_source SET enabled=false WHERE id=$1")
        .bind(source)
        .execute(&pool)
        .await?;
    assert_eq!(visible_count(&pool, host).await?, 0);
    let g = generation(&pool).await?;
    assert!(write(&pool, g, Utc::now(), &keys, &values).await?);
    sqlx::query("DELETE FROM monitoring_metric_query WHERE id=$1")
        .bind(first)
        .execute(&pool)
        .await?;
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM monitoring_latest_scalar WHERE metric_query_id=$1",
    )
    .bind(first)
    .fetch_one(&pool)
    .await?;
    assert_eq!(remaining, 0);
    let g = generation(&pool).await?;
    assert!(write(&pool, g, Utc::now(), &keys[1..], &values[1..]).await?);
    sqlx::query("DELETE FROM monitoring_query_source WHERE id=$1")
        .bind(source)
        .execute(&pool)
        .await?;
    assert_eq!(visible_count(&pool, host).await?, 0);
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM monitoring_latest_scalar WHERE device_id=$1")
            .bind(host)
            .fetch_one(&pool)
            .await?;
    assert_eq!(remaining, 0);
    let replacement_source = Uuid::now_v7();
    sqlx::query("INSERT INTO monitoring_query_source (id,name,slug,query_url) VALUES ($1,$2,$2,'https://example.test/api/v1/query')")
        .bind(replacement_source).bind(format!("scalar-replacement-{suffix}")).execute(&pool).await?;
    let mut replacement = values[1].clone();
    replacement.query_source_id = replacement_source;
    let g = generation(&pool).await?;
    assert!(write(&pool, g, Utc::now(), &keys[1..], &[replacement]).await?);
    sqlx::query("DELETE FROM dcim_device WHERE id=$1")
        .bind(host)
        .execute(&pool)
        .await?;
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM monitoring_latest_scalar WHERE device_id=$1")
            .bind(host)
            .fetch_one(&pool)
            .await?;
    assert_eq!(remaining, 0);
    sqlx::query("DELETE FROM monitoring_query_source WHERE id=$1")
        .bind(replacement_source)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM monitoring_metric_query WHERE id=$1")
        .bind(second)
        .execute(&pool)
        .await?;
    Ok(())
}
