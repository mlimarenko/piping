use super::unowned_fixture::{
    create_ledger_tables, create_test_schema, drop_test_schema, scoped_pool, test_pool,
};
use super::*;

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn ingest_records_provenance_and_protects_manual_values_unowned_field_emptiness() {
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_ledger_tables(&pool, &schema).await;
    let scoped = scoped_pool(&schema).await;
    let mut tx = scoped.begin().await.expect("begin transaction");
    let inventory_id = Uuid::now_v7();
    let observation = FieldObservation {
        source_kind: "playbook_run".to_string(),
        source_id: Uuid::now_v7(),
        observed_at: Utc::now(),
    };
    let cases = [
        (
            "platform_id",
            json!(Uuid::now_v7()),
            FieldDecision::ManualOverride,
        ),
        ("platform_id", Value::Null, FieldDecision::Apply),
        (
            "device_type_id",
            json!(Uuid::now_v7()),
            FieldDecision::ManualOverride,
        ),
        ("serial", json!("manual"), FieldDecision::ManualOverride),
        ("serial", json!(""), FieldDecision::Apply),
        ("resources.vcpus", json!(0), FieldDecision::ManualOverride),
        ("resources.vcpus", json!(1), FieldDecision::ManualOverride),
        (
            "resources.memory",
            json!(4096),
            FieldDecision::ManualOverride,
        ),
        ("resources.disk", Value::Null, FieldDecision::Apply),
        ("ansible", json!({}), FieldDecision::Apply),
        ("ansible", Value::Null, FieldDecision::Apply),
        (
            "ansible",
            json!({"manual": true}),
            FieldDecision::ManualOverride,
        ),
        ("ansible", json!([]), FieldDecision::ManualOverride),
        (
            "virtual_disk.data.size",
            json!(0),
            FieldDecision::ManualOverride,
        ),
        (
            "virtual_disk.data.description",
            json!("manual"),
            FieldDecision::ManualOverride,
        ),
    ];
    for (field, current, expected) in cases {
        let decision = SqlxCollectedFactsRepository::decide_field(
            &mut tx,
            CollectedFactsInventoryKind::VirtualMachine,
            inventory_id,
            field,
            &current,
            &observation,
        )
        .await
        .expect("decide field without ledger");
        assert_eq!(decision, expected, "{field}: {current}");
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM inventory_collected_field")
        .fetch_one(&mut *tx)
        .await
        .expect("count ledger entries");
    assert_eq!(count, 0, "decisions never acquire ownership");
    tx.rollback().await.expect("rollback");
    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn ingest_records_provenance_and_protects_manual_values_unowned_invalid_evidence() {
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_ledger_tables(&pool, &schema).await;
    let scoped = scoped_pool(&schema).await;
    let mut tx = scoped.begin().await.expect("begin transaction");
    let host = Uuid::now_v7();
    let foreign_host = Uuid::now_v7();
    let group = Uuid::now_v7();
    let deleted_group = Uuid::now_v7();
    let foreign_run = Uuid::now_v7();
    let deleted_run = Uuid::now_v7();
    let at = DateTime::<Utc>::from_timestamp(Utc::now().timestamp(), 0).unwrap();
    sqlx::query("INSERT INTO playbook_run_group (id) VALUES ($1), ($2)")
        .bind(group)
        .bind(deleted_group)
        .execute(&mut *tx)
        .await
        .expect("insert retained group");
    for (run, source_host) in [(foreign_run, foreign_host), (deleted_run, host)] {
        sqlx::query("INSERT INTO playbook_run (id, run_group_id, target_kind, target_id, source_kind, source_id) VALUES ($1, $2, 'connection_target', $3, 'virtual_machine', $4)")
            .bind(run)
            .bind(group)
            .bind(Uuid::now_v7())
            .bind(source_host)
            .execute(&mut *tx)
            .await
            .expect("insert host run");
    }
    sqlx::query("DELETE FROM playbook_run WHERE id = $1")
        .bind(deleted_run)
        .execute(&mut *tx)
        .await
        .expect("delete historical run");
    sqlx::query("DELETE FROM playbook_run_group WHERE id = $1")
        .bind(deleted_group)
        .execute(&mut *tx)
        .await
        .expect("delete historical group");
    let observation = FieldObservation {
        source_kind: "playbook_run".to_string(),
        source_id: Uuid::now_v7(),
        observed_at: at + chrono::Duration::seconds(1),
    };
    for (field, source_kind, source_id, value) in [
        ("sql_null", "playbook_run", foreign_run, None),
        ("json_null", "playbook_run", foreign_run, Some(Value::Null)),
        ("unknown", "other", foreign_run, Some(json!(9))),
        ("deleted", "playbook_run", deleted_run, Some(json!(9))),
        ("deleted_group", "run_group", deleted_group, Some(json!(9))),
        ("foreign_run", "playbook_run", foreign_run, Some(json!(9))),
        ("foreign_group", "run_group", group, Some(json!(9))),
    ] {
        sqlx::query("INSERT INTO inventory_collected_field (inventory_kind, inventory_id, field_key, source_kind, source_id, observed_at, observed_value) VALUES ('virtual_machine', $1, $2, $3, $4, $5, $6)")
            .bind(host)
            .bind(field)
            .bind(source_kind)
            .bind(source_id)
            .bind(at)
            .bind(value.clone())
            .execute(&mut *tx)
            .await
            .expect("insert evidence");
        let outcome = SqlxCollectedFactsRepository::collected_field_decision(
            &mut tx,
            CollectedFactsInventoryKind::VirtualMachine,
            host,
            field,
            &json!(9),
            &json!(9),
            &observation,
            false,
        )
        .await
        .expect("decide unowned nonempty value");
        assert_eq!(outcome.decision, FieldDecision::ManualOverride, "{field}");
        assert!(!outcome.source_conflict, "{field}");
        let changed = SqlxCollectedFactsRepository::collected_field_decision(
            &mut tx,
            CollectedFactsInventoryKind::VirtualMachine,
            host,
            field,
            &json!(9),
            &json!(10),
            &observation,
            false,
        )
        .await
        .expect("decide changed unowned value");
        assert_eq!(changed.decision, FieldDecision::ManualOverride, "{field}");
        assert!(!changed.source_conflict, "{field}");
        let stored: (String, Uuid, Option<Value>, DateTime<Utc>) = sqlx::query_as(
            "SELECT source_kind, source_id, observed_value, observed_at FROM inventory_collected_field WHERE inventory_kind = 'virtual_machine' AND inventory_id = $1 AND field_key = $2",
        )
        .bind(host)
        .bind(field)
        .fetch_one(&mut *tx)
        .await
        .expect("read unchanged evidence");
        assert_eq!(stored, (source_kind.to_string(), source_id, value, at));
    }
    for field in ["sql_null", "json_null"] {
        for (is_default, expected) in [
            (false, FieldDecision::ManualOverride),
            (true, FieldDecision::Apply),
        ] {
            let outcome = SqlxCollectedFactsRepository::collected_field_decision(
                &mut tx,
                CollectedFactsInventoryKind::VirtualMachine,
                host,
                field,
                &Value::Null,
                &json!("new"),
                &observation,
                is_default,
            )
            .await
            .expect("decide child default");
            assert_eq!(outcome.decision, expected, "{field}, {is_default}");
        }
    }
    tx.rollback().await.expect("rollback");
    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL (run with the dev stack or in coverage:backend)"]
async fn ingest_records_provenance_and_protects_manual_values_unowned_valid_history() {
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_ledger_tables(&pool, &schema).await;
    let scoped = scoped_pool(&schema).await;
    let mut tx = scoped.begin().await.expect("begin transaction");
    let host = Uuid::now_v7();
    let group = Uuid::now_v7();
    let historical_run = Uuid::now_v7();
    let current_run = Uuid::now_v7();
    let at = DateTime::<Utc>::from_timestamp(Utc::now().timestamp(), 0).unwrap();
    sqlx::query("INSERT INTO playbook_run_group (id) VALUES ($1)")
        .bind(group)
        .execute(&mut *tx)
        .await
        .expect("insert retained group");
    sqlx::query("INSERT INTO playbook_run (id, run_group_id, target_kind, target_id, source_kind, source_id) VALUES ($1, $2, 'connection_target', $3, 'device', $4)")
        .bind(historical_run)
        .bind(group)
        .bind(Uuid::now_v7())
        .bind(host)
        .execute(&mut *tx)
        .await
        .expect("insert historical host run");
    for (field, source_kind, source_id) in [
        ("historical_run", "playbook_run", historical_run),
        ("historical_group", "run_group", group),
    ] {
        sqlx::query("INSERT INTO inventory_collected_field (inventory_kind, inventory_id, field_key, source_kind, source_id, observed_at, observed_value) VALUES ('device', $1, $2, $3, $4, $5, $6)")
            .bind(host)
            .bind(field)
            .bind(source_kind)
            .bind(source_id)
            .bind(at)
            .bind(json!(9))
            .execute(&mut *tx)
            .await
            .expect("insert historical evidence");
        for (offset, current, incoming, incoming_source, expected, conflict) in [
            (
                1,
                json!(9),
                json!(10),
                "playbook_run",
                FieldDecision::Apply,
                source_kind != "playbook_run",
            ),
            (
                1,
                json!(9),
                json!(9),
                "playbook_run",
                FieldDecision::Apply,
                false,
            ),
            (
                0,
                json!(9),
                json!(10),
                "playbook_run",
                FieldDecision::Stale,
                false,
            ),
            (
                -1,
                json!(9),
                json!(10),
                "playbook_run",
                FieldDecision::Stale,
                false,
            ),
            (
                1,
                Value::Null,
                json!(10),
                "playbook_run",
                FieldDecision::ManualOverride,
                false,
            ),
            (
                1,
                json!(9),
                json!(10),
                "run_group",
                FieldDecision::Apply,
                source_kind != "run_group",
            ),
        ] {
            let observation = FieldObservation {
                source_kind: incoming_source.to_string(),
                source_id: current_run,
                observed_at: at + chrono::Duration::seconds(offset),
            };
            let outcome = SqlxCollectedFactsRepository::collected_field_decision(
                &mut tx,
                CollectedFactsInventoryKind::Device,
                host,
                field,
                &current,
                &incoming,
                &observation,
                current.is_null(),
            )
            .await
            .expect("decide historical evidence");
            assert_eq!(outcome.decision, expected, "{field}, offset {offset}");
            assert_eq!(
                outcome.source_conflict, conflict,
                "{field}, offset {offset}"
            );
        }
        let stored: (String, Uuid, Value, DateTime<Utc>) = sqlx::query_as(
            "SELECT source_kind, source_id, observed_value, observed_at FROM inventory_collected_field WHERE inventory_kind = 'device' AND inventory_id = $1 AND field_key = $2",
        )
        .bind(host)
        .bind(field)
        .fetch_one(&mut *tx)
        .await
        .expect("read unchanged history");
        assert_eq!(stored, (source_kind.to_string(), source_id, json!(9), at));
    }
    tx.rollback().await.expect("rollback");
    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
}
