//! Product boundary tests for selection preview: real REST, RBAC and PostgreSQL,
//! with a disposable loopback source that returns synthetic VM observations.
mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Request, State},
    http::{Method, StatusCode},
    middleware::{self, Next},
    routing::get,
};
use chrono::Utc;
use piping_backend::contexts::sync::domain::inventory_sync::InventoryIdentity;
use piping_backend::contexts::sync::domain::{
    ConflictMode, EntityMapping, FieldMapping, InventoryEntity, MappingConfiguration,
    MappingConfigurationStatus, MappingDirection, MappingTarget, Provider, ProviderType,
};
use piping_backend::contexts::sync::infrastructure::persistence::{
    MappingConfigurationRepository, ProviderRepository,
};
use piping_inventory_domain::inventory::application::mutation_context::{
    InternalMutationOrigin, InventoryMutationContext,
};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::write_transaction;
use serde_json::{Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone, Default)]
struct Feed {
    requests: Arc<AtomicUsize>,
    mutations: Arc<AtomicUsize>,
    pause: Arc<AtomicBool>,
    visited: Arc<Notify>,
    proceed: Arc<Notify>,
    records: Arc<Vec<Value>>,
}

struct Source {
    base_url: String,
    feed: Feed,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Source {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Source {
    async fn start(records: Vec<Value>) -> TestResult<Self> {
        let feed = Feed {
            records: Arc::new(records),
            ..Feed::default()
        };
        let received = feed.clone();
        let app = Router::new()
            .route("/api/schema/", get(schema))
            .route("/api/virtualization/virtual-machines/", get(records_page))
            .with_state(feed.clone())
            .layer(middleware::from_fn(move |request: Request, next: Next| {
                received.requests.fetch_add(1, Ordering::SeqCst);
                if request.method() != Method::GET {
                    received.mutations.fetch_add(1, Ordering::SeqCst);
                }
                next.run(request)
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve synthetic VM source");
        });
        Ok(Self {
            base_url: format!("http://{address}"),
            feed,
            server,
        })
    }
}

async fn schema() -> Json<Value> {
    Json(json!({
        "openapi":"3.0.0",
        "paths": {
            "/api/virtualization/virtual-machines/": {"get": {}},
            "/api/virtualization/virtual-machines/{id}/": {"get": {
                "responses": {"200":{"content":{"application/json":{"schema":{
                    "$ref":"#/components/schemas/VirtualMachine"
                }}}}}
            }}
        },
        "components": {"schemas":{
            "VirtualMachine":{"type":"object","properties":{
                "id":{"type":"integer"}, "name":{"type":"string"},
                "memory":{"type":"integer"}, "vcpus":{"type":"number"},
                "pool":{"type":"string"}, "cluster":{"type":"object"}
            }}
        }}
    }))
}

async fn records_page(State(feed): State<Feed>) -> Json<Value> {
    if feed.pause.swap(false, Ordering::SeqCst) {
        feed.visited.notify_one();
        feed.proceed.notified().await;
    }
    Json(json!({
        "count": feed.records.len(), "next": null, "previous": null,
        "results": feed.records.as_ref()
    }))
}

async fn create_source(h: &isolated_app::Harness, source: &Source) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    h.state.repositories.sync_providers.create(Provider {
        id,
        domain_id: id,
        name: format!("preview-fixture-{id}"),
        provider_type: ProviderType::Netbox,
        config: json!({"base_url":source.base_url, "sync_mode":"pull_only", "api_token":Uuid::now_v7().to_string()}),
        is_enabled: true,
    }).await?;
    Ok(id)
}

async fn rule(
    h: &isolated_app::Harness,
    source: Uuid,
    logical_id: Uuid,
    version: i32,
    predicates: &[&str],
    cluster: bool,
) -> TestResult {
    let vm = InventoryEntity::VirtualMachine;
    let now = Utc::now();
    let configuration = MappingConfiguration {
        logical_id,
        version_id: version,
        name: "Bound preview fixture".into(),
        description: None,
        source_provider_id: source,
        target: MappingTarget::LocalInventory,
        status: MappingConfigurationStatus::Active,
        direction: MappingDirection::Pull,
        conflict_mode: ConflictMode::SourceWins,
        absence_policy: Default::default(),
        selection: Some(serde_json::from_value(json!({
            "filters": {(vm.source_key()): {
                "include": predicates.iter().map(|field| {
                    json!({"field":field,"equals":"match"})
                }).collect::<Vec<_>>()
            }}
        }))?),
        created_by: None,
        created_at: now,
        retired_at: None,
    };
    let entity = EntityMapping {
        id: Uuid::now_v7(),
        mapping_config_logical_id: logical_id,
        mapping_config_version_id: version,
        source_entity: vm.source_key().into(),
        target_entity: vm.target_key(),
        enabled: true,
        created_at: now,
    };
    let fields: Vec<_> = ["name", "cluster"]
        .into_iter()
        .filter(|field| cluster || *field == "name")
        .map(|field| FieldMapping {
            id: Uuid::now_v7(),
            entity_mapping_id: entity.id,
            source_field: field.into(),
            target_field: field.into(),
            forward_transform_json: json!({"op":"identity","args":[{"field":field}]}),
            reverse_transform_json: None,
            round_trip_critical: false,
            created_at: now,
        })
        .collect();
    h.state
        .repositories
        .sync_mapping_configurations
        .insert_new_version(&configuration, &[entity], &fields)
        .await?;
    Ok(())
}

async fn bind_fixture(
    h: &isolated_app::Harness,
    source: Uuid,
    entity: InventoryEntity,
    n: u128,
    external_id: &str,
) -> TestResult<Uuid> {
    let id = Uuid::from_u128(n);
    let mut tx = h.state.db_pool.begin().await?;
    InventoryMutationContext::internal(InternalMutationOrigin::SnapshotRun(Uuid::now_v7()))?
        .scope(write_transaction::initialize(&mut tx))
        .await?;
    if entity == InventoryEntity::VirtualMachine {
        insert_vm(&mut tx, id, &format!("native-{n}")).await?;
    } else {
        sqlx::query(
            "INSERT INTO virtualization_cluster(id,name,status,comments,description,custom_field_data,type_id) \
             SELECT $1,$2,'active','','','{}',id FROM virtualization_clustertype \
             WHERE slug='virtualization'",
        ).bind(id).bind(format!("native-cluster-{n}")).execute(&mut *tx).await?;
    }
    sqlx::query(
        "INSERT INTO sync_inventory_binding(domain_id,source_entity,external_id,target_entity,local_id) \
         VALUES($1,$2,$3,$4,$5)",
    ).bind(source).bind(entity.source_key()).bind(external_id).bind(entity.target_key()).bind(id)
     .execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(id)
}

async fn insert_vm(connection: &mut sqlx::PgConnection, id: Uuid, name: &str) -> TestResult {
    sqlx::query(
        "INSERT INTO virtualization_virtualmachine \
         (id,name,status,comments,description,interface_count,virtual_disk_count,serial,start_on_boot,custom_field_data) \
         VALUES($1,$2,'active','','',0,0,'','','{}')",
    )
    .bind(id)
    .bind(name)
    .execute(connection)
    .await?;
    Ok(())
}

async fn policy(h: &isolated_app::Harness, user: Uuid, mut document: Value) -> TestResult {
    document["name"] = json!(format!("preview fixture {}", Uuid::now_v7()));
    document["subjects"] = json!([format!("user:{user}")]);
    document["enabled"] = json!(true);
    let body = document.to_string();
    let (status, bytes) = common::request_with_auth(
        &h.app,
        "POST",
        "/api/v1/admin/access-control/policies",
        Some(body.as_str()),
        Some(h.cookie.as_str()),
        None,
    )
    .await?;
    assert!(
        status.is_success(),
        "{status}: {}",
        String::from_utf8_lossy(&bytes)
    );
    Ok(())
}

async fn reader(
    h: &isolated_app::Harness,
    source: Uuid,
    source_read: bool,
) -> TestResult<(Uuid, String)> {
    let user = Uuid::now_v7();
    let username = format!("preview-fixture-{user}");
    sqlx::query("INSERT INTO identity_user (id,username,email,status,auth_source) VALUES($1,$2,$3,'active','local')")
        .bind(user).bind(&username).bind(format!("{username}@test.local")).execute(&h.state.db_pool).await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) \
         SELECT $1,c.password_hash,now() FROM auth_user_credential c \
         JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2",
    )
    .bind(user)
    .bind(common::TEST_ADMIN_USERNAME)
    .execute(&h.state.db_pool)
    .await?;
    policy(h, user, json!({
        "effect":"allow", "resource_types":["inventory"], "actions":["EXECUTE"], "resources":["inventory:*"]
    })).await?;
    policy(h, user, json!({
        "effect":"allow", "resource_types":["connection_target"], "actions":["READ"], "resources":["*"]
    })).await?;
    if source_read {
        grant_source_read(h, user, source).await?;
    }
    let cookie = common::login_and_get_cookie(&h.app, &username, common::TEST_ADMIN_PASSWORD)
        .await
        .ok_or("preview reader login failed")?;
    Ok((user, cookie))
}

async fn grant_source_read(h: &isolated_app::Harness, user: Uuid, source: Uuid) -> TestResult {
    policy(
        h,
        user,
        json!({
            "effect":"allow", "resource_types":["inventory"], "actions":["READ"],
            "resources":[format!("inventory:source:{source}")]
        }),
    )
    .await
}

async fn grant_native_read(h: &isolated_app::Harness, user: Uuid, ids: &[Uuid]) -> TestResult {
    policy(
        h,
        user,
        json!({
            "effect":"allow", "resource_types":["inventory"], "actions":["READ"],
            "resources":ids.iter().map(|id| format!("inventory:{id}")).collect::<Vec<_>>()
        }),
    )
    .await
}

fn path(rule: Uuid, query: &str) -> String {
    format!("/api/v1/sync/mapping-configurations/{rule}:1/selection-preview{query}")
}

async fn request(app: &Router, cookie: &str, uri: &str) -> TestResult<(StatusCode, Value)> {
    let (status, body) =
        common::request_with_auth(app, "POST", uri, None, Some(cookie), None).await?;
    Ok((status, serde_json::from_slice(&body)?))
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and Redis and uses a synthetic loopback source"]
async fn saved_bound_preview_and_pasted_sample_keep_separate_authority() -> TestResult {
    let h = isolated_app::harness("pip475_preview_seam", 14).await?;
    let result = preview_authority_seam(&h).await;
    let cleanup = isolated_app::shutdown(h).await;
    result?;
    cleanup
}

async fn preview_authority_seam(h: &isolated_app::Harness) -> TestResult {
    let remote = Source::start(vec![json!({"id":701175,"name":"match"})]).await?;
    let source = create_source(h, &remote).await?;
    let logical_id = Uuid::now_v7();
    rule(h, source, logical_id, 1, &["name"], false).await?;
    let vm_kind = InventoryEntity::VirtualMachine;
    let local = bind_fixture(h, source, vm_kind, 175, "701175").await?;
    let (user, cookie) = reader(h, source, true).await?;
    grant_native_read(h, user, &[local]).await?;

    let bound_path = path(logical_id, "?limit=1");
    let (status, saved) = request(&h.app, &cookie, &bound_path).await?;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["scope"], "visible_bound_virtual_machines");
    assert_eq!(saved["mapping_version"], format!("{logical_id}:1"));
    assert_eq!(saved["items"][0]["local_id"], local.to_string());
    assert_eq!(saved["items"][0]["reason"], json!({"reason": "matched"}));
    let source_reads = remote.feed.requests.load(Ordering::SeqCst);
    assert_eq!(source_reads, 2);

    let sample_path = "/api/v1/sync/mapping-configurations/preview";
    let target = vm_kind.target_key();
    let draft = json!({
        "mapping_config": {
            "name": "Unsaved transform",
            "source_provider_id": source,
            "target": {"kind": "local_inventory"},
            "direction": "pull",
            "conflict_mode": "source_wins",
            "entity_mappings": [{
                "source_entity": vm_kind.source_key(),
                "target_entity": target.as_str(),
                "field_mappings": [{
                    "source_field": "name",
                    "target_field": "name",
                    "forward_transform": {"operator": "trim", "args": {"field": "name"}}
                }]
            }]
        },
        "sample_record": {"name": "  pasted draft  "}
    })
    .to_string();
    let post_sample = || {
        common::request_with_auth(
            &h.app,
            "POST",
            sample_path,
            Some(draft.as_str()),
            Some(cookie.as_str()),
            None,
        )
    };
    assert_eq!(post_sample().await?.0, StatusCode::FORBIDDEN);
    for (action, effect) in [("READ", "allow"), ("EXECUTE", "deny")] {
        policy(
            h,
            user,
            json!({
                "effect":effect, "resource_types":["inventory"], "actions":[action],
                "resources":["inventory:*"]
            }),
        )
        .await?;
    }
    let (status, bytes) = post_sample().await?;
    let pasted: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(status, StatusCode::OK, "{pasted}");
    assert_eq!(pasted["result"][target.as_str()]["name"], "pasted draft");
    assert!(pasted.get("items").is_none());
    assert!(pasted.get("total").is_none());
    assert_eq!(
        request(&h.app, &cookie, &bound_path).await?.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(remote.feed.requests.load(Ordering::SeqCst), source_reads);
    assert_eq!(remote.feed.mutations.load(Ordering::SeqCst), 0);
    let versions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mapping_configurations WHERE logical_id=$1")
            .bind(logical_id)
            .fetch_one(&h.state.db_pool)
            .await?;
    assert_eq!(versions, 1);
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and Redis and uses a synthetic loopback source"]
async fn bound_selection_preview_filters_before_count_and_page() -> TestResult {
    let h = isolated_app::harness("pip486_bound_page", 14).await?;
    let result = filters_before_count_and_page(&h).await;
    let cleanup = isolated_app::shutdown(h).await;
    result?;
    cleanup
}

async fn filters_before_count_and_page(h: &isolated_app::Harness) -> TestResult {
    let remote = Source::start(vec![
        json!({"id":701100,"name":"match"}),
        json!({"id":701103}),
        json!({"id":701102,"name":"no"}),
        json!({"id":701104,"name":"match"}),
        json!({"id":701101,"name":"match"}),
        json!({"id":701105,"name":"match"}),
        json!({"id":701106,"name":"match"}),
    ])
    .await?;
    let source = create_source(h, &remote).await?;
    let selection = Uuid::now_v7();
    rule(h, source, selection, 1, &["name"], false).await?;
    let vm = InventoryEntity::VirtualMachine;
    let hidden = bind_fixture(h, source, vm, 1, "701100").await?;
    let included = bind_fixture(h, source, vm, 2, "701101").await?;
    let excluded = bind_fixture(h, source, vm, 3, "701102").await?;
    let unknown = bind_fixture(h, source, vm, 4, "701103").await?;
    let hidden_host = bind_fixture(h, source, vm, 5, "701105").await?;
    let denied_by_domain = bind_fixture(h, source, vm, 6, "701106").await?;
    // A readable row at the derived UUID still has no stored binding.
    let unbound = InventoryIdentity::netbox(source, vm, &json!(701104))?.local_id();
    let mut tx = h.state.db_pool.begin().await?;
    InventoryMutationContext::internal(InternalMutationOrigin::SnapshotRun(Uuid::now_v7()))?
        .scope(write_transaction::initialize(&mut tx))
        .await?;
    insert_vm(&mut tx, unbound, "unbound").await?;
    tx.commit().await?;
    let (actor, cookie) = reader(h, source, true).await?;
    grant_native_read(
        h,
        actor,
        &[
            included,
            excluded,
            unknown,
            hidden_host,
            denied_by_domain,
            unbound,
        ],
    )
    .await?;
    policy(
        h,
        actor,
        json!({
            "effect":"deny", "resource_types":["connection_target"], "actions":["READ"],
            "resources":[format!("connection_target:{hidden_host}")]
        }),
    )
    .await?;
    policy(
        h,
        actor,
        json!({
            "effect":"deny", "resource_types":["inventory"], "actions":["READ"],
            "resources":[format!("inventory:{denied_by_domain}")],
            "constraints":{"sync_domain_id":source}
        }),
    )
    .await?;
    let (status, page) = request(&h.app, &cookie, &path(selection, "?limit=2")).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["scope"], "visible_bound_virtual_machines");
    assert_eq!(page["total"], 3);
    assert_eq!(page["items"].as_array().map(Vec::len), Some(2));
    assert_eq!(page["items"][0]["local_id"], json!(included));
    assert_eq!(page["items"][0]["outcome"], "included");
    assert_eq!(page["items"][0]["reason"], json!({"reason":"matched"}));
    assert_eq!(page["items"][1]["local_id"], json!(excluded));
    assert_eq!(page["items"][1]["outcome"], "excluded");
    assert_eq!(
        page["items"][1]["reason"],
        json!({"reason":"include_not_matched","field":"name"})
    );
    let (_, tail) = request(&h.app, &cookie, &path(selection, "?limit=2&offset=2")).await?;
    assert_eq!(tail["total"], 3);
    assert_eq!(tail["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(tail["items"][0]["local_id"], json!(unknown));
    assert_eq!(tail["items"][0]["outcome"], "unknown");
    assert_eq!(
        tail["items"][0]["reason"],
        json!({"reason":"include_unknown","field":"name"})
    );
    assert_eq!(remote.feed.mutations.load(Ordering::SeqCst), 0);
    let (name, last_seen_job): (String, Option<Uuid>) = sqlx::query_as(
        "SELECT vm.name,b.last_seen_job_id FROM virtualization_virtualmachine vm \
         JOIN sync_inventory_binding b ON b.local_id = vm.id \
         WHERE vm.id = $1 AND b.domain_id = $2",
    )
    .bind(included)
    .bind(source)
    .fetch_one(&h.state.db_pool)
    .await?;
    assert_eq!((name.as_str(), last_seen_job), ("native-2", None));
    let wire = format!("{page}{tail}");
    for private in [
        hidden.to_string(),
        hidden_host.to_string(),
        denied_by_domain.to_string(),
        unbound.to_string(),
        "701104".into(),
        "external_id".into(),
    ] {
        assert!(!wire.contains(&private));
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and Redis and uses a synthetic loopback source"]
async fn saved_bound_preview_isolates_colliding_source_domains() -> TestResult {
    let h = isolated_app::harness("pip486_bound_domains", 14).await?;
    let result = colliding_source_domains(&h).await;
    let cleanup = isolated_app::shutdown(h).await;
    result?;
    cleanup
}

async fn colliding_source_domains(h: &isolated_app::Harness) -> TestResult {
    let records = vec![
        json!({"id":704101,"name":"match"}),
        json!({"id":704102,"name":"match"}),
    ];
    let remote_a = Source::start(records.clone()).await?;
    let remote_b = Source::start(records).await?;
    let source_a = create_source(h, &remote_a).await?;
    let source_b = create_source(h, &remote_b).await?;
    let selection = Uuid::now_v7();
    rule(h, source_a, selection, 1, &["name"], false).await?;
    let kind = InventoryEntity::VirtualMachine;
    let b_collision = bind_fixture(h, source_b, kind, 401, "704101").await?;
    let b_only = bind_fixture(h, source_b, kind, 402, "704102").await?;
    let a_collision = bind_fixture(h, source_a, kind, 403, "704101").await?;
    let (actor, cookie) = reader(h, source_a, true).await?;
    grant_native_read(h, actor, &[a_collision, b_collision, b_only]).await?;

    let (status, page) = request(&h.app, &cookie, &path(selection, "?limit=1")).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(page["items"][0]["local_id"], json!(a_collision));
    assert_eq!(page["items"][0]["outcome"], "included");
    let (status, tail) = request(&h.app, &cookie, &path(selection, "?limit=1&offset=1")).await?;
    assert_eq!(status, StatusCode::OK, "{tail}");
    assert_eq!(tail["total"], 1);
    assert_eq!(tail["items"].as_array().map(Vec::len), Some(0));
    let wire = format!("{page}{tail}");
    for private in [source_b, b_collision, b_only] {
        assert!(!wire.contains(&private.to_string()));
    }
    assert!(remote_a.feed.requests.load(Ordering::SeqCst) > 0);
    assert_eq!(remote_b.feed.requests.load(Ordering::SeqCst), 0);
    assert_eq!(remote_a.feed.mutations.load(Ordering::SeqCst), 0);
    assert_eq!(remote_b.feed.mutations.load(Ordering::SeqCst), 0);
    let rows: Vec<(Uuid, String, Option<Uuid>)> = sqlx::query_as(
        "SELECT vm.id,vm.name,b.last_seen_job_id FROM virtualization_virtualmachine vm \
         JOIN sync_inventory_binding b ON b.local_id=vm.id WHERE vm.id = ANY($1) ORDER BY vm.id",
    )
    .bind(&[b_collision, b_only, a_collision][..])
    .fetch_all(&h.state.db_pool)
    .await?;
    assert_eq!(
        rows,
        vec![
            (b_collision, "native-401".into(), None),
            (b_only, "native-402".into(), None),
            (a_collision, "native-403".into(), None),
        ]
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and Redis and uses a synthetic loopback source"]
async fn bound_selection_preview_hides_unreadable_dependency_and_refuses_unprovable_field()
-> TestResult {
    let h = isolated_app::harness("pip486_bound_relation", 14).await?;
    let result = hidden_relation_and_field(&h).await;
    let cleanup = isolated_app::shutdown(h).await;
    result?;
    cleanup
}

async fn hidden_relation_and_field(h: &isolated_app::Harness) -> TestResult {
    let remote = Source::start(vec![
        json!({"id":702101,"name":"match","cluster":{"id":81}}),
        json!({"id":702102,"name":"match","cluster":{"id":82}}),
    ])
    .await?;
    let source = create_source(h, &remote).await?;
    let selection = Uuid::now_v7();
    rule(h, source, selection, 1, &["name", "pool"], false).await?;
    let (actor, cookie) = reader(h, source, true).await?;
    let (status, unsupported) = request(&h.app, &cookie, &path(selection, "")).await?;
    assert!(status.is_client_error(), "{unsupported}");
    assert!(
        unsupported.to_string().contains("unsupported_rule"),
        "{unsupported}"
    );
    assert!(unsupported.get("total").is_none());
    assert!(unsupported.get("items").is_none());
    assert!(!unsupported.to_string().contains("pool"));
    assert_eq!(remote.feed.requests.load(Ordering::SeqCst), 0);

    rule(h, source, selection, 2, &["name"], true).await?;
    let cl_visible = bind_fixture(h, source, InventoryEntity::Cluster, 81, "81").await?;
    let cl_hidden = bind_fixture(h, source, InventoryEntity::Cluster, 82, "82").await?;
    let vm_visible =
        bind_fixture(h, source, InventoryEntity::VirtualMachine, 121, "702101").await?;
    let vm_hidden = bind_fixture(h, source, InventoryEntity::VirtualMachine, 122, "702102").await?;
    grant_native_read(h, actor, &[cl_visible, vm_visible, vm_hidden]).await?;
    let uri = format!("/api/v1/sync/mapping-configurations/{selection}:2/selection-preview");
    let (status, page) = request(&h.app, &cookie, &uri).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(page["items"][0]["local_id"], json!(vm_visible));
    assert_eq!(page["items"][0]["cluster_id"], json!(cl_visible));
    for private in [
        cl_hidden.to_string(),
        vm_hidden.to_string(),
        "702102".into(),
    ] {
        assert!(!page.to_string().contains(&private));
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL and Redis and uses a synthetic loopback source"]
async fn bound_selection_preview_checks_admission_before_io_and_rechecks_before_emission()
-> TestResult {
    let h = isolated_app::harness("pip486_bound_race", 14).await?;
    let result = changes_during_observation(&h).await;
    let cleanup = isolated_app::shutdown(h).await;
    result?;
    cleanup
}

async fn changes_during_observation(h: &isolated_app::Harness) -> TestResult {
    let remote = Source::start(vec![json!({"id":703100,"name":"match"})]).await?;
    let source = create_source(h, &remote).await?;
    let selection = Uuid::now_v7();
    rule(h, source, selection, 1, &["name"], false).await?;
    let vm = bind_fixture(h, source, InventoryEntity::VirtualMachine, 301, "703100").await?;
    let (unadmitted, cookie) = reader(h, source, false).await?;
    grant_native_read(h, unadmitted, &[vm]).await?;
    let url = path(selection, "");
    assert_eq!(
        request(&h.app, &cookie, &url).await?.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(remote.feed.requests.load(Ordering::SeqCst), 0);

    grant_source_read(h, unadmitted, source).await?;
    let (second, second_cookie) = reader(h, source, true).await?;
    grant_native_read(h, second, &[vm]).await?;
    for (expected, cookie) in [
        (StatusCode::FORBIDDEN, cookie),
        (StatusCode::CONFLICT, second_cookie),
    ] {
        remote.feed.pause.store(true, Ordering::SeqCst);
        let app = h.app.clone();
        let url = url.clone();
        let response = tokio::spawn(async move { request(&app, &cookie, &url).await });
        tokio::time::timeout(Duration::from_secs(10), remote.feed.visited.notified()).await?;
        if expected == StatusCode::FORBIDDEN {
            policy(
                h,
                unadmitted,
                json!({
                    "effect":"deny", "resource_types":["inventory"], "actions":["EXECUTE"],
                    "resources":[format!("inventory:source:{source}")],
                    "constraints":{"sync_domain_id":source}
                }),
            )
            .await?;
        } else {
            rule(h, source, selection, 2, &["name"], false).await?;
        }
        remote.feed.proceed.notify_one();
        let (status, body) = tokio::time::timeout(Duration::from_secs(10), response).await???;
        assert_eq!(status, expected, "{body}");
        assert!(body.get("items").is_none());
        assert!(body.get("total").is_none());
        assert!(!body.to_string().contains(&vm.to_string()));
    }
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM sync_job WHERE provider_id=$1")
        .bind(source)
        .fetch_one(&h.state.db_pool)
        .await?;
    assert_eq!(jobs, 0);
    Ok(())
}
