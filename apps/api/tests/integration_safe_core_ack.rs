//! Atomic inbound-event acknowledgement of the canonical safe-core port (PIP-465).
//!
//! The journal state is committed by the same transaction that owns the native
//! effect, so an ack without its effect and an effect without its ack are both
//! impossible. A wrong transport, a stale transport or a terminal stored state
//! rolls the effect back and reports the refusal.
//!
//! Requires PostgreSQL and Redis. Run with:
//! `cargo test --test integration_safe_core_ack -- --ignored --test-threads=1`

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::http::StatusCode;
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

use piping_backend::app::AppState;
use piping_backend::contexts::sync::application::lock::DomainLease;
use piping_backend::contexts::sync::application::{CommitPrincipal, PrincipalCommitAuthorisation};
use piping_backend::contexts::sync::domain::{
    ConflictMode, EntityMapping, FieldMapping, InboundWebhookEventStatus,
    InventoryCommitAuthorisation, InventoryEntity, InventoryIdentity, LiveApplyOutcome,
    LiveEventAck, LocalInventoryCatalogView, MappingConfigDocument, MappingConfiguration,
    MappingConfigurationStatus, MappingDirection, MappingTarget, Provider, ProviderType,
    SourceEntity, SourceIdentity, SourceRecord,
};
use piping_backend::contexts::sync::infrastructure::persistence::MappingConfigurationRepository;
use piping_backend::contexts::sync::infrastructure::persistence::local_inventory_target::LocalInventoryCatalog;
use piping_backend::contexts::sync::infrastructure::{ProviderRepository, SqlxProviderRepository};
use piping_backend::integrations::netbox::registry::NetboxResourceDescriptor;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::shared::request_context::{RequestAuth, RequestContext};

use common::{request, unique_suffix};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn site_record(id: i64, name: &str, slug: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "slug": slug,
        "status": { "value": "active", "label": "Active" },
        "facility": "",
        "description": "",
        "physical_address": "",
        "shipping_address": "",
        "comments": "",
        "owner": null,
        "group": null,
        "region": null,
        "latitude": null,
        "longitude": null,
        "tenant": null,
        "time_zone": null,
        "tags": []
    })
}

fn site_descriptor() -> NetboxResourceDescriptor {
    NetboxResourceDescriptor {
        resource_key: InventoryEntity::Site.source_key().into(),
        list_path: String::new(),
        detail_path_template: String::new(),
        operations_supported: Default::default(),
        filter_params: Default::default(),
        ordering_supported: false,
        fields_meta: Default::default(),
        changelog_message_supported: false,
    }
}

/// One durable remote-inventory domain shared by every transport that speaks it.
///
/// The domain is provisioned by a transport through the canonical write path and
/// that transport is then removed: the durable domain and its inventory_source
/// principal outlive it, so a later transport attaches to the existing identity
/// instead of receiving a new grant.
async fn seed_domain(pool: &PgPool) -> TestResult<Uuid> {
    let domain_id = Uuid::now_v7();
    let providers = SqlxProviderRepository::new(pool.clone());
    providers
        .create(Provider {
            id: domain_id,
            domain_id,
            name: format!("ack-domain-{}", unique_suffix()),
            provider_type: ProviderType::Netbox,
            config: json!({}),
            is_enabled: false,
        })
        .await?;
    providers.delete(domain_id).await?;
    Ok(domain_id)
}

/// One transport attached to an existing domain. A second enabled writer for the
/// same domain is refused by the schema, so only the first transport is enabled.
async fn seed_transport(pool: &PgPool, domain_id: Uuid, is_enabled: bool) -> TestResult<Uuid> {
    let transport_id = Uuid::now_v7();
    SqlxProviderRepository::new(pool.clone())
        .create(Provider {
            id: transport_id,
            domain_id,
            name: format!("ack-provider-{}", unique_suffix()),
            provider_type: ProviderType::Netbox,
            config: json!({
                "base_url": "http://127.0.0.1:9",
                "page_size": 100,
                "sync_mode": "bidirectional"
            }),
            is_enabled,
        })
        .await?;
    Ok(transport_id)
}

async fn seed_mapping(state: &AppState, transport_id: Uuid) -> TestResult<MappingConfigDocument> {
    let logical_id = Uuid::now_v7();
    let mapping_id = Uuid::now_v7();
    let entity = InventoryEntity::Site;
    let configuration = MappingConfiguration {
        absence_policy: Default::default(),
        selection: None,
        logical_id,
        version_id: 1,
        name: format!("ack-site-{}", unique_suffix()),
        description: None,
        source_provider_id: transport_id,
        target: MappingTarget::LocalInventory,
        status: MappingConfigurationStatus::Active,
        direction: MappingDirection::Bidirectional,
        conflict_mode: ConflictMode::SourceWins,
        created_by: None,
        created_at: Utc::now(),
        retired_at: None,
    };
    let mappings = vec![EntityMapping {
        id: mapping_id,
        mapping_config_logical_id: logical_id,
        mapping_config_version_id: 1,
        source_entity: entity.source_key().to_string(),
        target_entity: entity.target_key(),
        enabled: true,
        created_at: Utc::now(),
    }];
    let fields = entity
        .field_iter()
        .map(|field| {
            let name = field.name();
            FieldMapping {
                id: Uuid::now_v7(),
                entity_mapping_id: mapping_id,
                source_field: name.to_string(),
                target_field: name.to_string(),
                forward_transform_json: json!({ "op": "identity", "args": [{ "field": name }] }),
                reverse_transform_json: None,
                round_trip_critical: false,
                created_at: Utc::now(),
            }
        })
        .collect::<Vec<_>>();
    state
        .repositories
        .sync_mapping_configurations
        .insert_new_version(&configuration, &mappings, &fields)
        .await?;
    let document = state
        .repositories
        .sync_mapping_configurations
        .get_document(logical_id, 1)
        .await?
        .ok_or("mapping document")?;
    Ok(document)
}

async fn accepted_event(pool: &PgPool, transport: Uuid, status: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO sync_webhook_event (id,source_id,dedup_key,event_type,model,payload_hash,status) \
         VALUES ($1,$2,$3,'created','dcim.site',$4,$5)",
    )
    .bind(id)
    .bind(transport)
    .bind(format!("dedup-{}", unique_suffix()))
    .bind("a".repeat(64))
    .bind(status)
    .execute(pool)
    .await?;
    Ok(id)
}

fn source_record(domain_id: Uuid, id: i64, name: &str) -> TestResult<SourceRecord> {
    let fields = site_record(id, name, name)
        .as_object()
        .ok_or("record object")?
        .clone();
    Ok(SourceRecord {
        identity: SourceIdentity {
            source_domain_id: domain_id,
            entity: SourceEntity::new(InventoryEntity::Site.source_key())?,
            external_id: id.to_string(),
        },
        fields,
    })
}

async fn journal_status(pool: &PgPool, event: Uuid) -> TestResult<String> {
    Ok(
        sqlx::query_scalar("SELECT status FROM sync_webhook_event WHERE id=$1")
            .bind(event)
            .fetch_one(pool)
            .await?,
    )
}

async fn journal_transport(pool: &PgPool, event: Uuid) -> TestResult<Uuid> {
    Ok(
        sqlx::query_scalar("SELECT source_id FROM sync_webhook_event WHERE id=$1")
            .bind(event)
            .fetch_one(pool)
            .await?,
    )
}

async fn site_count(pool: &PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM dcim_site WHERE name=$1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

async fn source_principal(
    state: &AppState,
    transport: Uuid,
    domain_id: Uuid,
) -> Result<CommitPrincipal, AppError> {
    let service_principal_id = state
        .repositories
        .sync_providers
        .domain_principal(transport, domain_id, Some(true))
        .await?
        .ok_or_else(|| AppError::NotFound("fixture source principal".into()))?;
    Ok(CommitPrincipal::InventorySource {
        service_principal_id,
        domain_id,
    })
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn applied_ack_and_native_effect_commit_together() -> TestResult {
    let harness = isolated_app::harness("pip465_ack_apply", 23).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let domain = seed_domain(&pool).await?;
    let transport = seed_transport(&pool, domain, true).await?;
    let config = seed_mapping(&state, transport).await?;
    let event = accepted_event(&pool, transport, "accepted").await?;
    let name = format!("ack-site-{}", unique_suffix());
    let record = source_record(domain, 851, &name)?;
    let descriptor = site_descriptor();
    let catalog = LocalInventoryCatalog::new(pool.clone());
    let lease = DomainLease::acquire(state.redis.clone(), domain, 30).await?;
    let principal = source_principal(&state, transport, domain).await?;
    let outcome = lease
        .run(|lease| {
            let auth = Arc::new(PrincipalCommitAuthorisation::new(
                lease,
                state.services.principal_authority.clone(),
                principal,
            ));
            let catalog = &catalog;
            let config = &config;
            let record = &record;
            let descriptor = &descriptor;
            async move {
                catalog
                    .apply_live_record(
                        config,
                        record,
                        descriptor,
                        auth,
                        LiveEventAck {
                            event_id: event,
                            source_id: transport,
                        },
                    )
                    .await
            }
        })
        .await?;
    assert!(matches!(outcome, LiveApplyOutcome::Applied));
    assert_eq!(journal_status(&pool, event).await?, "applied");
    assert_eq!(site_count(&pool, &name).await?, 1);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn ack_from_another_transport_is_refused_before_any_write() -> TestResult {
    let harness = isolated_app::harness("pip465_ack_wrong", 24).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let domain = seed_domain(&pool).await?;
    let transport = seed_transport(&pool, domain, true).await?;
    let config = seed_mapping(&state, transport).await?;
    let other_domain = seed_domain(&pool).await?;
    let other_transport = seed_transport(&pool, other_domain, true).await?;
    let foreign_event = accepted_event(&pool, other_transport, "accepted").await?;
    let name = format!("ack-wrong-{}", unique_suffix());
    let record = source_record(domain, 852, &name)?;
    let descriptor = site_descriptor();
    let catalog = LocalInventoryCatalog::new(pool.clone());
    let lease = DomainLease::acquire(state.redis.clone(), domain, 30).await?;
    let principal = source_principal(&state, transport, domain).await?;
    let error = lease
        .run(|lease| {
            let auth = Arc::new(PrincipalCommitAuthorisation::new(
                lease,
                state.services.principal_authority.clone(),
                principal,
            ));
            let catalog = &catalog;
            let config = &config;
            let record = &record;
            let descriptor = &descriptor;
            async move {
                catalog
                    .apply_live_record(
                        config,
                        record,
                        descriptor,
                        auth,
                        // The ack names the receiving transport, not the event's owner.
                        LiveEventAck {
                            event_id: foreign_event,
                            source_id: transport,
                        },
                    )
                    .await
            }
        })
        .await
        .expect_err("a foreign event must not be acknowledged");
    assert!(
        error.to_string().contains("live_event:ack_not_owned"),
        "{error}"
    );
    assert_eq!(journal_status(&pool, foreign_event).await?, "accepted");
    assert_eq!(
        journal_transport(&pool, foreign_event).await?,
        other_transport
    );
    assert_eq!(
        site_count(&pool, &name).await?,
        0,
        "a refused ack must not commit the native create"
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn stale_transport_ack_rolls_the_native_effect_back() -> TestResult {
    // The domain outlives its transports: the event was received by the retired
    // transport while the enabled transport now writes for the same domain.
    let harness = isolated_app::harness("pip465_ack_stale", 25).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let domain = seed_domain(&pool).await?;
    let retired = seed_transport(&pool, domain, false).await?;
    let transport = seed_transport(&pool, domain, true).await?;
    let config = seed_mapping(&state, transport).await?;
    let event = accepted_event(&pool, retired, "accepted").await?;
    let name = format!("ack-stale-transport-{}", unique_suffix());
    let record = source_record(domain, 859, &name)?;
    let descriptor = site_descriptor();
    let catalog = LocalInventoryCatalog::new(pool.clone());
    let lease = DomainLease::acquire(state.redis.clone(), domain, 30).await?;
    let principal = source_principal(&state, transport, domain).await?;
    let error = lease
        .run(|lease| {
            let auth = Arc::new(PrincipalCommitAuthorisation::new(
                lease,
                state.services.principal_authority.clone(),
                principal,
            ));
            let catalog = &catalog;
            let config = &config;
            let record = &record;
            let descriptor = &descriptor;
            async move {
                catalog
                    .apply_live_record(
                        config,
                        record,
                        descriptor,
                        auth,
                        LiveEventAck {
                            event_id: event,
                            source_id: transport,
                        },
                    )
                    .await
            }
        })
        .await
        .expect_err("an event owned by another transport must not be acknowledged");
    assert!(
        error.to_string().contains("live_event:ack_not_owned"),
        "{error}"
    );
    assert_eq!(
        site_count(&pool, &name).await?,
        0,
        "the native create must roll back with the refused ack"
    );
    assert_eq!(
        journal_status(&pool, event).await?,
        "accepted",
        "the journal row of the stale transport is untouched"
    );
    assert_eq!(journal_transport(&pool, event).await?, retired);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn failed_terminal_state_is_reported_without_the_effect() -> TestResult {
    let harness = isolated_app::harness("pip465_ack_terminal", 26).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let domain = seed_domain(&pool).await?;
    let transport = seed_transport(&pool, domain, true).await?;
    let config = seed_mapping(&state, transport).await?;
    let event = accepted_event(&pool, transport, "failed").await?;
    let name = format!("ack-terminal-{}", unique_suffix());
    let record = source_record(domain, 860, &name)?;
    let descriptor = site_descriptor();
    let catalog = LocalInventoryCatalog::new(pool.clone());
    let lease = DomainLease::acquire(state.redis.clone(), domain, 30).await?;
    let principal = source_principal(&state, transport, domain).await?;
    let outcome = lease
        .run(|lease| {
            let auth = Arc::new(PrincipalCommitAuthorisation::new(
                lease,
                state.services.principal_authority.clone(),
                principal,
            ));
            let catalog = &catalog;
            let config = &config;
            let record = &record;
            let descriptor = &descriptor;
            async move {
                catalog
                    .apply_live_record(
                        config,
                        record,
                        descriptor,
                        auth,
                        LiveEventAck {
                            event_id: event,
                            source_id: transport,
                        },
                    )
                    .await
            }
        })
        .await?;
    assert!(
        matches!(
            outcome,
            LiveApplyOutcome::Terminal(InboundWebhookEventStatus::Failed)
        ),
        "a stored terminal state is reported instead of retried"
    );
    assert_eq!(journal_status(&pool, event).await?, "failed");
    assert_eq!(
        site_count(&pool, &name).await?,
        0,
        "the terminal refusal must not commit the native create"
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn replayed_event_ack_does_not_repeat_the_native_effect() -> TestResult {
    let harness = isolated_app::harness("pip465_ack_replay", 27).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let domain = seed_domain(&pool).await?;
    let transport = seed_transport(&pool, domain, true).await?;
    let config = seed_mapping(&state, transport).await?;
    let event = accepted_event(&pool, transport, "accepted").await?;
    let name = format!("ack-replay-{}", unique_suffix());
    let record = source_record(domain, 853, &name)?;
    let descriptor = site_descriptor();
    let catalog = LocalInventoryCatalog::new(pool.clone());
    for attempt in 0..2 {
        let lease = DomainLease::acquire(state.redis.clone(), domain, 30).await?;
        let principal = source_principal(&state, transport, domain).await?;
        let result = lease
            .run(|lease| {
                let auth = Arc::new(PrincipalCommitAuthorisation::new(
                    lease,
                    state.services.principal_authority.clone(),
                    principal,
                ));
                let catalog = &catalog;
                let config = &config;
                let record = &record;
                let descriptor = &descriptor;
                async move {
                    catalog
                        .apply_live_record(
                            config,
                            record,
                            descriptor,
                            auth,
                            LiveEventAck {
                                event_id: event,
                                source_id: transport,
                            },
                        )
                        .await
                }
            })
            .await;
        if attempt == 0 {
            assert!(matches!(result?, LiveApplyOutcome::Applied));
        } else {
            assert!(
                matches!(
                    result?,
                    LiveApplyOutcome::Terminal(InboundWebhookEventStatus::Applied)
                ),
                "a second ack reports the stored terminal state"
            );
        }
    }
    assert_eq!(
        site_count(&pool, &name).await?,
        1,
        "a replayed event must not create the row twice"
    );
    assert_eq!(journal_status(&pool, event).await?, "applied");
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn explicit_binding_survives_transport_b_domain_a_apply() -> TestResult {
    let harness = isolated_app::harness("pip465_ack_binding", 28).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let domain = seed_domain(&pool).await?;
    let transport = seed_transport(&pool, domain, true).await?;
    let config = seed_mapping(&state, transport).await?;
    let name = format!("binding-{}", unique_suffix());
    let native_id = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL piping.inventory_origin='native'")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO dcim_site (id,name,slug,status,facility,description,physical_address,shipping_address,comments,custom_field_data,tags) \
         VALUES ($1,$2,$2,'active','','','','','','{}'::jsonb,'{}')",
    )
    .bind(native_id)
    .bind(&name)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO sync_inventory_binding (domain_id,source_entity,external_id,target_entity,local_id) \
         VALUES ($1,'dcim.sites','77','piping.inventory.site',$2)",
    )
    .bind(domain)
    .bind(native_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let record = source_record(domain, 77, &name)?;
    let descriptor = site_descriptor();
    let event = accepted_event(&pool, transport, "accepted").await?;
    let catalog = LocalInventoryCatalog::new(pool.clone());
    let lease = DomainLease::acquire(state.redis.clone(), domain, 30).await?;
    let principal = source_principal(&state, transport, domain).await?;
    let outcome = lease
        .run(|lease| {
            let auth = Arc::new(PrincipalCommitAuthorisation::new(
                lease,
                state.services.principal_authority.clone(),
                principal,
            ));
            let catalog = &catalog;
            let config = &config;
            let record = &record;
            let descriptor = &descriptor;
            async move {
                catalog
                    .apply_live_record(
                        config,
                        record,
                        descriptor,
                        auth,
                        LiveEventAck {
                            event_id: event,
                            source_id: transport,
                        },
                    )
                    .await
            }
        })
        .await?;
    assert_eq!(outcome, LiveApplyOutcome::Applied);
    let (stored_domain, stored_external, stored_local): (Uuid, String, Uuid) = sqlx::query_as(
        "SELECT domain_id,external_id,local_id FROM sync_inventory_binding \
         WHERE source_entity='dcim.sites' AND external_id='77'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored_domain, domain);
    assert_eq!(stored_external, "77");
    assert_eq!(
        stored_local, native_id,
        "the explicit native binding is preserved"
    );
    assert_eq!(journal_status(&pool, event).await?, "applied");
    assert_eq!(journal_transport(&pool, event).await?, transport);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

async fn delete_live_site(
    state: &AppState,
    config: &MappingConfigDocument,
    identity: &InventoryIdentity,
    ack: LiveEventAck,
) -> Result<LiveApplyOutcome, AppError> {
    let catalog = LocalInventoryCatalog::new(state.db_pool.clone());
    let principal = source_principal(state, ack.source_id, identity.domain_id).await?;
    let lease = DomainLease::acquire(state.redis.clone(), identity.domain_id, 30).await?;
    lease
        .run(|lease| {
            let auth = Arc::new(PrincipalCommitAuthorisation::new(
                lease,
                state.services.principal_authority.clone(),
                principal,
            ));
            catalog.delete_live_record(config, identity, auth, ack)
        })
        .await
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn inbound_hold_records_only_the_first_transport_and_survives_its_removal() -> TestResult {
    let harness = isolated_app::harness("pip476_inbound_origin", 41).await?;
    let state = &harness.state;
    let pool = &state.db_pool;
    let domain = seed_domain(pool).await?;
    let transport = seed_transport(pool, domain, true).await?;
    let config = seed_mapping(state, transport).await?;
    let (status, body) = request(
        &harness.app,
        "POST",
        "/api/v1/inventory/sites",
        Some(&json!({"name":format!("origin-{}", unique_suffix()),"status":"active"}).to_string()),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let local: Uuid =
        serde_json::from_value(serde_json::from_slice::<Value>(&body)?["id"].clone())?;
    let identity = InventoryIdentity {
        domain_id: domain,
        entity: InventoryEntity::Site,
        external_id: "942".into(),
    };
    sqlx::query(
        "INSERT INTO sync_inventory_binding (domain_id,source_entity,external_id,target_entity,local_id)
         VALUES ($1,$2,$3,$4,$5)",
    )
    .bind(domain)
    .bind(identity.entity.source_key())
    .bind(&identity.external_id)
    .bind(identity.entity.target_key())
    .bind(local)
    .execute(pool)
    .await?;

    let for_source = |event_id| LiveEventAck {
        event_id,
        source_id: transport,
    };
    let terminal = accepted_event(pool, transport, "ignored").await?;
    assert_eq!(
        delete_live_site(state, &config, &identity, for_source(terminal)).await?,
        LiveApplyOutcome::Terminal(InboundWebhookEventStatus::Ignored)
    );
    let open_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sync_live_conflict WHERE local_id=$1")
            .bind(local)
            .fetch_one(pool)
            .await?;
    assert_eq!(
        open_count, 0,
        "terminal acknowledgement rolls back the first hold"
    );

    let event = accepted_event(pool, transport, "accepted").await?;
    let LiveApplyOutcome::Held { conflict_id } =
        delete_live_site(state, &config, &identity, for_source(event)).await?
    else {
        return Err("an unsynchronized native row must be held".into());
    };
    assert_eq!(journal_status(pool, event).await?, "failed");
    let link =
        format!("/api/v1/sync/conflicts/object-link?object_type=dcim.site&object_id={local}");
    let read_link = || request(&harness.app, "GET", &link, None, Some(&harness.cookie));
    let (status, body) = read_link().await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&body)?,
        json!({
            "provider_id": transport, "conflict_id": conflict_id,
        })
    );

    let providers = SqlxProviderRepository::new(pool.clone());
    providers.set_enabled(transport, false).await?;
    assert_eq!(read_link().await?.0, StatusCode::NOT_FOUND);
    let replacement = seed_transport(pool, domain, true).await?;
    let new_config = seed_mapping(state, replacement).await?;
    let repeat = accepted_event(pool, replacement, "accepted").await?;
    assert_eq!(
        delete_live_site(
            state,
            &new_config,
            &identity,
            LiveEventAck {
                event_id: repeat,
                source_id: replacement
            },
        )
        .await?,
        LiveApplyOutcome::Held { conflict_id },
    );
    assert_eq!(read_link().await?.0, StatusCode::NOT_FOUND);
    providers.delete(transport).await?;
    assert_eq!(read_link().await?.0, StatusCode::NOT_FOUND);
    let origin: (Uuid, Uuid, String, String, String, Uuid, i64) = sqlx::query_as(
        "SELECT origin_provider_id,domain_id,source_entity,origin_external_id,origin_target_entity,
                local_id,observation_revision
         FROM sync_live_conflict WHERE id=$1 AND resolved_at IS NULL",
    )
    .bind(conflict_id)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        origin,
        (
            transport,
            domain,
            identity.entity.source_key().to_owned(),
            identity.external_id,
            identity.entity.target_key(),
            local,
            0
        )
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// One principal that may run inventory work, read what it sees and create the
/// objects a live delivery introduces — the typed grant the case revokes.
async fn typed_grant_principal(state: &AppState) -> TestResult<(Uuid, RequestContext)> {
    let user = Uuid::now_v7();
    let username = format!("ack-revoke-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id,username,email,status,auth_source) \
         VALUES ($1,$2,$3,'active','local')",
    )
    .bind(user)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(&state.db_pool)
    .await?;
    let role = Uuid::now_v7();
    sqlx::query("INSERT INTO rbac_role (id,name,description) VALUES ($1,$2,NULL)")
        .bind(role)
        .bind(format!("ack-revoke-{role}"))
        .execute(&state.db_pool)
        .await?;
    sqlx::query(
        "INSERT INTO rbac_role_assignment (id,user_id,group_id,role_id) VALUES ($1,$2,NULL,$3)",
    )
    .bind(Uuid::now_v7())
    .bind(user)
    .bind(role)
    .execute(&state.db_pool)
    .await?;
    for actions in [json!(["EXECUTE"]), json!(["READ"])] {
        sqlx::query(
            "INSERT INTO rbac_policy (id,name,effect,actions,resource_types,constraints,subjects,resources,enabled) \
             VALUES ($1,$2,'allow',$3,$4,NULL,$5,$6,true)",
        )
        .bind(Uuid::now_v7())
        .bind(format!("ack-revoke-{}", unique_suffix()))
        .bind(actions)
        .bind(json!(["INVENTORY"]))
        .bind(json!([format!("role:{role}")]))
        .bind(json!(["inventory:*"]))
        .execute(&state.db_pool)
        .await?;
    }
    invalidate_policy_cache(state).await?;
    let context = RequestContext::new(
        Some(user),
        "session".to_string(),
        None,
        Uuid::now_v7().to_string(),
        RequestAuth::default(),
    );
    Ok((role, context))
}

/// The typed CREATE grant of `role`, so the case can revoke it while a commit
/// waits.
async fn create_grant(pool: &PgPool, role: Uuid) -> TestResult<Uuid> {
    insert_policy(pool, role, "allow").await
}

async fn insert_policy(pool: &PgPool, role: Uuid, effect: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO rbac_policy (id,name,effect,actions,resource_types,constraints,subjects,resources,enabled) \
         VALUES ($1,$2,$3,$4,$5,NULL,$6,$7,true)",
    )
    .bind(id)
    .bind(format!("ack-create-{}", unique_suffix()))
    .bind(effect)
    .bind(json!(["CREATE"]))
    .bind(json!(["INVENTORY"]))
    .bind(json!([format!("role:{role}")]))
    .bind(json!(["inventory:*"]))
    .execute(pool)
    .await?;
    Ok(id)
}

/// Revoke the typed grant with a new deny row.
///
/// An `UPDATE` of the existing allow would wait on the row locks the committing
/// writer already holds while it evaluates policies, so the revocation would
/// block behind the very wait it is meant to interrupt. A fresh deny row touches
/// no row the writer holds, and deny wins over the standing allow.
async fn revoke_with_deny(state: &AppState, role: Uuid) -> TestResult<Uuid> {
    let id = insert_policy(&state.db_pool, role, "deny").await?;
    invalidate_policy_cache(state).await?;
    Ok(id)
}

async fn delete_policy(state: &AppState, policy: Uuid) -> TestResult {
    sqlx::query("DELETE FROM rbac_policy WHERE id=$1")
        .bind(policy)
        .execute(&state.db_pool)
        .await?;
    invalidate_policy_cache(state).await?;
    Ok(())
}

/// The evaluator caches its decisions behind one version key. The key lives in
/// the harness's own Redis connection: the isolated app selects its database
/// index, so a fresh `PIPING_REDIS__URL` connection would bump another database.
async fn invalidate_policy_cache(state: &AppState) -> TestResult {
    let mut redis = state.redis.clone();
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    Ok(())
}

/// A typed policy revocation serializes behind the open inventory commit.
///
/// The earlier expectation — the deny commits during the acknowledgement wait and
/// the waiting writer then returns `Forbidden` — is an impossible schedule: the
/// deny write fires `invalidate_monitoring_alert_generation()`, whose
/// `UPDATE monitoring_alert_generation SET generation = generation + 1 WHERE
/// singleton` waits on the row the open writer transaction already holds. A
/// revocation that has not committed is not a completed revocation, so the
/// question changed to serialization: the authorized writer must commit first,
/// the deny must commit second, and a later distinct create must be refused.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn policy_revocation_serializes_behind_the_inventory_commit_then_denies_later_creates()
-> TestResult {
    let harness = isolated_app::harness("pip465_ack_revoke", 10).await?;
    let state = harness.state.clone();
    let pool = state.db_pool.clone();
    let domain = seed_domain(&pool).await?;
    let transport = seed_transport(&pool, domain, true).await?;
    let config = seed_mapping(&state, transport).await?;
    let (role, request) = typed_grant_principal(&state).await?;
    create_grant(&pool, role).await?;
    invalidate_policy_cache(&state).await?;
    let authority = state.services.principal_authority.clone();
    let authorisation = |state: &AppState, request: &RequestContext| {
        let lease = DomainLease::acquire(state.redis.clone(), domain, 30);
        let authority = Arc::clone(&authority);
        let request = request.clone();
        async move {
            Ok::<Arc<dyn InventoryCommitAuthorisation>, AppError>(Arc::new(
                PrincipalCommitAuthorisation::new(
                    Arc::new(lease.await?),
                    authority,
                    request.into(),
                ),
            ))
        }
    };

    // Hold the journal row the acknowledgement updates: the commit stops there
    // after its writes and before its final typed replay.
    let mut blocker = pool.begin().await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    let event = accepted_event(&pool, transport, "accepted").await?;
    sqlx::query("SELECT id FROM sync_webhook_event WHERE id=$1 FOR UPDATE")
        .bind(event)
        .fetch_one(&mut *blocker)
        .await?;

    let first_name = format!("ack-order-{}", unique_suffix());
    let record = source_record(domain, 853, &first_name)?;
    let writer_catalog = LocalInventoryCatalog::new(pool.clone());
    let writer_config = state
        .repositories
        .sync_mapping_configurations
        .get_document(config.reference.logical_id, config.reference.version_id)
        .await?
        .ok_or_else(|| AppError::NotFound("mapping document".into()))?;
    let writer_auth = authorisation(&state, &request).await?;
    let writer = tokio::spawn(async move {
        writer_catalog
            .apply_live_record(
                &writer_config,
                &record,
                &site_descriptor(),
                writer_auth,
                LiveEventAck {
                    event_id: event,
                    source_id: transport,
                },
            )
            .await
    });

    let mut writer_blocked = false;
    for _ in 0..1500 {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity a \
             WHERE a.datname=current_database() AND a.wait_event_type='Lock' \
               AND a.query LIKE 'UPDATE sync_webhook_event%' \
               AND $1=ANY(pg_blocking_pids(a.pid)))",
        )
        .bind(holder_pid)
        .fetch_one(&pool)
        .await?;
        if waiting {
            writer_blocked = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(writer_blocked, "the commit must wait on the journal row");
    let writer_pid: i32 = sqlx::query_scalar(
        "SELECT pid FROM pg_stat_activity \
         WHERE datname=current_database() AND wait_event_type='Lock' \
           AND query LIKE 'UPDATE sync_webhook_event%' LIMIT 1",
    )
    .fetch_one(&pool)
    .await?;

    // The supported deny mutation runs on the harness's own database through an
    // owned pool connection, so it can queue behind the open writer's
    // alert-generation row instead of mutating another database.
    let mut deny_connection = pool.acquire().await?;
    let deny_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *deny_connection)
        .await?;
    let deny_id = Uuid::now_v7();
    let deny_name = format!("ack-order-deny-{}", unique_suffix());
    let mut deny_task = tokio::spawn(async move {
        sqlx::query(
            "INSERT INTO rbac_policy (id,name,effect,actions,resource_types,constraints,subjects,resources,enabled) \
             VALUES ($1,$2,'deny',$3,$4,NULL,$5,$6,true)",
        )
        .bind(deny_id)
        .bind(&deny_name)
        .bind(json!(["CREATE"]))
        .bind(json!(["INVENTORY"]))
        .bind(json!([format!("role:{role}")]))
        .bind(json!(["inventory:*"]))
        .execute(&mut *deny_connection)
        .await
    });
    let mut deny_waited = false;
    for _ in 0..1500 {
        if deny_task.is_finished() {
            let early = (&mut deny_task).await;
            return Err(
                format!("the deny finished before it queued behind the commit: {early:?}").into(),
            );
        }
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity a \
             WHERE a.pid=$1 AND a.wait_event_type='Lock' \
               AND $2=ANY(pg_blocking_pids(a.pid)))",
        )
        .bind(deny_pid)
        .bind(writer_pid)
        .fetch_one(&pool)
        .await?;
        if waiting {
            deny_waited = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        deny_waited,
        "the deny must queue behind the commit's alert-generation row"
    );

    // Release the journal: the still-authorized writer commits first.
    blocker.commit().await?;
    let outcome = writer
        .await
        .expect("the live apply task")
        .expect("the authorized commit must win the ordering");
    assert_eq!(outcome, LiveApplyOutcome::Applied);
    assert_eq!(journal_status(&pool, event).await?, "applied");
    assert_eq!(site_count(&pool, &first_name).await?, 1);

    // The deny then commits and the evaluator sees the new policy version.
    deny_task.await.expect("the deny task")?;
    invalidate_policy_cache(&state).await?;

    // A later distinct create is refused, leaving no inventory, binding or ack.
    let second_name = format!("ack-order-late-{}", unique_suffix());
    let second_event = accepted_event(&pool, transport, "accepted").await?;
    let late = LocalInventoryCatalog::new(pool.clone())
        .apply_live_record(
            &config,
            &source_record(domain, 854, &second_name)?,
            &site_descriptor(),
            authorisation(&state, &request).await?,
            LiveEventAck {
                event_id: second_event,
                source_id: transport,
            },
        )
        .await
        .expect_err("a revoked typed CREATE must refuse the later commit");
    assert!(matches!(&late, AppError::Forbidden(_)), "{late:?}");
    assert_eq!(journal_status(&pool, second_event).await?, "accepted");
    assert_eq!(site_count(&pool, &second_name).await?, 0);

    // Removing the deny restores the controlled success path.
    delete_policy(&state, deny_id).await?;
    let third_name = format!("ack-order-restored-{}", unique_suffix());
    let third_event = accepted_event(&pool, transport, "accepted").await?;
    let restored = LocalInventoryCatalog::new(pool.clone())
        .apply_live_record(
            &config,
            &source_record(domain, 855, &third_name)?,
            &site_descriptor(),
            authorisation(&state, &request).await?,
            LiveEventAck {
                event_id: third_event,
                source_id: transport,
            },
        )
        .await?;
    assert_eq!(restored, LiveApplyOutcome::Applied);
    assert_eq!(journal_status(&pool, third_event).await?, "applied");
    assert_eq!(site_count(&pool, &third_name).await?, 1);
    isolated_app::shutdown(harness).await?;
    Ok(())
}
