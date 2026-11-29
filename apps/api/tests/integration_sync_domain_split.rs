//! Domain/transport split: two transports, one durable domain.
//!
//! A binding belongs to the domain, so a second transport of the same domain
//! resolves it and acks its outbound events against that domain — never against
//! its own transport id. Requires PostgreSQL and Redis.

mod common;

use chrono::Utc;
use serde_json::json;
use uuid::Uuid;

use piping_backend::contexts::sync::application::lock::DomainLease;
use piping_backend::contexts::sync::application::{CommitPrincipal, PrincipalCommitAuthorisation};
use piping_backend::contexts::sync::domain::{
    InventoryBinding, InventoryEntity, InventoryIdentity, LocalInventoryCatalogView, MappingRef,
    OutboundBindingChange, OutboundEvent, OutboundEventStatus, Provider, ProviderType,
};
use piping_backend::contexts::sync::infrastructure::persistence::local_inventory_target::LocalInventoryCatalog;
use piping_backend::contexts::sync::infrastructure::{
    OutboundEventRepository, ProviderRepository, SqlxOutboundEventRepository,
    SqlxProviderRepository,
};
use piping_inventory_domain::access_control::domain::service_principal_preset::inventory_source_default_policy;
use piping_inventory_domain::access_control::infrastructure::{
    PolicyRepository, SqlxPolicyRepository,
};
use piping_inventory_domain::errors::AppError;

use common::{build_test_app_state, build_test_db_pool};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const EXTERNAL_ID: &str = "explicit-7001";

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn transport_delete_preserves_uncertain_site_update_attempt() -> TestResult {
    let pool = build_test_db_pool().await?;
    let providers = SqlxProviderRepository::new(pool.clone());
    let outbox = SqlxOutboundEventRepository::new(pool.clone());
    let domain = Uuid::now_v7();
    providers.create(transport(domain, domain, true)).await?;
    let binding = InventoryBinding {
        identity: InventoryIdentity::netbox(domain, InventoryEntity::Site, &json!(7001))?,
        local_id: Uuid::now_v7(),
    };
    let mapping = MappingRef::new(Uuid::now_v7(), 1);
    let pending = OutboundEvent {
        id: Uuid::now_v7(),
        source_id: domain,
        resource_type: InventoryEntity::Site.source_key().into(),
        operation: "update".into(),
        payload: json!({"local_id": binding.local_id, "mapping_version": mapping.to_wire()}),
        status: OutboundEventStatus::Pending,
        attempts: 0,
        claim_id: None,
        claim_generation: 0,
        recovered: false,
        next_attempt_at: None,
        processed_at: None,
        correlation_id: None,
        last_error: None,
        created_at: Utc::now(),
    };
    outbox.enqueue(&pending).await?;
    let event = outbox.claim(pending.id).await?.ok_or("unclaimed fixture")?;
    let mut sender = pool.begin().await?;
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM sync_provider WHERE id=$1 FOR SHARE")
        .bind(domain)
        .fetch_one(&mut *sender)
        .await?;
    let deleting_during_reservation =
        tokio::time::timeout(std::time::Duration::from_secs(10), providers.delete(domain)).await?;
    assert!(matches!(
        deleting_during_reservation,
        Err(AppError::DatabaseUnavailable(_))
    ));
    let marker = outbox
        .begin_site_update_attempt(&event, &binding, &mapping, 1, 1, false)
        .await?
        .ok_or("failed to reserve a Site update")?;
    sender.rollback().await?;

    assert!(matches!(
        providers.delete(domain).await,
        Err(AppError::Conflict(ref reason))
            if reason == "live_update:transport_has_uncertain_attempt"
    ));
    assert!(providers.get_by_id(domain).await?.is_some());
    let stored: serde_json::Value = sqlx::query_scalar(
        "SELECT payload->'site_update_attempt' FROM sync_outbound_event WHERE id=$1",
    )
    .bind(event.id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, marker);

    // A definite precondition failure releases the deletion guard.
    let mut sender = pool.begin().await?;
    outbox
        .lock_site_update_attempt(&mut sender, &event, &marker)
        .await?;
    outbox
        .finish_site_update_attempt(&mut sender, &event, false)
        .await?;
    sender.commit().await?;
    providers.delete(domain).await?;
    assert!(providers.get_by_id(domain).await?.is_none());
    let event_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM sync_outbound_event WHERE id=$1)")
            .bind(event.id)
            .fetch_one(&pool)
            .await?;
    assert!(
        !event_exists,
        "the definite outcome is removed by the cascade"
    );
    sqlx::query("DELETE FROM rbac_policy WHERE name=$1")
        .bind(format!("inventory-source-default:{domain}"))
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM service_principal WHERE owner_domain_id=$1")
        .bind(domain)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM sync_domain WHERE id=$1")
        .bind(domain)
        .execute(&pool)
        .await?;
    Ok(())
}

fn transport(id: Uuid, domain_id: Uuid, is_enabled: bool) -> Provider {
    Provider {
        id,
        domain_id,
        name: format!("sync-domain-fixture-{id}"),
        provider_type: ProviderType::Netbox,
        config: json!({ "base_url": "http://127.0.0.1:9", "sync_mode": "bidirectional" }),
        is_enabled,
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn source_provisioning_preserves_a_revoked_identity_on_reattachment() -> TestResult {
    let pool = build_test_db_pool().await?;
    let providers = SqlxProviderRepository::new(pool.clone());
    let policies = SqlxPolicyRepository::new(pool.clone());
    let domain = Uuid::now_v7();
    let collision = policies
        .create_policy(piping_inventory_domain::access_control::domain::Policy {
            enabled: false,
            ..inventory_source_default_policy(Uuid::now_v7(), domain)
        })
        .await?;

    assert!(
        providers
            .create(transport(domain, domain, true))
            .await
            .is_err()
    );
    let partial: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sync_domain WHERE id=$1)
             OR EXISTS (SELECT 1 FROM service_principal WHERE owner_domain_id=$1)
             OR EXISTS (SELECT 1 FROM sync_provider WHERE domain_id=$1)",
    )
    .bind(domain)
    .fetch_one(&pool)
    .await?;
    assert!(
        !partial,
        "a failed policy insert must roll back source creation"
    );
    policies.delete_policy(collision.id).await?;

    providers.create(transport(domain, domain, true)).await?;
    let principal: Uuid =
        sqlx::query_scalar("SELECT service_principal_id FROM sync_provider WHERE id=$1")
            .bind(domain)
            .fetch_one(&pool)
            .await?;
    let mut grants = SqlxPolicyRepository::list_for_subjects_on_executor(
        &pool,
        &[format!("service_principal:{principal}")],
    )
    .await?;
    assert_eq!(
        grants.len(),
        1,
        "a new source gets one explicit default grant"
    );
    let grant = grants.pop().ok_or("source default grant missing")?;
    policies.set_policy_enabled(grant.id, false).await?;
    sqlx::query("UPDATE service_principal SET status='revoked', revoked_at=now() WHERE id=$1")
        .bind(principal)
        .execute(&pool)
        .await?;
    providers.delete(domain).await?;
    let replacement = Uuid::now_v7();
    providers
        .create(transport(replacement, domain, true))
        .await?;

    let reused: (Uuid, String) = sqlx::query_as(
        "SELECT sp.id, sp.status FROM sync_provider p
          JOIN service_principal sp ON sp.id=p.service_principal_id WHERE p.id=$1",
    )
    .bind(replacement)
    .fetch_one(&pool)
    .await?;
    assert_eq!(reused, (principal, "revoked".into()));
    assert!(
        SqlxPolicyRepository::list_for_subjects_on_executor(
            &pool,
            &[format!("service_principal:{principal}")],
        )
        .await?
        .is_empty(),
        "reattachment must not re-grant access"
    );

    providers.delete(replacement).await?;
    policies.delete_policy(grant.id).await?;
    sqlx::query("DELETE FROM service_principal WHERE id=$1")
        .bind(principal)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM sync_domain WHERE id=$1")
        .bind(domain)
        .execute(&pool)
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn second_transport_resolves_and_acks_the_bound_domain() -> TestResult {
    let state = build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let providers = SqlxProviderRepository::new(pool.clone());
    let outbox = SqlxOutboundEventRepository::new(pool.clone());

    let domain = Uuid::now_v7();
    let transport_a = domain;
    let transport_b = Uuid::now_v7();
    let local_id = Uuid::now_v7();

    providers
        .create(transport(transport_a, domain, true))
        .await?;
    providers
        .create(transport(transport_b, domain, false))
        .await?;
    // An explicit binding: its external id and local id are chosen, so neither
    // can be the derivative of the transport uuid.
    sqlx::query(
        "INSERT INTO sync_inventory_binding \
         (domain_id, source_entity, external_id, target_entity, local_id) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(domain)
    .bind(InventoryEntity::Site.source_key())
    .bind(EXTERNAL_ID)
    .bind(InventoryEntity::Site.target_key())
    .bind(local_id)
    .execute(&pool)
    .await?;

    let provider_b = providers
        .get_by_id(transport_b)
        .await?
        .ok_or("transport B must exist")?;
    assert_eq!(provider_b.domain_id, domain);
    let provider_a = providers
        .get_by_id(transport_a)
        .await?
        .ok_or("transport A must exist")?;
    assert_eq!(provider_a.domain_id, domain);

    // One enabled writer per domain: enabling B beside A fails closed.
    assert!(providers.set_enabled(transport_b, true).await.is_err());

    // B resolves the binding of its domain, not its own identity.
    let catalog = LocalInventoryCatalog::new(pool.clone());
    let binding = catalog
        .binding_for_local(InventoryEntity::Site, local_id)
        .await?
        .ok_or("the bound site must resolve through its domain")?;
    assert_eq!(binding.identity.domain_id, domain);
    assert_eq!(binding.identity.external_id, EXTERNAL_ID);
    assert_eq!(binding.local_id, local_id);
    assert_ne!(
        binding.identity.local_id(),
        local_id,
        "the stored binding must stay explicit rather than derived"
    );

    // The outbound event names transport B; its ack must be owned by domain D.
    let claim_id = Uuid::now_v7();
    let event = OutboundEvent {
        id: Uuid::now_v7(),
        source_id: transport_b,
        resource_type: InventoryEntity::Site.source_key().to_string(),
        operation: "update".to_string(),
        payload: json!({ "local_id": local_id.to_string() }),
        status: OutboundEventStatus::InProgress,
        attempts: 1,
        claim_id: Some(claim_id),
        claim_generation: 1,
        recovered: false,
        next_attempt_at: None,
        processed_at: None,
        correlation_id: None,
        last_error: None,
        created_at: Utc::now(),
    };
    sqlx::query(
        "INSERT INTO sync_outbound_event \
         (id, source_id, resource_type, operation, payload, status, attempts, claim_id, claim_generation) \
         VALUES ($1, $2, $3, 'update', $4, 'in_progress', 1, $5, 1)",
    )
    .bind(event.id)
    .bind(event.source_id)
    .bind(&event.resource_type)
    .bind(&event.payload)
    .bind(claim_id)
    .execute(&pool)
    .await?;

    providers.set_enabled(transport_a, false).await?;
    providers.set_enabled(transport_b, true).await?;
    let service_principal_id = providers
        .domain_principal(transport_b, domain, Some(true))
        .await?
        .ok_or("transport B principal missing")?;
    let lease = DomainLease::acquire(state.redis.clone(), domain, 60).await?;
    lease
        .run(|lease| {
            let authorisation = PrincipalCommitAuthorisation::new(
                lease,
                state.services.principal_authority.clone(),
                CommitPrincipal::InventorySource {
                    service_principal_id,
                    domain_id: domain,
                },
            );
            let outbox = outbox.clone();
            let event = event.clone();
            let binding = binding.clone();
            async move {
                outbox
                    .complete(&event, OutboundBindingChange::Bind(binding), &authorisation)
                    .await
            }
        })
        .await?;

    let status: String = sqlx::query_scalar("SELECT status FROM sync_outbound_event WHERE id=$1")
        .bind(event.id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(status, "succeeded");

    let bindings: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sync_inventory_binding WHERE domain_id=$1")
            .bind(domain)
            .fetch_one(&pool)
            .await?;
    assert_eq!(bindings, 1, "a completion must not duplicate the binding");
    let (stored_external, stored_local): (String, Uuid) = sqlx::query_as(
        "SELECT external_id, local_id FROM sync_inventory_binding WHERE domain_id=$1",
    )
    .bind(domain)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored_external, EXTERNAL_ID);
    assert_eq!(stored_local, local_id);

    sqlx::query("DELETE FROM sync_inventory_binding WHERE domain_id=$1")
        .bind(domain)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM sync_outbound_event WHERE id=$1")
        .bind(event.id)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM sync_provider WHERE domain_id=$1")
        .bind(domain)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM rbac_policy WHERE name=$1")
        .bind(format!("inventory-source-default:{domain}"))
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM service_principal WHERE owner_domain_id=$1")
        .bind(domain)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM sync_domain WHERE id=$1")
        .bind(domain)
        .execute(&pool)
        .await?;
    Ok(())
}
