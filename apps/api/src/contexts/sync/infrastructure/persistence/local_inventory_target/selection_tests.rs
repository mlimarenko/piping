use super::*;
use std::collections::BTreeSet;
use std::sync::Arc;

use crate::contexts::sync::application::inventory_pull::preview_selected_pull;
use crate::contexts::sync::domain::inventory_selection::PullSelection;
use crate::contexts::sync::domain::inventory_sync::{SourcePage, inventory_source_seal};
use crate::contexts::sync::domain::source_catalogue::{
    AccessGrant, CapabilityGrant, RelationCardinality, ScalarType, SourceCatalogue, SourceCoverage,
    SourceFieldConstraints, SourceFieldSchema, SourceOperation, SourceResourceSchema,
    SourceValueSchema,
};
use crate::contexts::sync::domain::{
    InventorySource, MappingConfiguration, Provider, ProviderType,
};
use crate::contexts::sync::infrastructure::persistence::{
    MappingConfigurationRepository, ProviderRepository, SqlxMappingConfigurationRepository,
    SqlxProviderRepository,
};
use futures_util::future::BoxFuture;
use serde_json::json;

struct Source(Vec<SourceRecord>);

impl inventory_source_seal::Sealed for Source {}

impl InventorySource for Source {
    fn supported_entities(&self) -> Vec<SourceEntity> {
        vec![SourceEntity::new(InventoryEntity::VirtualMachine.source_key()).unwrap()]
    }

    fn catalogue(&self) -> Result<SourceCatalogue, AppError> {
        Ok(SourceCatalogue {
            coverage: SourceCoverage::Complete,
            resources: vec![SourceResourceSchema {
                entity: self.supported_entities()[0].clone(),
                operations: BTreeSet::from([SourceOperation::ReadPage]),
                unmapped_operations: BTreeSet::new(),
                fields: ["name", "vcpus", "memory", "cluster"]
                    .into_iter()
                    .map(|name| SourceFieldSchema {
                        name: name.into(),
                        value: match name {
                            "cluster" => SourceValueSchema::Relation {
                                target: SourceEntity::new(InventoryEntity::Cluster.source_key())
                                    .unwrap(),
                                cardinality: RelationCardinality::One,
                            },
                            name => SourceValueSchema::Scalar {
                                scalar: match name {
                                    "vcpus" => ScalarType::Number,
                                    "memory" => ScalarType::Integer,
                                    _ => ScalarType::Text,
                                },
                            },
                        },
                        required: false,
                        nullable: true,
                        read_only: true,
                        constraints: SourceFieldConstraints::default(),
                        unit: None,
                        description: String::new(),
                    })
                    .collect(),
                event_model: None,
            }],
        })
    }

    fn credential_grant(&self) -> CapabilityGrant {
        CapabilityGrant::new(
            AccessGrant::known([SourceOperation::ReadPage]),
            AccessGrant::known(["name", "vcpus", "memory", "cluster"].map(str::to_owned)),
        )
    }

    async fn fetch_page(
        &self,
        _: &SourceEntity,
        cursor: Option<&str>,
    ) -> Result<SourcePage, AppError> {
        assert!(cursor.is_none());
        Ok(SourcePage {
            records: self.0.clone(),
            next_cursor: None,
        })
    }
}

struct Permit;
impl InventoryCommitAuthorisation for Permit {
    fn ensure_owned(&self) -> BoxFuture<'_, Result<(), AppError>> {
        Box::pin(async { Ok(()) })
    }
    fn ensure_operation_access(
        &self,
        _: InventoryCommitOperation,
    ) -> BoxFuture<'_, Result<(), AppError>> {
        Box::pin(async { Ok(()) })
    }
    fn ensure_reference_access(&self, _: Uuid, _: Value) -> BoxFuture<'_, Result<(), AppError>> {
        Box::pin(async { Ok(()) })
    }
    fn ensure_mutation_access(
        &self,
        _: Action,
        _: Uuid,
        _: Value,
    ) -> BoxFuture<'_, Result<(), AppError>> {
        Box::pin(async { Ok(()) })
    }
}

async fn save_version(
    repo: &SqlxMappingConfigurationRepository,
    document: &MappingConfigDocument,
) -> Result<(), AppError> {
    let configuration = MappingConfiguration {
        logical_id: document.reference.logical_id,
        version_id: document.reference.version_id,
        name: document.name.clone(),
        description: document.description.clone(),
        source_provider_id: document.source_provider_id,
        target: document.target.clone(),
        status: document.status,
        direction: document.direction,
        conflict_mode: document.conflict_mode,
        absence_policy: document.absence_policy,
        selection: document.selection.clone(),
        created_by: document.created_by,
        created_at: document.created_at,
        retired_at: document.retired_at,
    };
    repo.insert_new_version(
        &configuration,
        &document.entity_mappings,
        &document.field_mappings,
    )
    .await
}

async fn job(pool: &PgPool, document: &MappingConfigDocument) -> Result<SyncJob, AppError> {
    let job = SyncJob {
        id: Uuid::now_v7(),
        provider_id: document.source_provider_id,
        mapping_version: document.reference.to_wire(),
        status: SyncStatus::Running,
        started_at: Some(chrono::Utc::now()),
        finished_at: None,
        stats: json!({}),
    };
    sqlx::query("INSERT INTO sync_job(id,provider_id,mapping_version,status,started_at,stats) VALUES ($1,$2,$3,'running',$4,'{}'::jsonb)")
        .bind(job.id).bind(job.provider_id).bind(&job.mapping_version).bind(job.started_at)
        .execute(pool).await?;
    Ok(job)
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL with integrated migrations and PIPING_DATABASE__URL"]
async fn inventory_selection_native_apply_and_stale_version()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let pool = PgPool::connect(&std::env::var("PIPING_DATABASE__URL")?).await?;
    let domain = Uuid::now_v7();
    SqlxProviderRepository::new(pool.clone())
        .create(Provider {
            id: domain,
            domain_id: domain,
            name: format!("selection-{domain}"),
            provider_type: ProviderType::Netbox,
            config: json!({}),
            is_enabled: false,
        })
        .await?;
    let mut document = super::tests::assessment_config(
        InventoryEntity::VirtualMachine,
        domain,
        &["name", "vcpus", "memory"],
    );
    document.reference.logical_id = Uuid::now_v7();
    document.selection = Some(PullSelection {
        filters: BTreeMap::new(),
    });
    document
        .field_mappings
        .retain(|field| ["name", "vcpus", "memory"].contains(&field.target_field.as_str()));
    document.entity_mappings[0].mapping_config_logical_id = document.reference.logical_id;
    document.entity_mappings[0].id = Uuid::now_v7();
    for field in &mut document.field_mappings {
        field.entity_mapping_id = document.entity_mappings[0].id;
    }
    let repo = SqlxMappingConfigurationRepository::new(pool.clone());
    save_version(&repo, &document).await?;
    let document = repo
        .get_document(document.reference.logical_id, document.reference.version_id)
        .await?
        .unwrap();
    let vm = Uuid::now_v7();
    let ip = Uuid::now_v7();
    let tag = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    InventoryMutationContext::internal(InternalMutationOrigin::SnapshotRun(Uuid::now_v7()))?
        .scope(write_transaction::initialize(&mut tx))
        .await?;
    sqlx::query("INSERT INTO ipam_ipaddress (id,address,status,dns_name,description,comments,custom_field_data) VALUES ($1,$2::inet,'active','','','','{}')")
        .bind(ip)
        .bind(format!("198.18.{}.{}/32", ip.as_bytes()[14], ip.as_bytes()[15]))
        .execute(&mut *tx).await?;
    sqlx::query("INSERT INTO inventory_tag (id,name,slug) VALUES ($1,$2,$2)")
        .bind(tag)
        .bind(format!("keep-{tag}"))
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO virtualization_virtualmachine (id,name,status,vcpus,memory,comments,primary_ip4_id,description,interface_count,virtual_disk_count,serial,start_on_boot,tags,custom_field_data) VALUES ($1,$2,'active',1,512,'keep',$3,'',0,0,'','',$4,'{}')")
        .bind(vm).bind(format!("before-{vm}")).bind(ip).bind(vec![tag.to_string()]).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO sync_inventory_binding(domain_id,source_entity,external_id,target_entity,local_id) VALUES ($1,$2,'1',$3,$4)")
        .bind(domain).bind(InventoryEntity::VirtualMachine.source_key()).bind(InventoryEntity::VirtualMachine.target_key()).bind(vm)
        .execute(&mut *tx).await?;
    tx.commit().await?;

    let selected_name = format!("selected-{vm}");
    let record = |id, source_domain, name: String| {
        super::tests::provider_record(
            source_domain,
            InventoryEntity::VirtualMachine,
            id,
            json!({"name": name, "vcpus": 4, "memory": 2048, "comments":"must-not-apply", "tags":[]}),
        )
    };
    let source = Source(vec![
        record("1", domain, selected_name.clone()),
        record("2", Uuid::now_v7(), "foreign".into()),
    ]);
    let target = LocalInventoryCatalog::new(pool.clone());
    let (selection, batch) = preview_selected_pull(&source, &target, &document).await?;
    assert_eq!(selection.stats().included, 1);
    assert_eq!(selection.stats().excluded, 1);
    let done = target
        .commit_pull(CommitPull {
            job: job(&pool, &document).await?,
            batch,
            traversal: None,
            authorisation: Arc::new(Permit),
            completion_actor: None,
        })
        .await?;
    assert_eq!(done.status, SyncStatus::Completed);
    let metadata: Value = sqlx::query_scalar(
        "SELECT metadata FROM sync_job_step WHERE job_id=$1 AND step_key='selection'",
    )
    .bind(done.id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(metadata["selection"]["included"], 1);
    assert_eq!(metadata["selection"]["excluded"], 1);
    let values: (String, String, i32, String, Option<Uuid>, Vec<String>) = sqlx::query_as(
        "SELECT name,vcpus::text,memory,comments,primary_ip4_id,tags FROM virtualization_virtualmachine WHERE id=$1",
    ).bind(vm).fetch_one(&pool).await?;
    assert_eq!(
        values,
        (
            selected_name.clone(),
            "4.00".into(),
            2048,
            "keep".into(),
            Some(ip),
            vec![tag.to_string()]
        )
    );
    let unbound = Source(vec![record("3", domain, "unbound".into())]);
    let error = match preview_selected_pull(&unbound, &target, &document).await {
        Err(error) => error,
        Ok(_) => panic!("unbound VM must not be inserted"),
    };
    assert!(error.to_string().contains("binding.update_only"), "{error}");
    let stale_source = Source(vec![record("1", domain, format!("stale-{vm}"))]);
    let (_, stale_batch) = preview_selected_pull(&stale_source, &target, &document).await?;
    let stale_job = job(&pool, &document).await?;
    let mut next = document.clone();
    next.reference.version_id += 1;
    next.entity_mappings[0].mapping_config_version_id = next.reference.version_id;
    next.entity_mappings[0].id = Uuid::now_v7();
    for field in &mut next.field_mappings {
        field.id = Uuid::now_v7();
        field.entity_mapping_id = next.entity_mappings[0].id;
    }
    let mut cluster_field = next.field_mappings[0].clone();
    cluster_field.id = Uuid::now_v7();
    cluster_field.source_field = "cluster".into();
    cluster_field.target_field = "cluster".into();
    cluster_field.forward_transform_json =
        json!({"op": "identity", "args": [{"field": "cluster"}]});
    next.field_mappings.push(cluster_field);
    save_version(&repo, &next).await?;
    let error = target
        .commit_pull(CommitPull {
            job: stale_job,
            batch: stale_batch,
            traversal: None,
            authorisation: Arc::new(Permit),
            completion_actor: None,
        })
        .await
        .expect_err("retired preview cannot write");
    assert!(
        error.to_string().contains("sync.selection_mapping_changed"),
        "{error}"
    );
    let name: String =
        sqlx::query_scalar("SELECT name FROM virtualization_virtualmachine WHERE id=$1")
            .bind(vm)
            .fetch_one(&pool)
            .await?;
    assert_eq!(name, selected_name);
    let bindings: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sync_inventory_binding WHERE domain_id=$1")
            .bind(domain)
            .fetch_one(&pool)
            .await?;
    assert_eq!(bindings, 1);
    let current = repo
        .get_document(next.reference.logical_id, next.reference.version_id)
        .await?
        .unwrap();
    let missing_cluster = Source(vec![super::tests::provider_record(
        domain,
        InventoryEntity::VirtualMachine,
        "1",
        json!({"name": "must-not-write", "vcpus": 8, "memory": 4096, "cluster": {"id": 987654}}),
    )]);
    let error = match preview_selected_pull(&missing_cluster, &target, &current).await {
        Err(error) => error,
        Ok(_) => panic!("missing cluster binding must block preview"),
    };
    assert!(
        error.to_string().contains("target_reference_missing"),
        "{error}"
    );
    let name: String =
        sqlx::query_scalar("SELECT name FROM virtualization_virtualmachine WHERE id=$1")
            .bind(vm)
            .fetch_one(&pool)
            .await?;
    assert_eq!(name, selected_name);
    Ok(())
}
