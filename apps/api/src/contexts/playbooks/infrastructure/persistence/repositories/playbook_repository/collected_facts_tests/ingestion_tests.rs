//! Collected-facts ingest scenarios over the real playbook composition.

use super::*;

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn ingest_records_provenance_and_protects_manual_values_child_presence() {
    super::presence_tests::trusted_children_and_reappearance().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn ingest_records_provenance_and_protects_manual_values_child_scan_guards() {
    super::presence_tests::scan_and_authority_guards().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn ingest_records_provenance_and_protects_manual_values_prior_child_owner() {
    super::presence_tests::prior_owner_and_manual_guards().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn ingest_records_provenance_and_protects_manual_values_child_atomicity() {
    super::presence_tests::child_write_failure_is_atomic().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn ingest_records_provenance_and_protects_manual_values_omitted_observed_at() {
    super::presence_tests::omitted_observed_at_never_reconciles_absence().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn ingest_records_provenance_and_protects_manual_values() {
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_platform_table(&pool, &schema).await;
    create_collected_facts_tables(&pool, &schema).await;
    create_job_token_tables(&pool, &schema).await;

    let url = std::env::var("PIPING_DATABASE__URL").expect("database url");
    let scoped_schema = schema.clone();
    let scoped_pool = PgPoolOptions::new()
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
        .expect("connect scoped collected-facts pool");

    let device_id = Uuid::now_v7();
    sqlx::query("INSERT INTO dcim_device (id) VALUES ($1)")
        .bind(device_id)
        .execute(&scoped_pool)
        .await
        .expect("insert device");
    let run_group_id = Uuid::now_v7();
    let run_id = Uuid::now_v7();
    let target_id = Uuid::now_v7();
    register_historical_source(
        &scoped_pool,
        run_group_id,
        run_id,
        target_id,
        CollectedFactsInventoryKind::Device,
        device_id,
    )
    .await;
    let first_observed = DateTime::<Utc>::from_timestamp(Utc::now().timestamp(), 0)
        .expect("whole-second observation time");
    let request = |observed_at: DateTime<Utc>, serial: &str, platform_name: &str, slug: &str| {
        CollectedFactsIngestRequest {
            run_group_id,
            run_id,
            connection_target_id: target_id,
            inventory_kind: CollectedFactsInventoryKind::Device,
            inventory_id: device_id,
            target_name: Some("host".to_string()),
            platform: Some(platform(platform_name, slug)),
            hardware: Some(CollectedHardwareFacts {
                serial: Some(serial.to_string()),
                ..Default::default()
            }),
            interfaces: None,
            virtual_disks: None,
            write_policy: CollectedFactsWritePolicy::default(),
            collection: HashMap::new(),
            observed_at: Some(observed_at),
            raw_facts: Some(json!({"ansible_hostname": "host"})),
        }
    };
    let repository = SqlxCollectedFactsRepository::new(
        scoped_pool.clone(),
        Arc::new(PlaybookChildScanAuthority),
    );

    let first = repository
        .ingest(request(first_observed, "SER-1", "Debian 13", "debian-13"))
        .await
        .expect("first ingest");
    assert_eq!(first.observed_at, first_observed);
    assert_eq!(
        group_status(&first, "platform"),
        Some((CollectedFactsGroupStatus::Success, None))
    );
    assert_eq!(
        group_status(&first, "serial"),
        Some((CollectedFactsGroupStatus::Success, None))
    );
    assert_eq!(
        group_status(&first, "device_type"),
        Some((
            CollectedFactsGroupStatus::Skipped,
            Some("no_data".to_string())
        ))
    );
    assert_eq!(
        group_status(&first, "resources"),
        Some((
            CollectedFactsGroupStatus::Skipped,
            Some("not_applicable".to_string())
        ))
    );
    assert_eq!(
        group_status(&first, "interfaces"),
        Some((
            CollectedFactsGroupStatus::Skipped,
            Some("no_data".to_string())
        ))
    );
    assert_eq!(
        group_status(&first, "virtual_disks"),
        Some((
            CollectedFactsGroupStatus::Skipped,
            Some("not_applicable".to_string())
        ))
    );

    let (serial, platform_id): (String, Uuid) =
        sqlx::query_as("SELECT serial, platform_id FROM dcim_device WHERE id = $1")
            .bind(device_id)
            .fetch_one(&scoped_pool)
            .await
            .expect("read device after first ingest");
    assert_eq!(serial, "SER-1");

    let (source_kind, source_id, observed_at, observed_value): (
        String,
        Uuid,
        DateTime<Utc>,
        Value,
    ) = sqlx::query_as(
        r#"
        SELECT source_kind, source_id, observed_at, observed_value
        FROM inventory_collected_field
        WHERE inventory_kind = 'device' AND inventory_id = $1 AND field_key = 'serial'
        "#,
    )
    .bind(device_id)
    .fetch_one(&scoped_pool)
    .await
    .expect("read serial provenance");
    assert_eq!(source_kind, "run_group");
    assert_eq!(source_id, run_group_id);
    assert_eq!(observed_at, first_observed);
    assert_eq!(observed_value, json!("SER-1"));

    sqlx::query("UPDATE dcim_device SET serial = 'MANUAL' WHERE id = $1")
        .bind(device_id)
        .execute(&scoped_pool)
        .await
        .expect("simulate manual edit");
    sqlx::query(
        r#"
        UPDATE dcim_device
        SET local_context_data = jsonb_set(
            COALESCE(local_context_data, '{}'::jsonb), '{ansible}', '{"manual":true}'::jsonb, true
        )
        WHERE id = $1
        "#,
    )
    .bind(device_id)
    .execute(&scoped_pool)
    .await
    .expect("simulate manual ansible edit");
    let manual = repository
        .ingest(request(
            first_observed + chrono::Duration::seconds(60),
            "SER-2",
            "Debian 13",
            "debian-13",
        ))
        .await
        .expect("second ingest");
    assert_eq!(
        group_status(&manual, "serial"),
        Some((
            CollectedFactsGroupStatus::Skipped,
            Some("manual_override".to_string())
        ))
    );
    assert_eq!(
        group_status(&manual, "ansible"),
        Some((
            CollectedFactsGroupStatus::Skipped,
            Some("manual_override".to_string())
        ))
    );
    let stored_ansible: Value =
        sqlx::query_scalar("SELECT local_context_data->'ansible' FROM dcim_device WHERE id = $1")
            .bind(device_id)
            .fetch_one(&scoped_pool)
            .await
            .expect("read preserved ansible context");
    assert_eq!(stored_ansible, json!({"manual": true}));
    let serial: String = sqlx::query_scalar("SELECT serial FROM dcim_device WHERE id = $1")
        .bind(device_id)
        .fetch_one(&scoped_pool)
        .await
        .expect("read preserved serial");
    assert_eq!(serial, "MANUAL");

    let stale = repository
        .ingest(request(
            first_observed - chrono::Duration::seconds(60),
            "SER-3",
            "Debian 12",
            "debian-12",
        ))
        .await
        .expect("stale ingest");
    assert_eq!(
        group_status(&stale, "platform"),
        Some((
            CollectedFactsGroupStatus::Skipped,
            Some("stale".to_string())
        ))
    );
    let stored_platform: Uuid =
        sqlx::query_scalar("SELECT platform_id FROM dcim_device WHERE id = $1")
            .bind(device_id)
            .fetch_one(&scoped_pool)
            .await
            .expect("read preserved platform");
    assert_eq!(stored_platform, platform_id);

    scoped_pool.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn group_error_is_isolated_from_other_groups() {
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_platform_table(&pool, &schema).await;
    create_collected_facts_tables(&pool, &schema).await;
    create_job_token_tables(&pool, &schema).await;

    let url = std::env::var("PIPING_DATABASE__URL").expect("database url");
    let scoped_schema = schema.clone();
    let scoped_pool = PgPoolOptions::new()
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
        .expect("connect scoped collected-facts pool");

    let device_id = Uuid::now_v7();
    sqlx::query("INSERT INTO dcim_device (id) VALUES ($1)")
        .bind(device_id)
        .execute(&scoped_pool)
        .await
        .expect("insert device");
    // `dcim_manufacturer` is intentionally absent: resolving the device
    // type fails, while the other groups must still commit.
    let request = CollectedFactsIngestRequest {
        run_group_id: Uuid::now_v7(),
        run_id: Uuid::now_v7(),
        connection_target_id: Uuid::now_v7(),
        inventory_kind: CollectedFactsInventoryKind::Device,
        inventory_id: device_id,
        target_name: Some("host".to_string()),
        platform: Some(platform("Debian 13", "debian-13")),
        hardware: Some(CollectedHardwareFacts {
            model: Some("PowerEdge R650".to_string()),
            serial: Some("SER-9".to_string()),
            ..Default::default()
        }),
        interfaces: None,
        virtual_disks: None,
        write_policy: CollectedFactsWritePolicy::default(),
        collection: HashMap::from([
            (
                "interfaces".to_string(),
                CollectedFactsCollectionOutcome {
                    status: CollectedFactsCollectionStatus::Skipped,
                    reason: Some(CollectedFactsCollectionReason::Disabled),
                },
            ),
            (
                "device_type".to_string(),
                CollectedFactsCollectionOutcome {
                    status: CollectedFactsCollectionStatus::Complete,
                    reason: None,
                },
            ),
            (
                "serial".to_string(),
                CollectedFactsCollectionOutcome {
                    status: CollectedFactsCollectionStatus::Partial,
                    reason: Some(CollectedFactsCollectionReason::PermissionDenied),
                },
            ),
        ]),
        observed_at: Some(Utc::now()),
        raw_facts: Some(json!({
            "connection_family": "linux",
            "distribution": "Debian",
            "distribution_version": "13",
            "fqdn": "  collector.example.test  ",
            "bios_version": " ",
            "kernel": {"password": "fixture-sensitive-marker"},
            "hostname": ["fixture-sensitive-marker"],
            "environment": {"TOKEN": "fixture-sensitive-marker"},
            "ansible_password": "fixture-sensitive-marker",
            "private_key": "fixture-sensitive-marker",
            "secret_arguments": ["fixture-sensitive-marker"]
        })),
    };
    let token_id = Uuid::now_v7();
    sqlx::query("INSERT INTO playbook_run_group (id) VALUES ($1)")
        .bind(request.run_group_id)
        .execute(&scoped_pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO playbook_run (id, run_group_id, hostname, target_kind, target_id, source_kind, source_id) VALUES ($1, $2, 'host', 'connection_target', $3, 'device', $4)",
    )
    .bind(request.run_id)
    .bind(request.run_group_id)
    .bind(request.connection_target_id)
    .bind(device_id)
    .execute(&scoped_pool)
    .await
    .expect("insert scoped run");
    sqlx::query("UPDATE playbook_run_group SET event_sequence_counter = 1 WHERE id = $1")
        .bind(request.run_group_id)
        .execute(&scoped_pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO playbook_run_event (run_group_id, run_id, event_sequence, event_kind, event_type, payload) VALUES ($1, $2, 1, 'result', 'collected_facts_ingest_verified', '{\"origin\":\"ingest_verified\"}')")
        .bind(request.run_group_id).bind(request.run_id).execute(&scoped_pool).await.unwrap();
    sqlx::query(
        "INSERT INTO playbook_job_token (id, run_id, target_kind, target_id, source_kind, source_id, status, expires_at, metadata)
         VALUES ($1, $2, 'connection_target', $3, 'device', $4, 'active', now() + interval '5 minutes', '{\"audience\":\"sandbox\"}')",
    )
    .bind(token_id)
    .bind(request.run_id)
    .bind(request.connection_target_id)
    .bind(device_id)
    .execute(&scoped_pool)
    .await
    .expect("insert scoped sandbox authority");
    let repository = SqlxCollectedFactsRepository::new(
        scoped_pool.clone(),
        Arc::new(PlaybookChildScanAuthority),
    );
    for (field, value) in [
        ("inventory_id", json!(Uuid::now_v7())),
        ("inventory_kind", json!("virtual_machine")),
        ("connection_target_id", json!(Uuid::now_v7())),
        ("run_group_id", json!(Uuid::now_v7())),
        ("run_id", json!(Uuid::now_v7())),
    ] {
        let mut foreign = serde_json::to_value(&request).expect("serialize scoped request");
        foreign[field] = value;
        let result = ingest_collected_facts_with_receipt(
            &repository,
            &scoped_pool,
            token_id,
            serde_json::from_value(foreign).expect("decode foreign binding"),
        )
        .await;
        assert!(
            matches!(result, Err(AppError::Forbidden(_))),
            "accepted foreign {field}"
        );
    }
    let unchanged: Option<String> =
        sqlx::query_scalar("SELECT serial FROM dcim_device WHERE id = $1")
            .bind(device_id)
            .fetch_one(&scoped_pool)
            .await
            .expect("read after refused bindings");
    assert_eq!(unchanged, None);
    let response =
        ingest_collected_facts_with_receipt(&repository, &scoped_pool, token_id, request.clone())
            .await
            .expect("ingest with a failing group");
    assert_eq!(
        group_status(&response, "device_type"),
        Some((
            CollectedFactsGroupStatus::Error,
            Some("write_failed".to_string())
        ))
    );
    assert_eq!(
        group_status(&response, "serial"),
        Some((CollectedFactsGroupStatus::Success, None))
    );
    let serialized = serde_json::to_value(&response).expect("serialize response");
    let groups = serialized["groups"].as_array().expect("groups");
    let stage = |name: &str| groups.iter().find(|group| group["group"] == name).unwrap();
    assert_eq!(stage("serial")["collection"]["status"], "partial");
    assert_eq!(stage("serial")["collection"]["reason"], "permission_denied");
    assert_eq!(stage("serial")["write"]["status"], "success");
    assert_eq!(stage("serial")["write"]["updated"], 1);
    assert_eq!(stage("device_type")["collection"]["status"], "complete");
    assert_eq!(stage("device_type")["write"]["status"], "error");
    assert_eq!(stage("platform")["collection"]["status"], "unreported");
    assert_eq!(stage("interfaces")["collection"]["status"], "skipped");
    assert_eq!(stage("interfaces")["collection"]["reason"], "disabled");
    assert_eq!(stage("interfaces")["write"]["status"], "skipped");
    let serial: String = sqlx::query_scalar("SELECT serial FROM dcim_device WHERE id = $1")
        .bind(device_id)
        .fetch_one(&scoped_pool)
        .await
        .expect("read serial after isolated group error");
    assert_eq!(serial, "SER-9");
    let context: Value =
        sqlx::query_scalar("SELECT local_context_data->'ansible' FROM dcim_device WHERE id = $1")
            .bind(device_id)
            .fetch_one(&scoped_pool)
            .await
            .expect("read curated metadata after ingest");
    assert_eq!(context["distribution"], "Debian");
    assert_eq!(context["distribution_version"], "13");
    assert_eq!(context["fqdn"], "collector.example.test");
    assert_eq!(context["collector"], "system-auto-update-inventory");
    for key in [
        "bios_version",
        "kernel",
        "hostname",
        "environment",
        "ansible_password",
        "private_key",
        "secret_arguments",
    ] {
        assert!(
            context.get(key).is_none(),
            "unexpected persisted key: {key}"
        );
    }
    assert!(!context.to_string().contains("fixture-sensitive-marker"));
    assert!(!serialized.to_string().contains("fixture-sensitive-marker"));

    use crate::contexts::playbooks::infrastructure::persistence::{
        PlaybookRepository, SqlxPlaybookRepository,
    };
    let events = SqlxPlaybookRepository::new(scoped_pool.clone())
        .list_run_events(request.run_id, 100, 0)
        .await
        .unwrap()
        .items;
    assert_eq!(events.len(), 2);
    assert!(!events[0].server_verified_ingest);
    assert!(events[1].server_verified_ingest);
    assert_eq!(events[1].run_id, Some(request.run_id));
    assert_eq!(events[1].run_group_id, request.run_group_id);
    assert_eq!(events[1].host.as_deref(), Some("host"));
    assert_eq!(events[1].payload["inventory_id"], json!(device_id));
    assert_eq!(
        events[1].payload["connection_target_id"],
        json!(request.connection_target_id)
    );
    let replay = SqlxPlaybookRepository::new(scoped_pool.clone())
        .list_run_group_events(
            request.run_group_id,
            crate::contexts::playbooks::application::playbook_service::PlaybookRunGroupEventListFilter {
                host: Some("host".to_string()),
                after_sequence: Some(1),
                ..Default::default()
            },
            100,
            0,
        )
        .await
        .unwrap();
    assert_eq!(replay.items.len(), 1);
    assert!(replay.items[0].server_verified_ingest);
    assert_eq!(events[1].payload["collection_origin"], "source_reported");
    assert_eq!(events[1].payload["groups"], serialized["groups"]);
    assert!(
        !events[1]
            .payload
            .to_string()
            .contains("fixture-sensitive-marker")
    );

    sqlx::query("ALTER TABLE playbook_run_event ADD CONSTRAINT reject_receipt CHECK (NOT server_verified_ingest) NOT VALID")
        .execute(&scoped_pool).await.unwrap();
    let mut retry = request.clone();
    retry.observed_at = Some(Utc::now());
    retry.hardware.as_mut().unwrap().serial = Some("SER-10".into());
    retry.raw_facts.as_mut().unwrap()["distribution"] = json!("Debian updated");
    assert!(
        ingest_collected_facts_with_receipt(&repository, &scoped_pool, token_id, retry.clone())
            .await
            .is_err()
    );
    let serial: String = sqlx::query_scalar("SELECT serial FROM dcim_device WHERE id = $1")
        .bind(device_id)
        .fetch_one(&scoped_pool)
        .await
        .unwrap();
    assert_eq!(serial, "SER-9");
    let distribution: String = sqlx::query_scalar(
        "SELECT local_context_data->'ansible'->>'distribution' FROM dcim_device WHERE id = $1",
    )
    .bind(device_id)
    .fetch_one(&scoped_pool)
    .await
    .unwrap();
    assert_eq!(distribution, "Debian");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM playbook_run_event")
        .fetch_one(&scoped_pool)
        .await
        .unwrap();
    assert_eq!(count, 2);
    sqlx::query("ALTER TABLE playbook_run_event DROP CONSTRAINT reject_receipt")
        .execute(&scoped_pool)
        .await
        .unwrap();
    let first_retry =
        ingest_collected_facts_with_receipt(&repository, &scoped_pool, token_id, retry.clone())
            .await
            .unwrap();
    let second_retry =
        ingest_collected_facts_with_receipt(&repository, &scoped_pool, token_id, retry)
            .await
            .unwrap();
    assert_eq!(
        group_status(&first_retry, "serial"),
        Some((
            CollectedFactsGroupStatus::Skipped,
            Some("serial_conflict".to_string()),
        ))
    );
    let events = SqlxPlaybookRepository::new(scoped_pool.clone())
        .list_run_events(request.run_id, 100, 0)
        .await
        .unwrap()
        .items;
    assert_eq!(events.len(), 4);
    assert_eq!(
        events[2].payload["groups"],
        serde_json::to_value(first_retry.groups).unwrap()
    );
    assert_eq!(
        events[3].payload["groups"],
        serde_json::to_value(second_retry.groups).unwrap()
    );
    let serial: String = sqlx::query_scalar("SELECT serial FROM dcim_device WHERE id = $1")
        .bind(device_id)
        .fetch_one(&scoped_pool)
        .await
        .unwrap();
    assert_eq!(serial, "SER-9");
    let distribution: String = sqlx::query_scalar(
        "SELECT local_context_data->'ansible'->>'distribution' FROM dcim_device WHERE id = $1",
    )
    .bind(device_id)
    .fetch_one(&scoped_pool)
    .await
    .unwrap();
    assert_eq!(distribution, "Debian updated");
    sqlx::query("INSERT INTO playbook_run_event (run_group_id, run_id, event_sequence, event_kind, event_type, payload) VALUES ($1, $2, 5, 'result', 'runner_on_ok', '{\"origin\":\"ingest_verified\",\"server_verified_ingest\":true}')")
        .bind(request.run_group_id).bind(request.run_id).execute(&scoped_pool).await.unwrap();
    let events = SqlxPlaybookRepository::new(scoped_pool.clone())
        .list_run_events(request.run_id, 100, 0)
        .await
        .unwrap()
        .items;
    assert!(!events[4].server_verified_ingest);
    assert_eq!(events[4].payload["server_verified_ingest"], true);

    scoped_pool.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn ingest_records_provenance_and_protects_manual_values_unowned_resources() {
    let first_observed_at = observation_time(0);
    let newer_observed_at = first_observed_at + chrono::Duration::seconds(10);
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_collected_facts_tables(&pool, &schema).await;
    create_virtualization_tables(&pool, &schema).await;
    create_job_token_tables(&pool, &schema).await;
    let scoped_schema = schema.clone();
    let scoped_pool = PgPoolOptions::new()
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
        .connect(&std::env::var("PIPING_DATABASE__URL").expect("database url"))
        .await
        .expect("connect scoped collected-facts pool");
    let vm_id = Uuid::now_v7();
    let sibling_id = Uuid::now_v7();
    sqlx::query("INSERT INTO virtualization_virtualmachine (id, vcpus, memory, disk) VALUES ($1, 9, NULL, 10), ($2, 7, 2048, 20)")
        .bind(vm_id)
        .bind(sibling_id)
        .execute(&scoped_pool)
        .await
        .expect("insert virtual machines");
    let request = CollectedFactsIngestRequest {
        run_group_id: Uuid::now_v7(),
        run_id: Uuid::now_v7(),
        connection_target_id: Uuid::now_v7(),
        inventory_kind: CollectedFactsInventoryKind::VirtualMachine,
        inventory_id: vm_id,
        target_name: Some("vm".to_string()),
        platform: None,
        hardware: Some(CollectedHardwareFacts {
            cpu_count: Some(9),
            memory_mb: Some(4096),
            disk_mb: Some(20_480),
            ..Default::default()
        }),
        interfaces: None,
        virtual_disks: None,
        write_policy: CollectedFactsWritePolicy::default(),
        collection: HashMap::new(),
        observed_at: Some(first_observed_at),
        raw_facts: None,
    };
    sqlx::query("INSERT INTO playbook_run_group (id) VALUES ($1)")
        .bind(request.run_group_id)
        .execute(&scoped_pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO playbook_run (id, run_group_id, target_kind, target_id, source_kind, source_id) VALUES ($1,$2,'connection_target',$3,'virtual_machine',$4)")
        .bind(request.run_id)
        .bind(request.run_group_id)
        .bind(request.connection_target_id)
        .bind(vm_id)
        .execute(&scoped_pool)
        .await
        .unwrap();
    let repository = SqlxCollectedFactsRepository::new(
        scoped_pool.clone(),
        Arc::new(PlaybookChildScanAuthority),
    );
    let response = repository
        .ingest(request.clone())
        .await
        .expect("ingest resources");
    assert_eq!(
        group_status(&response, "resources"),
        Some((CollectedFactsGroupStatus::Success, None))
    );
    let values: (i32, Option<i32>, Option<i32>) = sqlx::query_as(
        "SELECT vcpus::integer, memory, disk FROM virtualization_virtualmachine WHERE id = $1",
    )
    .bind(vm_id)
    .fetch_one(&scoped_pool)
    .await
    .expect("read resources");
    assert_eq!(values, (9, Some(4096), Some(10)));
    let fields: Vec<String> = sqlx::query_scalar(
        "SELECT field_key FROM inventory_collected_field WHERE inventory_id = $1 AND field_key LIKE 'resources.%' ORDER BY field_key",
    )
    .bind(vm_id)
    .fetch_all(&scoped_pool)
    .await
    .expect("read provenance");
    assert_eq!(fields, vec!["resources.memory"]);
    let mut newer = request.clone();
    newer.observed_at = Some(newer_observed_at);
    newer.hardware.as_mut().unwrap().cpu_count = Some(4);
    newer.hardware.as_mut().unwrap().memory_mb = Some(8192);
    repository.ingest(newer.clone()).await.unwrap();
    let values: (i32, Option<i32>, Option<i32>) = sqlx::query_as(
        "SELECT vcpus::integer, memory, disk FROM virtualization_virtualmachine WHERE id = $1",
    )
    .bind(vm_id)
    .fetch_one(&scoped_pool)
    .await
    .unwrap();
    assert_eq!(values, (9, Some(8192), Some(10)));
    let observed: (Value, DateTime<Utc>) = sqlx::query_as(
        "SELECT observed_value, observed_at FROM inventory_collected_field WHERE inventory_id=$1 AND field_key='resources.memory'",
    )
    .bind(vm_id)
    .fetch_one(&scoped_pool)
    .await
    .unwrap();
    assert_eq!(observed, (json!(8192), newer_observed_at));
    newer.observed_at = Some(first_observed_at + chrono::Duration::seconds(5));
    newer.hardware.as_mut().unwrap().memory_mb = Some(16384);
    let stale = repository.ingest(newer.clone()).await.unwrap();
    assert_eq!(
        group_status(&stale, "resources"),
        Some((
            CollectedFactsGroupStatus::Skipped,
            Some("manual_override".into())
        ))
    );
    sqlx::query("UPDATE virtualization_virtualmachine SET memory=NULL WHERE id=$1")
        .bind(vm_id)
        .execute(&scoped_pool)
        .await
        .unwrap();
    newer.observed_at = Some(first_observed_at + chrono::Duration::seconds(20));
    repository.ingest(newer).await.unwrap();
    let memory: Option<i32> =
        sqlx::query_scalar("SELECT memory FROM virtualization_virtualmachine WHERE id=$1")
            .bind(vm_id)
            .fetch_one(&scoped_pool)
            .await
            .unwrap();
    assert!(memory.is_none(), "operator-cleared field must stay cleared");
    let final_observed: (Value, DateTime<Utc>) = sqlx::query_as(
        "SELECT observed_value, observed_at FROM inventory_collected_field WHERE inventory_id=$1 AND field_key='resources.memory'",
    )
    .bind(vm_id)
    .fetch_one(&scoped_pool)
    .await
    .unwrap();
    assert_eq!(final_observed, observed);
    let fields: Vec<String> = sqlx::query_scalar(
        "SELECT field_key FROM inventory_collected_field WHERE inventory_id=$1 AND field_key LIKE 'resources.%' ORDER BY field_key",
    )
    .bind(vm_id)
    .fetch_all(&scoped_pool)
    .await
    .unwrap();
    assert_eq!(fields, vec!["resources.memory"]);
    let sibling: (i32, Option<i32>, Option<i32>) = sqlx::query_as(
        "SELECT vcpus::integer, memory, disk FROM virtualization_virtualmachine WHERE id = $1",
    )
    .bind(sibling_id)
    .fetch_one(&scoped_pool)
    .await
    .expect("read sibling resources");
    assert_eq!(sibling, (7, Some(2048), Some(20)));
    scoped_pool.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn virtual_disk_size_is_converted_and_unknown_does_not_overwrite() {
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_collected_facts_tables(&pool, &schema).await;
    create_virtualization_tables(&pool, &schema).await;
    create_job_token_tables(&pool, &schema).await;

    let url = std::env::var("PIPING_DATABASE__URL").expect("database url");
    let scoped_schema = schema.clone();
    let scoped_pool = PgPoolOptions::new()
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
        .expect("connect scoped collected-facts pool");

    let vm_id = Uuid::now_v7();
    sqlx::query("INSERT INTO virtualization_virtualmachine (id) VALUES ($1)")
        .bind(vm_id)
        .execute(&scoped_pool)
        .await
        .expect("insert virtual machine");
    sqlx::query("INSERT INTO virtualization_virtualdisk (id, custom_field_data, name, description, size, virtual_machine_id) VALUES ($1, '{}'::jsonb, 'manual', 'admin disk', 25, $2)")
        .bind(Uuid::now_v7())
        .bind(vm_id)
        .execute(&scoped_pool)
        .await
        .expect("insert manual disk");
    let repository = SqlxCollectedFactsRepository::new(
        scoped_pool.clone(),
        Arc::new(PlaybookChildScanAuthority),
    );
    let run_group_id = Uuid::now_v7();
    let run_id = Uuid::now_v7();
    let target_id = Uuid::now_v7();
    register_historical_source(
        &scoped_pool,
        run_group_id,
        run_id,
        target_id,
        CollectedFactsInventoryKind::VirtualMachine,
        vm_id,
    )
    .await;
    let request = |size_mb: Option<i32>, observed_at: DateTime<Utc>| CollectedFactsIngestRequest {
        run_group_id,
        run_id,
        connection_target_id: target_id,
        inventory_kind: CollectedFactsInventoryKind::VirtualMachine,
        inventory_id: vm_id,
        target_name: Some("vm".to_string()),
        platform: None,
        hardware: None,
        interfaces: None,
        virtual_disks: Some(vec![
            CollectedDiskFacts {
                name: "data".to_string(),
                size_mb,
                description: Some("/dev/sdb".to_string()),
            },
            CollectedDiskFacts {
                name: "manual".to_string(),
                size_mb: Some(30_720),
                description: Some("collector disk".to_string()),
            },
        ]),
        write_policy: CollectedFactsWritePolicy::default(),
        collection: HashMap::new(),
        observed_at: Some(observed_at),
        raw_facts: None,
    };
    let t1 = observation_time(0);

    repository
        .ingest(request(Some(102_400), t1))
        .await
        .expect("ingest known disk size");
    let size: i32 = sqlx::query_scalar(
        "SELECT size FROM virtualization_virtualdisk WHERE virtual_machine_id = $1 AND name = 'data'",
    )
    .bind(vm_id)
    .fetch_one(&scoped_pool)
    .await
    .expect("read converted disk size");
    assert_eq!(size, 100, "payload megabytes become model gigabytes");
    let manual: (i32, String) = sqlx::query_as(
        "SELECT size, description FROM virtualization_virtualdisk WHERE virtual_machine_id = $1 AND name = 'manual'",
    )
    .bind(vm_id)
    .fetch_one(&scoped_pool)
    .await
    .expect("read manual disk");
    assert_eq!(manual, (25, "admin disk".to_string()));
    let manual_ledger: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inventory_collected_field WHERE inventory_id = $1 AND field_key LIKE 'virtual_disk.manual.%'",
    )
    .bind(vm_id)
    .fetch_one(&scoped_pool)
    .await
    .expect("count manual disk provenance");
    assert_eq!(manual_ledger, 0);

    repository
        .ingest(request(None, t1 + chrono::Duration::seconds(60)))
        .await
        .expect("ingest unknown disk size");
    let size: i32 = sqlx::query_scalar(
        "SELECT size FROM virtualization_virtualdisk WHERE virtual_machine_id = $1 AND name = 'data'",
    )
    .bind(vm_id)
    .fetch_one(&scoped_pool)
    .await
    .expect("read preserved disk size");
    assert_eq!(size, 100, "an unknown size must not overwrite with zero");
    let (absent, observed_value): (bool, Value) = sqlx::query_as(
        r#"
        SELECT absent, observed_value
        FROM inventory_collected_field
        WHERE inventory_kind = 'virtual_machine' AND inventory_id = $1
          AND field_key = 'virtual_disk.data.size'
        "#,
    )
    .bind(vm_id)
    .fetch_one(&scoped_pool)
    .await
    .expect("read disk-size provenance");
    assert!(absent, "unknown size is recorded as absent");
    assert_eq!(observed_value, json!(100));

    repository
        .ingest(request(Some(512), t1 + chrono::Duration::seconds(90)))
        .await
        .expect("ingest sub-gigabyte disk size");
    let size: i32 = sqlx::query_scalar(
        "SELECT size FROM virtualization_virtualdisk WHERE virtual_machine_id = $1 AND name = 'data'",
    )
    .bind(vm_id)
    .fetch_one(&scoped_pool)
    .await
    .expect("read disk size after sub-gigabyte observation");
    assert_eq!(
        size, 100,
        "a sub-gigabyte observation must not overwrite a known size with zero"
    );

    repository
        .ingest(request(Some(2048), t1 + chrono::Duration::seconds(120)))
        .await
        .expect("ingest newer disk size");
    let size: i32 = sqlx::query_scalar(
        "SELECT size FROM virtualization_virtualdisk WHERE virtual_machine_id = $1 AND name = 'data'",
    )
    .bind(vm_id)
    .fetch_one(&scoped_pool)
    .await
    .expect("read updated disk size");
    assert_eq!(size, 2, "a newer known size is applied");

    sqlx::query("UPDATE virtualization_virtualdisk SET size = 17 WHERE virtual_machine_id = $1 AND name = 'data'")
        .bind(vm_id)
        .execute(&scoped_pool)
        .await
        .expect("manually edit source-created disk");
    repository
        .ingest(request(Some(4096), t1 + chrono::Duration::seconds(180)))
        .await
        .expect("ingest after manual disk edit");
    let size: i32 = sqlx::query_scalar(
        "SELECT size FROM virtualization_virtualdisk WHERE virtual_machine_id = $1 AND name = 'data'",
    )
    .bind(vm_id)
    .fetch_one(&scoped_pool)
    .await
    .expect("read manually edited disk");
    assert_eq!(size, 17);

    scoped_pool.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn collection_and_write_stages_report_independent_outcomes() {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));
    let run_group = Uuid::now_v7();
    register_device_source(&scoped, run_group, device_id).await;
    let mut request = device_ingest_request(
        device_id,
        run_group,
        observation_time(0),
        vec![],
        Some("SER-1"),
    );
    request.collection.insert(
        "serial".into(),
        CollectedFactsCollectionOutcome {
            status: CollectedFactsCollectionStatus::Partial,
            reason: Some(CollectedFactsCollectionReason::PermissionDenied),
        },
    );
    request.collection.insert(
        "platform".into(),
        CollectedFactsCollectionOutcome {
            status: CollectedFactsCollectionStatus::Skipped,
            reason: Some(CollectedFactsCollectionReason::Disabled),
        },
    );
    let response = repository.ingest(request).await.expect("partial ingest");
    let serial = response
        .groups
        .iter()
        .find(|group| group.group == "serial")
        .unwrap();
    assert_eq!(
        serial.collection.status,
        CollectedFactsCollectionStatus::Partial
    );
    assert_eq!(serial.write.status, CollectedFactsGroupStatus::Success);
    assert_eq!((serial.write.updated, serial.write.skipped), (1, 0));
    let platform = response
        .groups
        .iter()
        .find(|group| group.group == "platform")
        .unwrap();
    assert_eq!(
        platform.collection.reason,
        Some(CollectedFactsCollectionReason::Disabled)
    );
    assert_eq!(platform.write.reason.as_deref(), Some("no_data"));
    let interfaces = response
        .groups
        .iter()
        .find(|group| group.group == "interfaces")
        .unwrap();
    assert_eq!(
        interfaces.collection.status,
        CollectedFactsCollectionStatus::Unreported
    );

    sqlx::query("ALTER TABLE dcim_device ADD CONSTRAINT reject_blocked_serial CHECK (serial <> 'SER-1') NOT VALID")
        .execute(&scoped).await.expect("install write constraint");
    let mut request = device_ingest_request(
        device_id,
        run_group,
        observation_time(60),
        vec![],
        Some("SER-1"),
    );
    request.collection.insert(
        "serial".into(),
        CollectedFactsCollectionOutcome {
            status: CollectedFactsCollectionStatus::Complete,
            reason: None,
        },
    );
    let response = repository
        .ingest(request)
        .await
        .expect("failed group does not abort ingest");
    let serial = response
        .groups
        .iter()
        .find(|group| group.group == "serial")
        .unwrap();
    assert_eq!(
        serial.collection.status,
        CollectedFactsCollectionStatus::Complete
    );
    assert_eq!(serial.write.status, CollectedFactsGroupStatus::Error);
    assert_eq!(serial.write.reason.as_deref(), Some("write_failed"));
    let stored: String = sqlx::query_scalar("SELECT serial FROM dcim_device WHERE id = $1")
        .bind(device_id)
        .fetch_one(&scoped)
        .await
        .expect("read retained serial");
    assert_eq!(stored, "SER-1");
    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn interface_rename_is_matched_by_mac_without_a_second_row() {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));
    let run_group = Uuid::now_v7();
    register_device_source(&scoped, run_group, device_id).await;
    let mac = "00:11:22:33:44:55";

    let first = repository
        .ingest(device_ingest_request(
            device_id,
            run_group,
            observation_time(0),
            vec![interface_facts("eth0", Some(mac), None, None)],
            None,
        ))
        .await
        .expect("first interface ingest");
    assert_eq!(first.interface_count, 1);

    let renamed = repository
        .ingest(device_ingest_request(
            device_id,
            run_group,
            observation_time(60),
            vec![interface_facts("lan0", Some(mac), None, None)],
            None,
        ))
        .await
        .expect("renamed interface ingest");
    assert_eq!(renamed.interface_count, 1);
    let rows: Vec<(String, Option<Uuid>)> = sqlx::query_as(
        "SELECT name, primary_mac_address_id FROM dcim_interface WHERE device_id = $1",
    )
    .bind(device_id)
    .fetch_all(&scoped)
    .await
    .expect("read interfaces after rename");
    assert_eq!(
        rows.len(),
        1,
        "a renamed interface must not create a second row"
    );
    assert_eq!(rows[0].0, "lan0");
    assert!(rows[0].1.is_some());

    repository
        .ingest(device_ingest_request(
            device_id,
            run_group,
            observation_time(60),
            vec![interface_facts("lan0", Some(mac), None, None)],
            None,
        ))
        .await
        .expect("replayed interface ingest");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_interface")
        .fetch_one(&scoped)
        .await
        .expect("count interfaces after replay");
    assert_eq!(
        count, 1,
        "a replayed observation must not duplicate the row"
    );

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn stale_observation_does_not_undo_a_rename_and_manual_field_survives() {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));
    let run_group = Uuid::now_v7();
    register_device_source(&scoped, run_group, device_id).await;
    let mac = "00:11:22:33:44:55";

    for (offset, name) in [(0, "eth0"), (60, "lan0")] {
        repository
            .ingest(device_ingest_request(
                device_id,
                run_group,
                observation_time(offset),
                vec![interface_facts(name, Some(mac), None, None)],
                None,
            ))
            .await
            .expect("seed renamed interface");
    }

    let stale = repository
        .ingest(device_ingest_request(
            device_id,
            run_group,
            observation_time(30),
            vec![interface_facts(
                "eth0",
                Some(mac),
                None,
                Some("10.9.0.1/24"),
            )],
            None,
        ))
        .await
        .expect("older interface observation");
    assert_eq!(
        stale.interface_count, 0,
        "an older observation must not rename the interface back"
    );
    assert!(stale.skipped_count >= 1);
    let name: String = sqlx::query_scalar("SELECT name FROM dcim_interface WHERE device_id = $1")
        .bind(device_id)
        .fetch_one(&scoped)
        .await
        .expect("read interface name");
    assert_eq!(name, "lan0");
    let addresses: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_ipaddress")
        .fetch_one(&scoped)
        .await
        .expect("count addresses after rejected rename");
    assert_eq!(addresses, 0);

    sqlx::query("UPDATE dcim_interface SET label = 'admin-uplink' WHERE device_id = $1")
        .bind(device_id)
        .execute(&scoped)
        .await
        .expect("set a manual label");
    let protected = repository
        .ingest(device_ingest_request(
            device_id,
            run_group,
            observation_time(120),
            vec![interface_facts("lan0", Some(mac), Some("collector"), None)],
            None,
        ))
        .await
        .expect("ingest over a manual label");
    assert!(protected.skipped_count >= 1);
    let label: String = sqlx::query_scalar("SELECT label FROM dcim_interface WHERE device_id = $1")
        .bind(device_id)
        .fetch_one(&scoped)
        .await
        .expect("read interface label");
    assert_eq!(
        label, "admin-uplink",
        "a manual field value is not overwritten"
    );

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn duplicated_mac_on_one_host_is_reported_instead_of_merged() {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let content_type: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'interface'",
    )
    .fetch_one(&scoped)
    .await
    .expect("read interface content type");
    let first = Uuid::now_v7();
    let second = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_interface (id, name, _name, device_id)
         VALUES ($1, 'a', 'a', $3), ($2, 'b', 'b', $3)",
    )
    .bind(first)
    .bind(second)
    .bind(device_id)
    .execute(&scoped)
    .await
    .expect("insert duplicated interfaces");
    sqlx::query(
        "INSERT INTO dcim_macaddress (id, mac_address, assigned_object_type_id, assigned_object_id)
         VALUES ($1, $3::macaddr, $4, $5), ($2, $3::macaddr, $4, $6)",
    )
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .bind("00:11:22:33:44:55")
    .bind(content_type)
    .bind(first)
    .bind(second)
    .execute(&scoped)
    .await
    .expect("insert duplicated MAC rows");

    let response =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority))
            .ingest(device_ingest_request(
                device_id,
                Uuid::now_v7(),
                observation_time(60),
                vec![interface_facts("c", Some("00:11:22:33:44:55"), None, None)],
                None,
            ))
            .await
            .expect("ambiguous MAC ingest");
    assert_eq!(
        response.interface_count, 0,
        "an ambiguous MAC must not create or rename an interface"
    );
    assert!(response.conflict_count >= 1);
    let names: Vec<String> = sqlx::query_scalar("SELECT name FROM dcim_interface ORDER BY name")
        .fetch_all(&scoped)
        .await
        .expect("read interface names");
    assert_eq!(names, vec!["a".to_string(), "b".to_string()]);

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn a_hand_named_interface_is_not_renamed_by_its_mac() {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let content_type: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'interface'",
    )
    .fetch_one(&scoped)
    .await
    .expect("read interface content type");
    let manual_interface = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_interface (id, name, _name, device_id)
         VALUES ($1, 'manual0', 'manual0', $2)",
    )
    .bind(manual_interface)
    .bind(device_id)
    .execute(&scoped)
    .await
    .expect("insert manual interface");
    sqlx::query(
        "INSERT INTO dcim_macaddress (id, mac_address, assigned_object_type_id, assigned_object_id)
         VALUES ($1, $2::macaddr, $3, $4)",
    )
    .bind(Uuid::now_v7())
    .bind("00:11:22:33:44:55")
    .bind(content_type)
    .bind(manual_interface)
    .execute(&scoped)
    .await
    .expect("attach manual MAC");

    let response =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority))
            .ingest(device_ingest_request(
                device_id,
                Uuid::now_v7(),
                observation_time(60),
                vec![interface_facts(
                    "other0",
                    Some("00:11:22:33:44:55"),
                    None,
                    Some("10.9.0.2/24"),
                )],
                None,
            ))
            .await
            .expect("ingest over a manual interface name");
    assert!(response.conflict_count >= 1);
    let names: Vec<String> = sqlx::query_scalar("SELECT name FROM dcim_interface")
        .fetch_all(&scoped)
        .await
        .expect("read interface names");
    assert_eq!(
        names,
        vec!["manual0".to_string()],
        "a hand-named interface is not renamed and no duplicate is created"
    );
    let addresses: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_ipaddress")
        .fetch_one(&scoped)
        .await
        .expect("count addresses after rejected manual rename");
    let macs: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_macaddress")
        .fetch_one(&scoped)
        .await
        .expect("count MACs after rejected manual rename");
    assert_eq!((addresses, macs), (0, 1));

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn a_mac_of_another_host_is_not_adopted() {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let other_device = Uuid::now_v7();
    sqlx::query("INSERT INTO dcim_device (id) VALUES ($1)")
        .bind(other_device)
        .execute(&scoped)
        .await
        .expect("insert second device");
    let other_interface = Uuid::now_v7();
    let content_type: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'interface'",
    )
    .fetch_one(&scoped)
    .await
    .expect("read interface content type");
    sqlx::query(
        "INSERT INTO dcim_interface (id, name, _name, device_id)
         VALUES ($1, 'eth0', 'eth0', $2)",
    )
    .bind(other_interface)
    .bind(other_device)
    .execute(&scoped)
    .await
    .expect("insert other-host interface");
    sqlx::query(
        "INSERT INTO dcim_macaddress (id, mac_address, assigned_object_type_id, assigned_object_id)
         VALUES ($1, $2::macaddr, $3, $4)",
    )
    .bind(Uuid::now_v7())
    .bind("00:11:22:33:44:55")
    .bind(content_type)
    .bind(other_interface)
    .execute(&scoped)
    .await
    .expect("insert other-host MAC row");

    let response =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority))
            .ingest(device_ingest_request(
                device_id,
                Uuid::now_v7(),
                observation_time(60),
                vec![interface_facts(
                    "eth9",
                    Some("00:11:22:33:44:55"),
                    None,
                    None,
                )],
                None,
            ))
            .await
            .expect("cross-host MAC ingest");
    assert!(response.conflict_count >= 1);
    let names: Vec<String> =
        sqlx::query_scalar("SELECT name FROM dcim_interface WHERE device_id = $1")
            .bind(device_id)
            .fetch_all(&scoped)
            .await
            .expect("read interfaces of this host");
    assert_eq!(names, vec!["eth9".to_string()]);
    let other_names: Vec<String> =
        sqlx::query_scalar("SELECT name FROM dcim_interface WHERE device_id = $1")
            .bind(other_device)
            .fetch_all(&scoped)
            .await
            .expect("read interfaces of the other host");
    assert_eq!(
        other_names,
        vec!["eth0".to_string()],
        "the other host keeps its interface"
    );
    let primary: Option<Uuid> = sqlx::query_scalar(
        "SELECT primary_mac_address_id FROM dcim_interface WHERE device_id = $1",
    )
    .bind(device_id)
    .fetch_one(&scoped)
    .await
    .expect("read primary MAC of this host");
    assert!(
        primary.is_none(),
        "a foreign MAC is not attached to this host"
    );

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn an_address_with_a_changed_prefix_reuses_the_same_row() {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));
    let run_group = Uuid::now_v7();
    register_device_source(&scoped, run_group, device_id).await;

    for (offset, address) in [(0, "10.0.0.5/32"), (60, "10.0.0.5/024")] {
        let response = repository
            .ingest(device_ingest_request(
                device_id,
                run_group,
                observation_time(offset),
                vec![interface_facts(
                    "eth0",
                    Some("00:11:22:33:44:55"),
                    None,
                    Some(address),
                )],
                None,
            ))
            .await
            .expect("ingest interface address");
        let group = response
            .groups
            .iter()
            .find(|group| group.group == "ip_addresses")
            .expect("IP group");
        assert_eq!(
            (
                response.ip_address_count,
                group.write.status,
                group.write.updated,
                group.write.skipped
            ),
            (1, CollectedFactsGroupStatus::Success, 1, 0)
        );
    }
    let rows: Vec<(Uuid, String)> = sqlx::query_as("SELECT id, address::text FROM ipam_ipaddress")
        .fetch_all(&scoped)
        .await
        .expect("read addresses");
    assert_eq!(
        rows.len(),
        1,
        "one host address is one row, whatever the prefix"
    );
    assert_eq!(
        rows[0].1, "10.0.0.5/24",
        "a collector-owned prefix follows the newer observation"
    );

    sqlx::query("UPDATE ipam_ipaddress SET address = '10.0.0.5/16'")
        .execute(&scoped)
        .await
        .expect("set a manual prefix");
    let protected = repository
        .ingest(device_ingest_request(
            device_id,
            run_group,
            observation_time(120),
            vec![interface_facts(
                "eth0",
                Some("00:11:22:33:44:55"),
                None,
                Some("10.0.0.5/24"),
            )],
            None,
        ))
        .await
        .expect("ingest over a manual prefix");
    assert!(protected.conflict_count >= 1);
    let group = protected
        .groups
        .iter()
        .find(|group| group.group == "ip_addresses")
        .expect("IP group");
    assert_eq!(
        (
            protected.ip_address_count,
            group.write.status,
            group.write.updated,
            group.write.skipped
        ),
        (0, CollectedFactsGroupStatus::Skipped, 0, 1)
    );
    assert_eq!(group.write.reason.as_deref(), Some("manual_override"));
    let address: String = sqlx::query_scalar("SELECT address::text FROM ipam_ipaddress")
        .fetch_one(&scoped)
        .await
        .expect("read preserved prefix");
    assert_eq!(
        address, "10.0.0.5/16",
        "a manual prefix is reported, not overwritten"
    );

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn a_changed_collected_serial_is_reported_but_a_manual_serial_is_kept() {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));
    let run_group = Uuid::now_v7();
    register_device_source(&scoped, run_group, device_id).await;

    repository
        .ingest(device_ingest_request(
            device_id,
            run_group,
            observation_time(0),
            vec![interface_facts(
                "eth0",
                Some("00:11:22:33:44:55"),
                None,
                None,
            )],
            Some("SER-1"),
        ))
        .await
        .expect("seed collected serial");

    let mismatch = repository
        .ingest(device_ingest_request(
            device_id,
            run_group,
            observation_time(60),
            vec![interface_facts(
                "eth1",
                Some("00:11:22:33:44:66"),
                None,
                None,
            )],
            Some("SER-2"),
        ))
        .await
        .expect("a changed serial is a reported conflict, not a rejected run");
    assert_eq!(
        group_status(&mismatch, "serial"),
        Some((
            CollectedFactsGroupStatus::Skipped,
            Some("serial_conflict".to_string())
        ))
    );
    assert!(mismatch.conflict_count >= 1);
    let serial: String = sqlx::query_scalar("SELECT serial FROM dcim_device WHERE id = $1")
        .bind(device_id)
        .fetch_one(&scoped)
        .await
        .expect("read preserved serial");
    assert_eq!(serial, "SER-1", "a changed serial is not applied silently");
    let authorized: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_interface WHERE name = 'eth1'")
            .fetch_one(&scoped)
            .await
            .expect("count interfaces written by the same run");
    assert_eq!(
        authorized, 1,
        "the authenticated run still writes the other groups for its target"
    );

    sqlx::query("UPDATE dcim_device SET serial = 'MANUAL' WHERE id = $1")
        .bind(device_id)
        .execute(&scoped)
        .await
        .expect("set a manual serial");
    let manual = repository
        .ingest(device_ingest_request(
            device_id,
            run_group,
            observation_time(120),
            vec![interface_facts(
                "eth0",
                Some("00:11:22:33:44:55"),
                None,
                None,
            )],
            Some("SER-3"),
        ))
        .await
        .expect("a manual serial is not a conflict");
    assert_eq!(
        group_status(&manual, "serial"),
        Some((
            CollectedFactsGroupStatus::Skipped,
            Some("manual_override".to_string())
        ))
    );

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn a_newer_value_from_another_source_class_is_reported_as_a_source_conflict() {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));

    // Authenticated run: 551 records the source class `playbook_run` with
    // the run id as its owner.
    let first_request = device_ingest_request(
        device_id,
        Uuid::now_v7(),
        observation_time(0),
        vec![interface_facts("eth0", None, Some("collector-a"), None)],
        None,
    );
    let token_id = Uuid::now_v7();
    sqlx::query("INSERT INTO playbook_run_group (id) VALUES ($1)")
        .bind(first_request.run_group_id)
        .execute(&scoped)
        .await
        .unwrap();
    sqlx::query("INSERT INTO playbook_run (id, run_group_id, target_kind, target_id, source_kind, source_id) VALUES ($1, $2, 'connection_target', $3, 'device', $4)")
        .bind(first_request.run_id)
        .bind(first_request.run_group_id)
        .bind(first_request.connection_target_id)
        .bind(first_request.inventory_id)
        .execute(&scoped)
        .await
        .expect("insert playbook run");
    sqlx::query(
        r#"
        INSERT INTO playbook_job_token (
            id, run_id, target_kind, target_id, source_kind, source_id,
            status, revoked_at, expires_at, metadata
        )
        VALUES ($1, $2, 'connection_target', $3, 'device', $4, 'active', NULL,
                now() + interval '1 hour', '{"audience": "sandbox"}'::jsonb)
        "#,
    )
    .bind(token_id)
    .bind(first_request.run_id)
    .bind(first_request.connection_target_id)
    .bind(first_request.inventory_id)
    .execute(&scoped)
    .await
    .expect("insert active job token");
    ingest_collected_facts_with_receipt(&repository, &scoped, token_id, first_request)
        .await
        .expect("authenticated run ingest");

    // Another authorized source class disagrees about the value.
    let cross_group = Uuid::now_v7();
    register_device_source(&scoped, cross_group, device_id).await;
    let cross_source = repository
        .ingest(device_ingest_request(
            device_id,
            cross_group,
            observation_time(60),
            vec![interface_facts("eth0", None, Some("collector-b"), None)],
            None,
        ))
        .await
        .expect("ingest label from another source class");
    assert!(cross_source.conflict_count >= 1);
    assert_eq!(
        group_status(&cross_source, "interfaces"),
        Some((
            CollectedFactsGroupStatus::Success,
            Some("source_conflict".to_string())
        ))
    );
    let label: String = sqlx::query_scalar("SELECT label FROM dcim_interface WHERE device_id = $1")
        .bind(device_id)
        .fetch_one(&scoped)
        .await
        .expect("read label after source conflict");
    assert_eq!(label, "collector-b", "the newer observation wins");

    // A distinct run of the same source class is a repeated observation,
    // not a new source: it must not be reported as a conflict.
    let repeat_group = Uuid::now_v7();
    register_device_source(&scoped, repeat_group, device_id).await;
    let repeat = repository
        .ingest(device_ingest_request(
            device_id,
            repeat_group,
            observation_time(120),
            vec![interface_facts("eth0", None, Some("collector-c"), None)],
            None,
        ))
        .await
        .expect("ingest label from another run of the same class");
    assert_eq!(
        repeat.conflict_count, 0,
        "a new run of the same source class is not a source conflict"
    );
    assert_eq!(
        group_status(&repeat, "interfaces"),
        Some((CollectedFactsGroupStatus::Success, None))
    );
    let label: String = sqlx::query_scalar("SELECT label FROM dcim_interface WHERE device_id = $1")
        .bind(device_id)
        .fetch_one(&scoped)
        .await
        .expect("read label after a repeated observation");
    assert_eq!(label, "collector-c");

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn a_renamed_virtual_disk_is_not_guessed_from_its_name() {
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_collected_facts_tables(&pool, &schema).await;
    create_virtualization_tables(&pool, &schema).await;
    create_job_token_tables(&pool, &schema).await;
    let scoped = scoped_pool(&schema).await;
    let vm_id = Uuid::now_v7();
    sqlx::query("INSERT INTO virtualization_virtualmachine (id) VALUES ($1)")
        .bind(vm_id)
        .execute(&scoped)
        .await
        .expect("insert virtual machine");
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));
    let run_group_id = Uuid::now_v7();
    let run_id = Uuid::now_v7();
    let target_id = Uuid::now_v7();
    register_historical_source(
        &scoped,
        run_group_id,
        run_id,
        target_id,
        CollectedFactsInventoryKind::VirtualMachine,
        vm_id,
    )
    .await;
    let request = |name: &str, observed_at: DateTime<Utc>| CollectedFactsIngestRequest {
        run_group_id,
        run_id,
        connection_target_id: target_id,
        inventory_kind: CollectedFactsInventoryKind::VirtualMachine,
        inventory_id: vm_id,
        target_name: Some("vm".to_string()),
        platform: None,
        hardware: None,
        interfaces: None,
        virtual_disks: Some(vec![CollectedDiskFacts {
            name: name.to_string(),
            size_mb: Some(10_240),
            description: None,
        }]),
        write_policy: CollectedFactsWritePolicy::default(),
        collection: HashMap::new(),
        observed_at: Some(observed_at),
        raw_facts: None,
    };

    repository
        .ingest(request("sda", observation_time(0)))
        .await
        .expect("seed virtual disk");
    repository
        .ingest(request("sdb", observation_time(60)))
        .await
        .expect("ingest renamed virtual disk");
    let rows: Vec<(String, i32)> =
        sqlx::query_as("SELECT name, size FROM virtualization_virtualdisk ORDER BY name")
            .fetch_all(&scoped)
            .await
            .expect("read virtual disks");
    assert_eq!(
        rows,
        vec![("sda".to_string(), 10), ("sdb".to_string(), 10)],
        "a rename is not inferred from the name; the old row is left untouched"
    );

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn a_duplicate_mac_in_one_payload_is_a_conflict_in_both_orders() {
    for reversed in [false, true] {
        let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
        let mut interfaces = vec![
            interface_facts("a", Some("00:11:22:33:44:55"), None, None),
            interface_facts("b", Some("00:11:22:33:44:55"), None, None),
        ];
        if reversed {
            interfaces.reverse();
        }
        let response =
            SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority))
                .ingest(device_ingest_request(
                    device_id,
                    Uuid::now_v7(),
                    observation_time(0),
                    interfaces,
                    None,
                ))
                .await
                .expect("duplicate MAC payload");
        assert_eq!(
            response.interface_count, 0,
            "payload order must not choose which name wins a duplicated MAC"
        );
        assert!(response.conflict_count >= 1);
        assert_eq!(
            group_status(&response, "interfaces"),
            Some((
                CollectedFactsGroupStatus::Success,
                Some("conflict".to_string())
            ))
        );
        let interface_count: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_interface")
            .fetch_one(&scoped)
            .await
            .expect("count interfaces");
        let mac_count: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_macaddress")
            .fetch_one(&scoped)
            .await
            .expect("count MAC objects");
        assert_eq!((interface_count, mac_count), (0, 0));

        scoped.close().await;
        drop_test_schema(&pool, &schema).await;
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn a_matching_address_keeps_ownership_and_never_rewinds_it() {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));
    let run_group = Uuid::now_v7();
    register_device_source(&scoped, run_group, device_id).await;
    let request = |offset: i64, address: &str| {
        device_ingest_request(
            device_id,
            run_group,
            observation_time(offset),
            vec![interface_facts(
                "eth0",
                Some("00:11:22:33:44:55"),
                None,
                Some(address),
            )],
            None,
        )
    };

    repository
        .ingest(request(20, "10.0.0.5/24"))
        .await
        .expect("seed observed address");
    repository
        .ingest(request(10, "10.0.0.5/24"))
        .await
        .expect("older matching observation");
    let recorded: (Value, DateTime<Utc>) = sqlx::query_as(
        r#"
        SELECT observed_value, observed_at
        FROM inventory_collected_field
        WHERE inventory_kind = 'device' AND inventory_id = $1
          AND field_key LIKE 'ip.%.address'
        "#,
    )
    .bind(device_id)
    .fetch_one(&scoped)
    .await
    .expect("read address provenance");
    assert_eq!(
        recorded.0,
        json!("10.0.0.5/24"),
        "an equal value does not change ownership"
    );
    assert_eq!(
        recorded.1,
        observation_time(20),
        "an older matching observation must not rewind the recorded time"
    );

    sqlx::query("UPDATE ipam_ipaddress SET address = '10.0.0.5/16'")
        .execute(&scoped)
        .await
        .expect("set a manual prefix");
    let matching_manual = repository
        .ingest(request(15, "10.0.0.5/16"))
        .await
        .expect("matching manual observation");
    assert!(matching_manual.skipped_count >= 1);
    let (value, recorded_at): (Value, DateTime<Utc>) = sqlx::query_as(
        r#"
        SELECT observed_value, observed_at
        FROM inventory_collected_field
        WHERE inventory_kind = 'device' AND inventory_id = $1
          AND field_key LIKE 'ip.%.address'
        "#,
    )
    .bind(device_id)
    .fetch_one(&scoped)
    .await
    .expect("read provenance after a matching manual value");
    assert_eq!(value, json!("10.0.0.5/24"));
    assert_eq!(
        recorded_at,
        observation_time(20),
        "matching a manual value must not steal ownership"
    );

    let overwrite = repository
        .ingest(request(30, "10.0.0.5/8"))
        .await
        .expect("newer manual-conflicting observation");
    assert!(overwrite.conflict_count >= 1);
    let address: String = sqlx::query_scalar("SELECT address::text FROM ipam_ipaddress")
        .fetch_one(&scoped)
        .await
        .expect("read address after a manual conflict");
    assert_eq!(address, "10.0.0.5/16");

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn an_unchanged_interface_name_advances_its_observation_time() {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));
    let run_group = Uuid::now_v7();
    register_device_source(&scoped, run_group, device_id).await;
    let request = |offset: i64, name: &str| {
        device_ingest_request(
            device_id,
            run_group,
            observation_time(offset),
            vec![interface_facts(name, Some("00:11:22:33:44:55"), None, None)],
            None,
        )
    };

    for offset in [0, 60] {
        repository
            .ingest(request(offset, "eth0"))
            .await
            .expect("observe the unchanged interface");
    }
    let late = repository
        .ingest(request(30, "lan0"))
        .await
        .expect("late rename observation");
    assert_eq!(
        late.interface_count, 0,
        "an out-of-order rename must not win after a newer unchanged observation"
    );
    assert!(late.skipped_count >= 1);
    let name: String = sqlx::query_scalar("SELECT name FROM dcim_interface WHERE device_id = $1")
        .bind(device_id)
        .fetch_one(&scoped)
        .await
        .expect("read interface name");
    assert_eq!(name, "eth0");

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn a_rejected_primary_mac_does_not_attach_a_mac_object() {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));
    let run_group = Uuid::now_v7();
    register_device_source(&scoped, run_group, device_id).await;
    repository
        .ingest(device_ingest_request(
            device_id,
            run_group,
            observation_time(0),
            vec![interface_facts(
                "eth0",
                Some("00:11:22:33:44:55"),
                None,
                None,
            )],
            None,
        ))
        .await
        .expect("seed primary MAC");

    let content_type: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'interface'",
    )
    .fetch_one(&scoped)
    .await
    .expect("read interface content type");
    let interface_id: Uuid =
        sqlx::query_scalar("SELECT id FROM dcim_interface WHERE device_id = $1")
            .bind(device_id)
            .fetch_one(&scoped)
            .await
            .expect("read interface id");
    sqlx::query(
        r#"
        INSERT INTO dcim_macaddress (
            id, mac_address, assigned_object_type_id, assigned_object_id
        )
        VALUES ($1, '00:11:22:33:44:99'::macaddr, $2, $3)
        "#,
    )
    .bind(Uuid::now_v7())
    .bind(content_type)
    .bind(interface_id)
    .execute(&scoped)
    .await
    .expect("insert a manually chosen MAC row");
    sqlx::query(
        r#"
        UPDATE dcim_interface SET primary_mac_address_id = (
            SELECT id FROM dcim_macaddress WHERE mac_address = '00:11:22:33:44:99'::macaddr
        ) WHERE id = $1
        "#,
    )
    .bind(interface_id)
    .execute(&scoped)
    .await
    .expect("set a manual primary MAC");

    let manual = repository
        .ingest(device_ingest_request(
            device_id,
            run_group,
            observation_time(20),
            vec![interface_facts(
                "eth0",
                Some("00:11:22:33:44:66"),
                None,
                None,
            )],
            None,
        ))
        .await
        .expect("ingest over a manual primary MAC");
    assert_eq!(manual.mac_address_count, 0);
    assert!(manual.conflict_count >= 1);
    let attached: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM dcim_macaddress WHERE mac_address = '00:11:22:33:44:66'::macaddr",
    )
    .fetch_one(&scoped)
    .await
    .expect("count the rejected MAC object");
    assert_eq!(
        attached, 0,
        "a rejected field must not create or attach a MAC object"
    );
    let primary: String = sqlx::query_scalar(
        "SELECT m.mac_address::text FROM dcim_interface i JOIN dcim_macaddress m ON m.id = i.primary_mac_address_id WHERE i.id = $1",
    )
    .bind(interface_id)
    .fetch_one(&scoped)
    .await
    .expect("read primary MAC after rejection");
    assert_eq!(primary, "00:11:22:33:44:99");

    sqlx::query(
        r#"
        UPDATE dcim_interface SET primary_mac_address_id = (
            SELECT id FROM dcim_macaddress WHERE mac_address = '00:11:22:33:44:55'::macaddr
        ) WHERE id = $1
        "#,
    )
    .bind(interface_id)
    .execute(&scoped)
    .await
    .expect("restore the collected primary MAC");
    let stale = repository
        .ingest(device_ingest_request(
            device_id,
            run_group,
            observation_time(-10),
            vec![interface_facts(
                "eth0",
                Some("00:11:22:33:44:77"),
                None,
                None,
            )],
            None,
        ))
        .await
        .expect("stale primary MAC observation");
    assert_eq!(stale.mac_address_count, 0);
    assert!(stale.skipped_count >= 1);
    let stale_attached: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM dcim_macaddress WHERE mac_address = '00:11:22:33:44:77'::macaddr",
    )
    .fetch_one(&scoped)
    .await
    .expect("count the stale MAC object");
    assert_eq!(
        stale_attached, 0,
        "a stale observation must not create or attach a MAC object"
    );

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn duplicate_multi_address_replay_preserves_ledger_and_manual_prefix() {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));
    let run_group = Uuid::now_v7();
    register_device_source(&scoped, run_group, device_id).await;
    let request = |offset, first: &str| {
        let mut iface = interface_facts("eth0", Some("00:11:22:33:44:55"), None, None);
        iface.addresses = vec![first.into(), first.into(), "2001:db8::1/64".into()];
        device_ingest_request(
            device_id,
            run_group,
            observation_time(offset),
            vec![iface],
            None,
        )
    };
    repository
        .ingest(request(20, "10.0.0.5/24"))
        .await
        .expect("seed addresses");
    repository
        .ingest(request(10, "10.0.0.5/24"))
        .await
        .expect("replay addresses");
    sqlx::query(
        "UPDATE ipam_ipaddress SET address = '10.0.0.5/16' WHERE host(address) = '10.0.0.5'",
    )
    .execute(&scoped)
    .await
    .expect("set manual prefix");
    repository
        .ingest(request(30, "10.0.0.5/16"))
        .await
        .expect("matching manual address");
    let (stored, value, timestamp): (String, Value, DateTime<Utc>) = sqlx::query_as(
        "SELECT a.address::text, f.observed_value, f.observed_at FROM ipam_ipaddress a JOIN inventory_collected_field f ON f.field_key = 'ip.' || a.id::text || '.address' WHERE host(a.address) = '10.0.0.5' AND f.inventory_id = $1",
    ).bind(device_id).fetch_one(&scoped).await.expect("read address and provenance");
    assert_eq!(stored, "10.0.0.5/16");
    assert_eq!(value, json!("10.0.0.5/24"));
    assert_eq!(timestamp, observation_time(20));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_ipaddress")
        .fetch_one(&scoped)
        .await
        .expect("count unique addresses");
    assert_eq!(count, 2);
    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn unassigned_manual_address_reports_no_applied_write() {
    assert_unassigned_address_rejected(false).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn unassigned_stale_address_reports_no_applied_write() {
    assert_unassigned_address_rejected(true).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn mixed_applied_and_manual_addresses_report_partial_outcome() {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let ip_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_ipaddress (id, address, status) VALUES ($1, '10.0.0.5/24', 'active')",
    )
    .bind(ip_id)
    .execute(&scoped)
    .await
    .expect("insert manual address");
    let mut item = interface_facts("eth0", None, None, None);
    item.addresses = vec!["10.0.0.5/24".into(), "10.0.0.6/24".into()];
    let response =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority))
            .ingest(device_ingest_request(
                device_id,
                Uuid::now_v7(),
                observation_time(0),
                vec![item],
                None,
            ))
            .await
            .expect("ingest mixed addresses");
    let group = response
        .groups
        .iter()
        .find(|group| group.group == "ip_addresses")
        .expect("IP group");
    assert_eq!(
        (
            response.ip_address_count,
            group.write.status,
            group.write.updated,
            group.write.skipped
        ),
        (1, CollectedFactsGroupStatus::Success, 1, 1)
    );
    assert_eq!(group.write.reason.as_deref(), Some("manual_override"));
    let assigned: Vec<(String, Option<Uuid>)> = sqlx::query_as(
        "SELECT address::text, assigned_object_id FROM ipam_ipaddress ORDER BY address",
    )
    .fetch_all(&scoped)
    .await
    .expect("read addresses");
    assert_eq!(assigned.len(), 2);
    assert_eq!(assigned[0], ("10.0.0.5/24".into(), None));
    assert_eq!(assigned[1].0, "10.0.0.6/24");
    assert!(assigned[1].1.is_some());
    let primary: Option<Uuid> =
        sqlx::query_scalar("SELECT primary_ip4_id FROM dcim_device WHERE id = $1")
            .bind(device_id)
            .fetch_one(&scoped)
            .await
            .expect("read primary");
    assert_eq!(primary, None);
    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn two_ipv4_addresses_on_one_interface_store_both_and_leave_primary_empty() {
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_collected_facts_tables(&pool, &schema).await;
    create_virtualization_tables(&pool, &schema).await;
    create_interface_tables(&pool, &schema).await;
    let scoped = scoped_pool(&schema).await;

    let device_id = Uuid::now_v7();
    sqlx::query("INSERT INTO dcim_device (id) VALUES ($1)")
        .bind(device_id)
        .execute(&scoped)
        .await
        .expect("insert device");
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));

    let response = repository
        .ingest(device_interface_request(
            device_id,
            Uuid::now_v7(),
            &["10.10.0.10/24", "10.10.0.11/24"],
        ))
        .await
        .expect("ingest two IPv4 addresses on one interface");
    assert_eq!(
        group_status(&response, "ip_addresses"),
        Some((CollectedFactsGroupStatus::Success, None))
    );
    assert_eq!(
        stored_addresses(&scoped, device_id).await,
        vec!["10.10.0.10/24", "10.10.0.11/24"],
        "both observed addresses are stored"
    );
    let primary: Option<Uuid> =
        sqlx::query_scalar("SELECT primary_ip4_id FROM dcim_device WHERE id = $1")
            .bind(device_id)
            .fetch_one(&scoped)
            .await
            .expect("read device primary IPv4");
    assert!(
        primary.is_none(),
        "two candidates on one interface are ambiguous and must not set primary"
    );

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn manual_primary_ipv4_survives_a_new_single_candidate() {
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_collected_facts_tables(&pool, &schema).await;
    create_virtualization_tables(&pool, &schema).await;
    create_interface_tables(&pool, &schema).await;
    let scoped = scoped_pool(&schema).await;

    let device_id = Uuid::now_v7();
    let manual_primary = Uuid::now_v7();
    sqlx::query("INSERT INTO dcim_device (id, primary_ip4_id) VALUES ($1, $2)")
        .bind(device_id)
        .bind(manual_primary)
        .execute(&scoped)
        .await
        .expect("insert device with a manual primary");
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));

    repository
        .ingest(device_interface_request(
            device_id,
            Uuid::now_v7(),
            &["10.10.0.20/24"],
        ))
        .await
        .expect("ingest one IPv4 candidate");
    let primary: Option<Uuid> =
        sqlx::query_scalar("SELECT primary_ip4_id FROM dcim_device WHERE id = $1")
            .bind(device_id)
            .fetch_one(&scoped)
            .await
            .expect("read device primary IPv4");
    assert_eq!(
        primary,
        Some(manual_primary),
        "an existing manual primary is never replaced"
    );

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn mixed_family_addresses_persist_once_and_a_true_singleton_sets_primary() {
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_collected_facts_tables(&pool, &schema).await;
    create_virtualization_tables(&pool, &schema).await;
    create_interface_tables(&pool, &schema).await;
    let scoped = scoped_pool(&schema).await;

    let device_id = Uuid::now_v7();
    sqlx::query("INSERT INTO dcim_device (id) VALUES ($1)")
        .bind(device_id)
        .execute(&scoped)
        .await
        .expect("insert device");
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));

    let response = repository
        .ingest(device_interface_request(
            device_id,
            Uuid::now_v7(),
            &[
                "10.10.0.30/24",
                "2001:DB8::30/64",
                "10.10.0.30/24",
                "2001:db8::30/64",
            ],
        ))
        .await
        .expect("ingest mixed families with duplicates");
    assert_eq!(
        stored_addresses(&scoped, device_id).await,
        vec!["10.10.0.30/24", "2001:db8::30/64"],
        "canonical equivalents collapse to one stored address per family"
    );
    let primary: Option<String> = sqlx::query_scalar(
        "SELECT address::text FROM ipam_ipaddress
         WHERE id = (SELECT primary_ip4_id FROM dcim_device WHERE id = $1)",
    )
    .bind(device_id)
    .fetch_optional(&scoped)
    .await
    .expect("read primary address");
    assert_eq!(
        primary.as_deref(),
        Some("10.10.0.30/24"),
        "one IPv4 candidate is unambiguous and sets the primary"
    );
    assert_eq!(
        group_status(&response, "ip_addresses"),
        Some((CollectedFactsGroupStatus::Success, None))
    );

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn conflicting_prefixes_reject_both_orders_before_any_write() {
    let (pool, scoped, schema, device_id) = collected_facts_device_fixture().await;
    let ip_id = Uuid::now_v7();
    sqlx::query("INSERT INTO ipam_ipaddress (id, address, status, description) VALUES ($1, '10.0.0.5/24', 'active', 'manual')")
        .bind(ip_id).execute(&scoped).await.expect("insert manual address");
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));
    for addresses in [
        vec!["10.0.0.5/24", "10.0.0.5/32"],
        vec!["10.0.0.5/32", "10.0.0.5/24"],
        vec!["2001:DB8::1/64", "2001:db8::1/128"],
        vec!["2001:db8::1/128", "2001:DB8::1/64"],
    ] {
        let error = repository
            .ingest(device_interface_request(
                device_id,
                Uuid::now_v7(),
                &addresses,
            ))
            .await
            .expect_err("conflicting prefixes must be rejected");
        assert!(
            matches!(&error, AppError::Validation(message) if message.contains("Conflicting CIDR prefixes"))
        );
        let response = crate::api::middleware::error::handle_app_error(error);
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    }
    let mut split = device_interface_request(device_id, Uuid::now_v7(), &["10.0.0.5/24"]);
    let mut second = split.interfaces.as_ref().unwrap()[0].clone();
    second.addresses = vec!["10.0.0.5/32".into()];
    split.interfaces.as_mut().unwrap().push(second);
    assert!(matches!(
        repository.ingest(split).await,
        Err(AppError::Validation(_))
    ));
    let interface_count: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_interface")
        .fetch_one(&scoped)
        .await
        .expect("count interfaces");
    let ledger_count: i64 = sqlx::query_scalar("SELECT count(*) FROM inventory_collected_field")
        .fetch_one(&scoped)
        .await
        .expect("count ledger rows");
    let rows: Vec<(Uuid, String, Option<Uuid>, String)> = sqlx::query_as(
        "SELECT id, address::text, assigned_object_id, description FROM ipam_ipaddress",
    )
    .fetch_all(&scoped)
    .await
    .expect("read existing IP");
    assert_eq!((interface_count, ledger_count), (0, 0));
    assert_eq!(
        rows,
        vec![(ip_id, "10.0.0.5/24".into(), None, "manual".into())]
    );
    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn invalid_address_rejects_the_request_before_any_write() {
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_collected_facts_tables(&pool, &schema).await;
    create_virtualization_tables(&pool, &schema).await;
    create_interface_tables(&pool, &schema).await;
    let scoped = scoped_pool(&schema).await;

    let device_id = Uuid::now_v7();
    sqlx::query("INSERT INTO dcim_device (id) VALUES ($1)")
        .bind(device_id)
        .execute(&scoped)
        .await
        .expect("insert device");
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));

    for invalid in [
        "10.10.0.40/33",
        "10.10.0.400/24",
        "not-an-address/24",
        "2001:db8::40/129",
    ] {
        let error = repository
            .ingest(device_interface_request(
                device_id,
                Uuid::now_v7(),
                &["10.10.0.41/24", invalid],
            ))
            .await
            .expect_err("invalid address must be rejected");
        assert!(
            matches!(error, AppError::Validation(_)),
            "unexpected error for {invalid}"
        );
    }

    let interfaces: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_interface WHERE device_id = $1")
            .bind(device_id)
            .fetch_one(&scoped)
            .await
            .expect("count interfaces after rejected requests");
    assert_eq!(interfaces, 0, "a rejected request writes no interface");
    let addresses: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_ipaddress")
        .fetch_one(&scoped)
        .await
        .expect("count addresses after rejected requests");
    assert_eq!(addresses, 0, "a rejected request writes no address");
    let provenance: i64 = sqlx::query_scalar("SELECT count(*) FROM inventory_collected_field")
        .fetch_one(&scoped)
        .await
        .expect("count provenance after rejected requests");
    assert_eq!(provenance, 0, "a rejected request records no provenance");

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn typed_disabled_address_flag_writes_no_addresses() {
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_collected_facts_tables(&pool, &schema).await;
    create_virtualization_tables(&pool, &schema).await;
    create_interface_tables(&pool, &schema).await;
    let scoped = scoped_pool(&schema).await;

    let device_id = Uuid::now_v7();
    sqlx::query("INSERT INTO dcim_device (id) VALUES ($1)")
        .bind(device_id)
        .execute(&scoped)
        .await
        .expect("insert device");
    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));

    let mut value = serde_json::to_value(device_interface_request(
        device_id,
        Uuid::now_v7(),
        &["10.10.0.50/24"],
    ))
    .expect("serialize request");
    value["write_policy"]["write_ip_addresses"] = json!(false);
    let request: CollectedFactsIngestRequest =
        serde_json::from_value(value).expect("typed request with a disabled address group");
    assert!(
        !request.write_policy.write_ip_addresses,
        "a typed false must survive deserialization"
    );

    let response = repository
        .ingest(request)
        .await
        .expect("ingest with disabled address group");
    assert_eq!(
        group_status(&response, "ip_addresses"),
        Some((
            CollectedFactsGroupStatus::Skipped,
            Some("write_policy_disabled".to_string())
        ))
    );
    let interfaces: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_interface WHERE device_id = $1")
            .bind(device_id)
            .fetch_one(&scoped)
            .await
            .expect("count interfaces");
    assert_eq!(interfaces, 1, "interfaces are still written");
    let addresses: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_ipaddress")
        .fetch_one(&scoped)
        .await
        .expect("count addresses");
    assert_eq!(addresses, 0, "a disabled address group writes no address");

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn primary_ipv4_update_only_fills_empty_values() {
    // The pre-split case called the crate-private `set_primary_ipv4` directly.
    // The same predicate runs inside the public interface write group: a single
    // IPv4 candidate fills an empty primary reference and never replaces a
    // stored one.
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_collected_facts_tables(&pool, &schema).await;
    create_virtualization_tables(&pool, &schema).await;
    create_interface_tables(&pool, &schema).await;
    create_job_token_tables(&pool, &schema).await;
    let scoped = scoped_pool(&schema).await;

    let existing_ip = Uuid::now_v7();
    let device_with_primary = Uuid::now_v7();
    let device_without_primary = Uuid::now_v7();
    let vm_with_primary = Uuid::now_v7();
    let vm_without_primary = Uuid::now_v7();
    sqlx::query("INSERT INTO dcim_device (id, primary_ip4_id) VALUES ($1, $2), ($3, NULL)")
        .bind(device_with_primary)
        .bind(existing_ip)
        .bind(device_without_primary)
        .execute(&scoped)
        .await
        .expect("insert device primary IP test rows");
    sqlx::query(
        "INSERT INTO virtualization_virtualmachine (id, primary_ip4_id) VALUES ($1, $2), ($3, NULL)",
    )
    .bind(vm_with_primary)
    .bind(existing_ip)
    .bind(vm_without_primary)
    .execute(&scoped)
    .await
    .expect("insert virtual machine primary IP test rows");

    let repository =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));
    // One address per host: an address already assigned to another object is a
    // reported conflict, never stolen into this host's primary reference.
    for (kind, inventory_id, address) in [
        (
            CollectedFactsInventoryKind::Device,
            device_with_primary,
            "10.0.0.5/24",
        ),
        (
            CollectedFactsInventoryKind::Device,
            device_without_primary,
            "10.0.0.6/24",
        ),
        (
            CollectedFactsInventoryKind::VirtualMachine,
            vm_with_primary,
            "10.0.0.7/24",
        ),
        (
            CollectedFactsInventoryKind::VirtualMachine,
            vm_without_primary,
            "10.0.0.8/24",
        ),
    ] {
        let mut request = device_ingest_request(
            inventory_id,
            Uuid::now_v7(),
            observation_time(0),
            vec![interface_facts("eth0", None, None, Some(address))],
            None,
        );
        request.inventory_kind = kind;
        request.virtual_disks = None;
        request.write_policy = write_only("interfaces");
        request.write_policy.write_ip_addresses = true;
        let response = repository
            .ingest(request)
            .await
            .expect("ingest one IPv4 candidate");
        assert_eq!(response.ip_address_count, 1, "{kind:?}");
    }

    let device_values: HashMap<Uuid, Option<Uuid>> =
        sqlx::query_as("SELECT id, primary_ip4_id FROM dcim_device")
            .fetch_all(&scoped)
            .await
            .expect("read device primary IPv4 values")
            .into_iter()
            .collect();
    let vm_values: HashMap<Uuid, Option<Uuid>> =
        sqlx::query_as("SELECT id, primary_ip4_id FROM virtualization_virtualmachine")
            .fetch_all(&scoped)
            .await
            .expect("read virtual machine primary IPv4 values")
            .into_iter()
            .collect();
    let collected_device_ip: Uuid =
        sqlx::query_scalar("SELECT primary_ip4_id FROM dcim_device WHERE id = $1")
            .bind(device_without_primary)
            .fetch_one(&scoped)
            .await
            .expect("read filled device primary");
    let collected_vm_ip: Uuid = sqlx::query_scalar(
        "SELECT primary_ip4_id FROM virtualization_virtualmachine WHERE id = $1",
    )
    .bind(vm_without_primary)
    .fetch_one(&scoped)
    .await
    .expect("read filled virtual machine primary");

    scoped.close().await;
    drop_test_schema(&pool, &schema).await;

    assert_eq!(device_values.len(), 2);
    assert_eq!(device_values[&device_with_primary], Some(existing_ip));
    assert_eq!(
        device_values[&device_without_primary],
        Some(collected_device_ip)
    );
    assert_eq!(vm_values.len(), 2);
    assert_eq!(vm_values[&vm_with_primary], Some(existing_ip));
    assert_eq!(vm_values[&vm_without_primary], Some(collected_vm_ip));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn concurrent_platform_conflict_returns_winner() {
    // The pre-split case resolved the platform through the crate-private
    // `resolve_platform`. The same resolution and advisory lock run inside the
    // public platform write group, so the case ingests on a connection whose
    // `application_name` makes the lock wait observable.
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_platform_table(&pool, &schema).await;
    create_collected_facts_tables(&pool, &schema).await;
    create_job_token_tables(&pool, &schema).await;
    let setup = scoped_pool(&schema).await;
    let device_id = Uuid::now_v7();
    sqlx::query("INSERT INTO dcim_device (id) VALUES ($1)")
        .bind(device_id)
        .execute(&setup)
        .await
        .expect("insert ingest target");

    let winner_id = Uuid::now_v7();
    let mut winner_tx = pool.begin().await.expect("begin winning platform insert");
    set_search_path(&mut winner_tx, &schema).await;
    sqlx::query(
        r#"
        INSERT INTO dcim_platform (
            id, custom_field_data, name, slug, description, manufacturer_id,
            level, lft, rght, tree_id, comments
        )
        VALUES ($1, '{}'::jsonb, 'Concurrent Linux', 'concurrent-linux', '', NULL,
                0, 1, 2, 1, '')
        "#,
    )
    .bind(winner_id)
    .execute(&mut *winner_tx)
    .await
    .expect("insert uncommitted winning platform");

    let application_name = format!("collected-facts-conflict-{}", Uuid::now_v7().simple());
    let resolver = {
        let schema = schema.clone();
        let name = application_name.clone();
        tokio::spawn(async move {
            let scoped = scoped_pool_named(&schema, &name).await;
            let repository = SqlxCollectedFactsRepository::new(
                scoped.clone(),
                Arc::new(PlaybookChildScanAuthority),
            );
            let mut request =
                device_ingest_request(device_id, Uuid::now_v7(), observation_time(0), vec![], None);
            request.platform = Some(platform("Concurrent Linux", "concurrent-linux"));
            request.write_policy = write_only("platform");
            let response = repository
                .ingest(request)
                .await
                .map_err(|error| error.to_string())?;
            scoped.close().await;
            response
                .platform_id
                .ok_or_else(|| "platform was not resolved".to_string())
        })
    };
    let observed_conflict_wait = wait_for_transaction_lock(&pool, &application_name).await;
    winner_tx
        .commit()
        .await
        .expect("commit winning platform insert");
    let resolved_id = resolver
        .await
        .expect("join concurrent resolver")
        .expect("resolve concurrent platform");
    setup.close().await;
    drop_test_schema(&pool, &schema).await;

    assert!(
        observed_conflict_wait,
        "resolver never reached the concurrent unique-key conflict"
    );
    assert_eq!(resolved_id, winner_id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn concurrent_new_platforms_receive_distinct_tree_ids() {
    // Two concurrent public ingests of different platforms must serialize the
    // platform resolution and receive distinct ids and tree ids.
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_platform_table(&pool, &schema).await;
    create_collected_facts_tables(&pool, &schema).await;
    create_job_token_tables(&pool, &schema).await;
    let mut query = sqlx::QueryBuilder::<Postgres>::new("CREATE FUNCTION ");
    query.push(&schema).push(
        r#".delay_platform_insert()
        RETURNS trigger
        LANGUAGE plpgsql
        AS $$
        BEGIN
            PERFORM pg_sleep(0.2);
            RETURN NEW;
        END;
        $$
        "#,
    );
    query
        .build()
        .execute(&pool)
        .await
        .expect("create platform insert delay function");
    let mut query = sqlx::QueryBuilder::<Postgres>::new(
        "CREATE TRIGGER delay_platform_insert BEFORE INSERT ON ",
    );
    query
        .push(&schema)
        .push(".dcim_platform FOR EACH ROW EXECUTE FUNCTION ")
        .push(&schema)
        .push(".delay_platform_insert()");
    query
        .build()
        .execute(&pool)
        .await
        .expect("create platform insert delay trigger");

    let setup = scoped_pool(&schema).await;
    let devices = [Uuid::now_v7(), Uuid::now_v7()];
    for device_id in devices {
        sqlx::query("INSERT INTO dcim_device (id) VALUES ($1)")
            .bind(device_id)
            .execute(&setup)
            .await
            .expect("insert platform test target");
    }
    setup.close().await;

    let barrier = Arc::new(Barrier::new(3));
    let mut resolvers = Vec::new();
    for (device_id, name, slug) in [
        (devices[0], "Concurrent A", "concurrent-a"),
        (devices[1], "Concurrent B", "concurrent-b"),
    ] {
        let resolver_schema = schema.clone();
        let resolver_barrier = Arc::clone(&barrier);
        let application_name = format!("collected-facts-platform-{}", Uuid::now_v7().simple());
        resolvers.push(tokio::spawn(async move {
            let scoped = scoped_pool_named(&resolver_schema, &application_name).await;
            let repository = SqlxCollectedFactsRepository::new(
                scoped.clone(),
                Arc::new(PlaybookChildScanAuthority),
            );
            let mut request =
                device_ingest_request(device_id, Uuid::now_v7(), observation_time(0), vec![], None);
            request.platform = Some(platform(name, slug));
            request.write_policy = write_only("platform");
            resolver_barrier.wait().await;
            let response = repository
                .ingest(request)
                .await
                .map_err(|error| error.to_string())?;
            scoped.close().await;
            response
                .platform_id
                .ok_or_else(|| "platform was not resolved".to_string())
        }));
    }
    barrier.wait().await;
    let first = resolvers
        .remove(0)
        .await
        .expect("join first platform resolver");
    let second = resolvers
        .remove(0)
        .await
        .expect("join second platform resolver");
    let mut query =
        sqlx::QueryBuilder::<Postgres>::new("SELECT COUNT(*), COUNT(DISTINCT tree_id) FROM ");
    query.push(&schema).push(".dcim_platform");
    let counts = query
        .build_query_as::<(i64, i64)>()
        .fetch_one(&pool)
        .await
        .expect("read allocated platform tree IDs");
    drop_test_schema(&pool, &schema).await;

    let first_id = first.expect("resolve first platform");
    let second_id = second.expect("resolve second platform");
    assert_ne!(first_id, second_id);
    assert_eq!(counts, (2, 2));
}
