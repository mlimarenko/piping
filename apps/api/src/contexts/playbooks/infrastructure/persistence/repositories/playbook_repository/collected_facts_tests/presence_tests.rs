use super::*;
use crate::contexts::playbooks::domain::{
    InventorySelection, JobTemplate, LaunchSpec, ProjectRevision, ProjectSource, ResolvedTarget,
    RevisionSelection, catalog, resolve_parameters, resolve_vars_schema,
};

fn runtime_digest() -> String {
    format!("sha256:{}", "1".repeat(64))
}

fn launch(request: &CollectedFactsIngestRequest) -> (LaunchSpec, ProjectRevision) {
    let revision = catalog::vetted_revision();
    let manifest: catalog::CatalogManifest = serde_yml::from_slice(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../ansible/playbooks/piping-playbooks.yaml"
    )))
    .unwrap();
    let definition = manifest
        .system_entries()
        .find(|entry| entry.slug == "system-auto-update-inventory")
        .unwrap()
        .template_definition()
        .unwrap();
    let template = JobTemplate {
        id: catalog::job_id("system-auto-update-inventory"),
        enabled: true,
        name: definition.name,
        project_id: catalog::project_id(),
        workdir: ".".into(),
        playbook_paths: definition.playbook_paths,
        revision: RevisionSelection::Current,
        inventory: InventorySelection::Managed {
            target_set_id: Uuid::now_v7(),
        },
        vars_schema: definition.vars_schema,
        options: definition.options,
        execution_environment_id: Uuid::now_v7(),
    };
    let capability = catalog::certify_child_scan(
        &template,
        &ProjectSource::System {
            key: catalog::CATALOG_API_VERSION.into(),
        },
        &revision,
    );
    assert!(capability.is_some());
    let schema = resolve_vars_schema(&template.vars_schema, &revision.entries).unwrap();
    let mut options = template.options;
    options.extra_vars =
        resolve_parameters(schema.as_ref(), &json!({}), &json!({}), &Default::default())
            .unwrap()
            .effective;
    let spec = LaunchSpec {
        catalog_capability: capability,
        template_id: template.id,
        project_id: template.project_id,
        revision_id: revision.revision_id,
        tree_sha256: revision.tree_sha256.clone(),
        execution_environment_id: template.execution_environment_id,
        image: "example.test/collector".into(),
        image_digest: runtime_digest(),
        workdir: template.workdir,
        playbook_paths: template.playbook_paths,
        inventory: template.inventory,
        vars_schema: schema,
        options,
        targets: vec![ResolvedTarget {
            hostname: "fixture-host".into(),
            target_id: Some(request.connection_target_id),
            source_id: Some(request.inventory_id),
        }],
    };
    assert!(catalog::has_certified_child_scan(&spec, &revision.entries));
    (spec, revision)
}

async fn fixture(kind: CollectedFactsInventoryKind) -> (PgPool, PgPool, String, Uuid) {
    let pool = test_pool().await;
    let schema = create_test_schema(&pool).await;
    create_collected_facts_tables(&pool, &schema).await;
    create_virtualization_tables(&pool, &schema).await;
    create_interface_tables(&pool, &schema).await;
    create_job_token_tables(&pool, &schema).await;
    let scoped = scoped_pool(&schema).await;
    let host = Uuid::now_v7();
    let sql = match kind {
        CollectedFactsInventoryKind::Device => "INSERT INTO dcim_device (id) VALUES ($1)",
        CollectedFactsInventoryKind::VirtualMachine => {
            "INSERT INTO virtualization_virtualmachine (id) VALUES ($1)"
        }
    };
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(host)
        .execute(&scoped)
        .await
        .unwrap();
    (pool, scoped, schema, host)
}

fn request(
    kind: CollectedFactsInventoryKind,
    host: Uuid,
    offset: i64,
    populated: bool,
) -> CollectedFactsIngestRequest {
    CollectedFactsIngestRequest {
        run_group_id: Uuid::now_v7(),
        run_id: Uuid::now_v7(),
        connection_target_id: Uuid::now_v7(),
        inventory_kind: kind,
        inventory_id: host,
        target_name: None,
        platform: None,
        hardware: None,
        interfaces: Some(if populated {
            vec![CollectedInterfaceFacts {
                name: "eth0".into(),
                enabled: Some(true),
                ..Default::default()
            }]
        } else {
            vec![]
        }),
        virtual_disks: (kind == CollectedFactsInventoryKind::VirtualMachine).then(|| {
            if populated {
                vec![CollectedDiskFacts {
                    name: "/dev/vda".into(),
                    size_mb: Some(10_240),
                    description: Some("root volume".into()),
                }]
            } else {
                vec![]
            }
        }),
        write_policy: CollectedFactsWritePolicy {
            write_platform: false,
            write_device_type: false,
            write_serial: false,
            write_resources: false,
            write_ansible_custom_fields: false,
            ..Default::default()
        },
        collection: ["interfaces", "virtual_disks"]
            .into_iter()
            .map(|group| {
                (
                    group.into(),
                    CollectedFactsCollectionOutcome {
                        status: CollectedFactsCollectionStatus::Complete,
                        reason: None,
                    },
                )
            })
            .collect(),
        observed_at: Some(
            Utc::now() - chrono::Duration::hours(2) + chrono::Duration::seconds(offset),
        ),
        raw_facts: None,
    }
}

async fn mint(
    pool: &PgPool,
    request: &CollectedFactsIngestRequest,
    spec: &LaunchSpec,
    revision: &ProjectRevision,
) -> Uuid {
    sqlx::query(
        "INSERT INTO playbook_project_revision VALUES ($1,$2,$3,$4) ON CONFLICT DO NOTHING",
    )
    .bind(revision.project_id)
    .bind(revision.revision_id)
    .bind(&revision.tree_sha256)
    .bind(json!(revision.entries))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO playbook_run_group (id, requested_by_user_id, launch_spec) VALUES ($1,$2,$3)",
    )
    .bind(request.run_group_id)
    .bind(Uuid::now_v7())
    .bind(json!(spec))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO playbook_run (id,run_group_id,target_kind,target_id,source_kind,source_id) VALUES ($1,$2,'connection_target',$3,$4,$5)")
        .bind(request.run_id).bind(request.run_group_id).bind(request.connection_target_id).bind(request.inventory_kind.as_token()).bind(request.inventory_id).execute(pool).await.unwrap();
    let token = Uuid::now_v7();
    sqlx::query("INSERT INTO playbook_job_token (id,run_id,target_kind,target_id,source_kind,source_id,status,expires_at,metadata) VALUES ($1,$2,'connection_target',$3,$4,$5,'active',now()+interval '5 minutes','{\"audience\":\"sandbox\"}')")
        .bind(token).bind(request.run_id).bind(request.connection_target_id).bind(request.inventory_kind.as_token()).bind(request.inventory_id).execute(pool).await.unwrap();
    token
}

async fn ingest(
    repo: &SqlxCollectedFactsRepository,
    pool: &PgPool,
    request: CollectedFactsIngestRequest,
) -> CollectedFactsIngestResponse {
    let (spec, revision) = launch(&request);
    let token = mint(pool, &request, &spec, &revision).await;
    ingest_collected_facts_with_receipt(repo, pool, token, request)
        .await
        .unwrap()
}

async fn ledger(pool: &PgPool, host: Uuid) -> Vec<(String, Uuid, DateTime<Utc>, Value, bool)> {
    sqlx::query_as("SELECT field_key, source_id, observed_at, observed_value, absent FROM inventory_collected_field WHERE inventory_id=$1 AND right(field_key,9)='.presence' ORDER BY field_key")
        .bind(host).fetch_all(pool).await.unwrap()
}

async fn finish(pool: PgPool, scoped: PgPool, schema: String) {
    scoped.close().await;
    drop_test_schema(&pool, &schema).await;
    pool.close().await;
}

pub(super) async fn trusted_children_and_reappearance() {
    for kind in [
        CollectedFactsInventoryKind::Device,
        CollectedFactsInventoryKind::VirtualMachine,
    ] {
        let (pool, scoped, schema, host) = fixture(kind).await;
        let repo =
            SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority))
                .with_approved_inventory_runtime_digests(&[runtime_digest()]);
        let first = request(kind, host, 0, true);
        let first_run = first.run_id;
        ingest(&repo, &scoped, first).await;
        let original = ledger(&scoped, host).await;
        assert_eq!(
            original.len(),
            if kind == CollectedFactsInventoryKind::Device {
                1
            } else {
                2
            }
        );
        assert!(original.iter().all(|row| !row.4 && row.1 == first_run));
        let interface_table = match kind {
            CollectedFactsInventoryKind::Device => "dcim_interface",
            CollectedFactsInventoryKind::VirtualMachine => "virtualization_vminterface",
        };
        let parent_column = match kind {
            CollectedFactsInventoryKind::Device => "device_id",
            CollectedFactsInventoryKind::VirtualMachine => "virtual_machine_id",
        };
        let interface_id: Uuid = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT id FROM {interface_table} WHERE {parent_column}=$1"
        )))
        .bind(host)
        .fetch_one(&scoped)
        .await
        .unwrap();
        let mut manual = request(kind, host, 10, true);
        manual.interfaces.as_mut().unwrap()[0].name = "manual".into();
        // Create outside the collector, then update it through ordinary facts.
        sqlx::query(sqlx::AssertSqlSafe(format!("INSERT INTO {interface_table} (id,name,_name,{parent_column}) VALUES (uuidv7(),'manual','manual',$1)"))).bind(host).execute(&scoped).await.unwrap();
        if kind == CollectedFactsInventoryKind::VirtualMachine {
            sqlx::query("INSERT INTO virtualization_virtualdisk (id,custom_field_data,name,description,size,virtual_machine_id) VALUES (uuidv7(),'{}','manualdisk','',10,$1)").bind(host).execute(&scoped).await.unwrap();
            manual
                .virtual_disks
                .as_mut()
                .unwrap()
                .push(CollectedDiskFacts {
                    name: "manualdisk".into(),
                    size_mb: Some(10_240),
                    description: None,
                });
        }
        ingest(&repo, &scoped, manual).await;
        assert_eq!(
            ledger(&scoped, host).await.len(),
            original.len(),
            "updating a manual row never claims it"
        );
        let snapshot: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT to_jsonb(i) FROM {interface_table} i WHERE id=$1"
        )))
        .bind(interface_id)
        .fetch_one(&scoped)
        .await
        .unwrap();
        sqlx::query("INSERT INTO ipam_ipaddress (id,address,status,assigned_object_id) VALUES (uuidv7(),'192.0.2.1/24','active',$1)").bind(interface_id).execute(&scoped).await.unwrap();
        let empty = request(kind, host, 20, false);
        let empty_run = empty.run_id;
        let (mut captured, revision) = launch(&empty);
        // The current EE UUID need not identify the captured execution contents.
        captured.execution_environment_id = Uuid::now_v7();
        let token = mint(&scoped, &empty, &captured, &revision).await;
        ingest_collected_facts_with_receipt(&repo, &scoped, token, empty)
            .await
            .unwrap();
        let absent = ledger(&scoped, host).await;
        assert!(absent.iter().all(|row| row.4 && row.1 == empty_run));
        for (old, new) in original.iter().zip(&absent) {
            assert_eq!(old.3, new.3, "last present values survive absence");
        }
        let unchanged: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT to_jsonb(i) FROM {interface_table} i WHERE id=$1"
        )))
        .bind(interface_id)
        .fetch_one(&scoped)
        .await
        .unwrap();
        assert_eq!(snapshot, unchanged);
        let links: i64 =
            sqlx::query_scalar("SELECT count(*) FROM ipam_ipaddress WHERE assigned_object_id=$1")
                .bind(interface_id)
                .fetch_one(&scoped)
                .await
                .unwrap();
        assert_eq!(links, 1);
        ingest(&repo, &scoped, request(kind, host, 30, true)).await;
        assert!(
            ledger(&scoped, host).await.iter().all(|row| !row.4),
            "new certified run clears reappearance"
        );
        if kind == CollectedFactsInventoryKind::VirtualMachine {
            let mut missing_size = request(kind, host, 40, true);
            missing_size.virtual_disks.as_mut().unwrap()[0].size_mb = None;
            ingest(&repo, &scoped, missing_size).await;
            assert!(ledger(&scoped, host).await.iter().all(|row| !row.4));
            let size_absent: bool = sqlx::query_scalar("SELECT absent FROM inventory_collected_field WHERE inventory_id=$1 AND field_key='virtual_disk./dev/vda.size'").bind(host).fetch_one(&scoped).await.unwrap();
            assert!(
                size_absent,
                "missing size is a field absence, not child absence"
            );
        }
        finish(pool, scoped, schema).await;
    }
}

pub(super) async fn scan_and_authority_guards() {
    let (pool, scoped, schema, host) = fixture(CollectedFactsInventoryKind::VirtualMachine).await;
    let repo =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority))
            .with_approved_inventory_runtime_digests(&[runtime_digest()]);
    ingest(
        &repo,
        &scoped,
        request(CollectedFactsInventoryKind::VirtualMachine, host, 0, true),
    )
    .await;
    for (index, variant) in [
        "omitted",
        "partial",
        "error",
        "disabled",
        "invalid",
        "ambiguous",
        "unscoped",
        "native",
        "uncertified",
        "runtime",
        "env",
        "secret",
        "schema",
        "argv",
        "entrypoint",
        "copied",
        "collect_off",
        "write_off",
        "preview",
        "internal",
    ]
    .into_iter()
    .enumerate()
    {
        let before = ledger(&scoped, host).await;
        let mut req = request(
            CollectedFactsInventoryKind::VirtualMachine,
            host,
            100 + index as i64,
            false,
        );
        let (mut spec, revision) = launch(&req);
        match variant {
            "omitted" => {
                req.interfaces = None;
                req.virtual_disks = None;
            }
            "partial" | "error" => {
                for outcome in req.collection.values_mut() {
                    outcome.status = if variant == "partial" {
                        CollectedFactsCollectionStatus::Partial
                    } else {
                        CollectedFactsCollectionStatus::Error
                    };
                    outcome.reason = Some(CollectedFactsCollectionReason::ProjectionLoss);
                }
            }
            "disabled" => {
                req.write_policy.write_interfaces = false;
                req.write_policy.write_virtual_disks = false;
            }
            "invalid" => {
                req.interfaces = Some(vec![CollectedInterfaceFacts::default()]);
                req.virtual_disks = Some(vec![CollectedDiskFacts::default()]);
            }
            "ambiguous" => {
                req.interfaces = Some(vec![
                    CollectedInterfaceFacts {
                        name: "dup".into(),
                        ..Default::default()
                    };
                    2
                ]);
                req.virtual_disks = Some(vec![
                    CollectedDiskFacts {
                        name: "dup".into(),
                        ..Default::default()
                    };
                    2
                ]);
            }
            "native" => {
                spec.inventory = InventorySelection::Native {
                    sources: vec!["inventory.yml".into()],
                    ssh_record_id: None,
                }
            }
            "uncertified" => spec.catalog_capability = None,
            "runtime" => spec.image_digest = format!("sha256:{}", "2".repeat(64)),
            "env" => {
                spec.options
                    .env
                    .insert("ANSIBLE_CONFIG".into(), "/override".into());
            }
            "secret" => {
                spec.options
                    .secret_refs
                    .insert("INPUT".into(), Uuid::now_v7());
            }
            "schema" => spec.vars_schema = None,
            "argv" => spec.options.argv.push("--check".into()),
            "entrypoint" => spec.playbook_paths = vec!["other.yml".into()],
            "copied" => spec.project_id = Uuid::now_v7(),
            "collect_off" | "write_off" => {
                let flag = if variant == "collect_off" {
                    "collect"
                } else {
                    "write"
                };
                for group in ["interfaces", "virtual_disks"] {
                    spec.options.extra_vars[format!("piping_inventory_{flag}_{group}")] =
                        json!(false);
                }
            }
            "preview" => spec.options.extra_vars["piping_inventory_preview"] = json!(true),
            _ => {}
        }
        let token = mint(&scoped, &req, &spec, &revision).await;
        if variant == "internal" {
            sqlx::query("UPDATE playbook_run_group SET requested_by_user_id=NULL WHERE id=$1")
                .bind(req.run_group_id)
                .execute(&scoped)
                .await
                .unwrap();
        }
        if variant == "unscoped" {
            repo.ingest(req).await.unwrap();
        } else {
            ingest_collected_facts_with_receipt(&repo, &scoped, token, req)
                .await
                .unwrap();
        }
        assert_eq!(
            before,
            ledger(&scoped, host).await,
            "{variant} never advances child presence"
        );
    }
    let empty_policy =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority));
    let before = ledger(&scoped, host).await;
    ingest(
        &empty_policy,
        &scoped,
        request(
            CollectedFactsInventoryKind::VirtualMachine,
            host,
            200,
            false,
        ),
    )
    .await;
    assert_eq!(
        before,
        ledger(&scoped, host).await,
        "empty runtime policy is observation-only"
    );
    finish(pool, scoped, schema).await;
}

pub(super) async fn prior_owner_and_manual_guards() {
    for variant in [
        "manual",
        "stale",
        "foreign",
        "missing_run",
        "uncertified",
        "missing_revision",
        "cross_host",
    ] {
        let (pool, scoped, schema, host) = fixture(CollectedFactsInventoryKind::Device).await;
        let repo =
            SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority))
                .with_approved_inventory_runtime_digests(&[runtime_digest()]);
        let first = request(CollectedFactsInventoryKind::Device, host, 0, true);
        let prior = first.run_id;
        ingest(&repo, &scoped, first).await;
        let before = ledger(&scoped, host).await;
        match variant {
            "manual" => {
                sqlx::query(
                    "UPDATE dcim_interface SET description='manual edit' WHERE device_id=$1",
                )
                .bind(host)
                .execute(&scoped)
                .await
                .unwrap();
            }
            "foreign" => {
                sqlx::query("UPDATE inventory_collected_field SET source_kind='external' WHERE inventory_id=$1 AND right(field_key,9)='.presence'").bind(host).execute(&scoped).await.unwrap();
            }
            "missing_run" => {
                sqlx::query("DELETE FROM playbook_run WHERE id=$1")
                    .bind(prior)
                    .execute(&scoped)
                    .await
                    .unwrap();
            }
            "uncertified" => {
                sqlx::query(
                    "UPDATE playbook_run_group SET launch_spec=launch_spec-'catalog_capability'",
                )
                .execute(&scoped)
                .await
                .unwrap();
            }
            "missing_revision" => {
                sqlx::query("DELETE FROM playbook_project_revision")
                    .execute(&scoped)
                    .await
                    .unwrap();
            }
            "cross_host" => {
                sqlx::query("UPDATE playbook_run SET source_id=$1 WHERE id=$2")
                    .bind(Uuid::now_v7())
                    .bind(prior)
                    .execute(&scoped)
                    .await
                    .unwrap();
            }
            _ => {}
        }
        let protected = ledger(&scoped, host).await;
        let next = request(
            CollectedFactsInventoryKind::Device,
            host,
            if variant == "stale" { -10 } else { 20 },
            false,
        );
        let (spec, revision) = launch(&next);
        let token = mint(&scoped, &next, &spec, &revision).await;
        // Both runs refer to the same deleted immutable revision.
        if variant == "missing_revision" {
            sqlx::query("DELETE FROM playbook_project_revision")
                .execute(&scoped)
                .await
                .unwrap();
        }
        ingest_collected_facts_with_receipt(&repo, &scoped, token, next)
            .await
            .unwrap();
        assert_eq!(
            protected,
            ledger(&scoped, host).await,
            "{variant} owner evidence is preserved"
        );
        assert_eq!(
            before.iter().map(|row| &row.3).collect::<Vec<_>>(),
            protected.iter().map(|row| &row.3).collect::<Vec<_>>()
        );
        finish(pool, scoped, schema).await;
    }
}

pub(super) async fn child_write_failure_is_atomic() {
    let (pool, scoped, schema, host) = fixture(CollectedFactsInventoryKind::VirtualMachine).await;
    let repo =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority))
            .with_approved_inventory_runtime_digests(&[runtime_digest()]);
    ingest(
        &repo,
        &scoped,
        request(CollectedFactsInventoryKind::VirtualMachine, host, 0, true),
    )
    .await;
    let before = ledger(&scoped, host).await;
    sqlx::raw_sql("ALTER TABLE virtualization_vminterface ADD CHECK (name <> 'write-fail'); ALTER TABLE virtualization_virtualdisk ADD CHECK (name <> 'write-fail');").execute(&scoped).await.unwrap();
    let mut req = request(CollectedFactsInventoryKind::VirtualMachine, host, 20, false);
    req.interfaces = Some(vec![CollectedInterfaceFacts {
        name: "write-fail".into(),
        ..Default::default()
    }]);
    req.virtual_disks = Some(vec![CollectedDiskFacts {
        name: "write-fail".into(),
        ..Default::default()
    }]);
    let response = ingest(&repo, &scoped, req).await;
    assert!(
        response.ingested,
        "HTTP/generic success is not reconciliation authority"
    );
    for group in ["interfaces", "virtual_disks"] {
        let outcome = response
            .groups
            .iter()
            .find(|outcome| outcome.group == group)
            .unwrap();
        assert_eq!(outcome.write.status, CollectedFactsGroupStatus::Error);
        assert_eq!(outcome.write.reason.as_deref(), Some("write_failed"));
    }
    assert_eq!(before, ledger(&scoped, host).await);
    finish(pool, scoped, schema).await;
}

/// A later certified COMPLETE scan that omits a previously seen child and
/// supplies no observation time must not reconcile that child to absence.
///
/// Absence is authorized by the caller's own timestamp; the resolved server
/// time is only stored and returned. The pre-split `prepare_ingest` wrote the
/// fallback back into the request, which made `complete_child_group` accept a
/// scan that never said when it observed anything.
pub(super) async fn omitted_observed_at_never_reconciles_absence() {
    let (pool, scoped, schema, host) = fixture(CollectedFactsInventoryKind::Device).await;
    let repo =
        SqlxCollectedFactsRepository::new(scoped.clone(), Arc::new(PlaybookChildScanAuthority))
            .with_approved_inventory_runtime_digests(&[runtime_digest()]);
    let first = request(CollectedFactsInventoryKind::Device, host, 0, true);
    let first_run = first.run_id;
    ingest(&repo, &scoped, first).await;
    let before = ledger(&scoped, host).await;
    assert_eq!(before.len(), 1);
    assert!(before.iter().all(|row| !row.4 && row.1 == first_run));

    // Certified run, COMPLETE interface collection, the prior child unseen and
    // no caller-supplied observation time.
    let mut second = request(CollectedFactsInventoryKind::Device, host, 20, false);
    second.observed_at = None;
    second.collection = [(
        "interfaces".to_string(),
        CollectedFactsCollectionOutcome {
            status: CollectedFactsCollectionStatus::Complete,
            reason: None,
        },
    )]
    .into_iter()
    .collect();
    let started = Utc::now();
    let response = ingest(&repo, &scoped, second).await;
    let finished = Utc::now();

    assert_eq!(
        ledger(&scoped, host).await,
        before,
        "a scan without a supplied observation time never advances absence"
    );
    assert!(
        response.observed_at >= started && response.observed_at <= finished,
        "an omitted observation time is resolved by the server, not by the caller"
    );
    assert!(response.ingested);
    finish(pool, scoped, schema).await;
}
