//! Integration tests for NetBox inbound/outbound source sync flow.
//!
//! Requires PostgreSQL and Redis. Run with:
//! `cargo test --test integration_netbox_source_flow -- --ignored`

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::header::{ETAG, IF_MATCH},
    http::{HeaderMap, Request},
    middleware,
    response::IntoResponse,
    routing::get,
};
use openssl::{hash::MessageDigest, pkey::PKey, sign::Signer};
use piping_backend::contexts::sync::domain::{
    ConflictMode, EntityMapping, FieldMapping, InventoryBinding, InventoryEntity,
    InventoryIdentity, MappingConfiguration, MappingConfigurationStatus, MappingDirection,
    MappingRef, MappingTarget, OutboundEvent, OutboundEventStatus,
};
use piping_backend::contexts::sync::infrastructure::OutboundEventRepository;
use piping_backend::contexts::sync::infrastructure::persistence::MappingConfigurationRepository;
use piping_inventory_domain::access_control::domain::{Action, Policy, PolicyEffect, ResourceType};
use piping_inventory_domain::access_control::infrastructure::{
    PolicyRepository, SqlxPolicyRepository,
};
use serde_json::{Value, json};
use sqlx::{Connection, Row};
use tower::ServiceExt;
use uuid::Uuid;

use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, login_and_get_cookie, request,
    unique_suffix,
};

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn signed_interface_template_scope_keeps_foreign_and_unbound_dependents_private()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let mock = &app.inbound_mock;
    let suffix = unique_suffix();
    let secret = format!("template-webhook-{suffix}");
    let provider = create_provider(
        &app.router,
        &app.cookie,
        &mock.base_url,
        "bidirectional",
        &secret,
    )
    .await?;
    let pool = &app.state.db_pool;
    let domain: Uuid = sqlx::query_scalar("SELECT domain_id FROM sync_provider WHERE id=$1")
        .bind(provider)
        .fetch_one(pool)
        .await?;
    let mappings: Vec<_> = [
        (InventoryEntity::Manufacturer, "name slug description comments"),
        (InventoryEntity::DeviceType, "model slug manufacturer u_height is_full_depth exclude_from_utilization comments description part_number subdevice_role"),
        (InventoryEntity::InterfaceTemplate, "name label description device_type type enabled mgmt_only bridge"),
    ]
    .into_iter()
    .map(|(entity, fields)| {
        let field_mappings: Vec<_> = fields
            .split_whitespace()
            .map(|field| json!({
                "source_field": field, "target_field": field,
                "forward_transform": {"op": "identity", "args": [{"field": field}]},
            }))
            .collect();
        json!({
            "source_entity": entity.source_key(), "target_entity": entity.target_key(),
            "field_mappings": field_mappings,
        })
    })
    .collect();
    let (status, response) = request(
        &app.router,
        "POST",
        "/api/v1/sync/mapping-configurations",
        Some(
            &json!({
                "provider_id": provider, "name": format!("templates-{suffix}"),
                "target": {"kind": "local_inventory"},
                "direction": "bidirectional", "conflict_mode": "source_wins",
                "entity_mappings": mappings,
            })
            .to_string(),
        ),
        Some(&app.cookie),
    )
    .await?;
    assert_eq!(
        status,
        axum::http::StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&response)
    );

    let template = |id, name, label, bridge| {
        json!({
            "id": id, "name": name, "label": label, "description": "", "type": "1000base-t",
            "device_type": {"id": 202}, "enabled": true, "mgmt_only": false, "bridge": bridge,
        })
    };
    for (collection, model, record) in [
        (
            "manufacturers",
            "dcim.manufacturer",
            json!({
                "id": 201, "name": format!("manufacturer-{suffix}"), "slug": format!("manufacturer-{suffix}"),
                "description": "", "comments": "",
            }),
        ),
        (
            "device-types",
            "dcim.devicetype",
            json!({
                "id": 202, "model": format!("device-type-{suffix}"), "slug": format!("device-type-{suffix}"),
                "manufacturer": {"id": 201}, "u_height": 1, "is_full_depth": true, "exclude_from_utilization": false,
                "comments": "", "description": "", "part_number": "", "subdevice_role": "",
            }),
        ),
        (
            "interface-templates",
            "dcim.interfacetemplate",
            template(403, "bridge", "", Value::Null),
        ),
        (
            "interface-templates",
            "dcim.interfacetemplate",
            template(404, "member", "", json!({"id": 403})),
        ),
    ] {
        let id = record["id"].as_i64().expect("fixture identity");
        mock.put_hardware(collection, id, record).await;
        let payload = webhook_payload(
            "created",
            model,
            Some(id.to_string()),
            &format!("seed-{id}"),
            None,
        );
        let (status, body) = send_signed_webhook(&app.router, provider, &payload, &secret).await?;
        assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{model}: {body}");
        assert_eq!(body["status"], "applied");
    }
    let bindings: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT external_id,local_id FROM sync_inventory_binding WHERE domain_id=$1",
    )
    .bind(domain)
    .fetch_all(pool)
    .await?;
    let bindings: HashMap<_, _> = bindings.into_iter().collect();
    let (device_type, bridge, member) = (bindings["202"], bindings["403"], bindings["404"]);

    let model = "dcim.interfacetemplate";
    mock.put_hardware(
        "interface-templates",
        404,
        template(404, "member", "allowed", json!({"id": 403})),
    )
    .await;
    let payload = webhook_payload("updated", model, Some("404".into()), "bound-template", None);
    let (status, body) = send_signed_webhook(&app.router, provider, &payload, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "applied");
    let persisted: (String, Option<Uuid>) =
        sqlx::query_as("SELECT label,bridge_id FROM dcim_interfacetemplate WHERE id=$1")
            .bind(member)
            .fetch_one(pool)
            .await?;
    assert_eq!(persisted, ("allowed".to_string(), Some(bridge)));

    let hidden_name = format!("hidden-port-{suffix}");
    let (status, response) = request(
        &app.router, "POST", "/api/v1/inventory/interface-templates",
        Some(&json!({"name": hidden_name, "device_type_id": device_type, "bridge_id": member, "type": "1000base-t"}).to_string()),
        Some(&app.cookie),
    ).await?;
    assert_eq!(
        status,
        axum::http::StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&response)
    );
    let hidden: Uuid = serde_json::from_slice::<Value>(&response)?
        .get("id")
        .and_then(Value::as_str)
        .expect("created template id")
        .parse()?;
    let other_domain = Uuid::now_v7();
    sqlx::query("INSERT INTO sync_domain (id, name) VALUES ($1,$2)")
        .bind(other_domain)
        .bind(format!("detached-template-{suffix}"))
        .execute(pool)
        .await?;

    mock.put_hardware(
        "interface-templates",
        404,
        template(404, "member", "must-roll-back", json!({"id": 403})),
    )
    .await;
    for (request_id, foreign) in [("unbound-dependent", false), ("foreign-dependent", true)] {
        if foreign {
            sqlx::query("INSERT INTO sync_inventory_binding (domain_id,source_entity,external_id,target_entity,local_id) VALUES ($1,$2,'405',$3,$4)")
                .bind(other_domain).bind(InventoryEntity::InterfaceTemplate.source_key())
                .bind(InventoryEntity::InterfaceTemplate.target_key()).bind(hidden).execute(pool).await?;
        }
        let ids = [bridge, member, hidden];
        let before = template_webhook_state(pool, provider, &ids, request_id).await?;
        let payload = webhook_payload("updated", model, Some("404".into()), request_id, None);
        let (status, body) = send_signed_webhook(&app.router, provider, &payload, &secret).await?;
        assert_eq!(
            status,
            axum::http::StatusCode::FORBIDDEN,
            "{request_id}: {body}"
        );
        assert_eq!(body["message"], "Access denied");
        assert!(!body.to_string().contains(&hidden_name));
        assert!(!body.to_string().contains(&hidden.to_string()));
        assert_eq!(
            template_webhook_state(pool, provider, &ids, request_id).await?,
            before,
            "{request_id}"
        );

        let (event, journal_status): (Uuid, String) = sqlx::query_as(
            "SELECT id,status FROM sync_webhook_event WHERE source_id=$1 AND request_id=$2",
        )
        .bind(provider)
        .bind(request_id)
        .fetch_one(pool)
        .await?;
        assert_eq!(journal_status, "failed");
        let audit: Vec<(String, String)> = sqlx::query_as(
            "SELECT event_type,metadata #>> '{audit_context,correlation,causation_id}' \
             FROM audit_event WHERE target_id=$1 AND metadata->>'request_id'=$2 ORDER BY event_type",
        ).bind(provider).bind(request_id).fetch_all(pool).await?;
        assert_eq!(
            audit,
            vec![
                ("sync.webhook.inbound.accepted".into(), event.to_string()),
                ("sync.webhook.inbound.failed".into(), event.to_string()),
            ]
        );
    }
    Ok(())
}

async fn template_webhook_state(
    pool: &sqlx::PgPool,
    provider: Uuid,
    ids: &[Uuid],
    request_id: &str,
) -> Result<Value, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
          'rows', (SELECT jsonb_agg(to_jsonb(t) ORDER BY id) FROM dcim_interfacetemplate t WHERE id=ANY($2)),
          'bindings', (SELECT jsonb_agg(to_jsonb(b) ORDER BY domain_id,external_id) FROM sync_inventory_binding b WHERE local_id=ANY($2)),
          'jobs', (SELECT jsonb_agg(to_jsonb(j) ORDER BY id) FROM sync_job j WHERE provider_id=$1),
          'live_state', (SELECT jsonb_agg(to_jsonb(s) ORDER BY s.domain_id,s.local_id) FROM sync_live_state s WHERE local_id=ANY($2)),
          'live_fields', (SELECT jsonb_agg(to_jsonb(f) ORDER BY f.domain_id,f.local_id,f.source_field) FROM sync_live_field f WHERE local_id=ANY($2)),
          'capture', (SELECT jsonb_agg(to_jsonb(c) ORDER BY id) FROM sync_captured_change c WHERE local_id=ANY($2)),
          'outbound', (SELECT jsonb_agg(to_jsonb(o) ORDER BY id) FROM sync_outbound_event o WHERE source_id=$1),
          'events', (SELECT jsonb_agg(to_jsonb(o) ORDER BY id) FROM inventory_event_outbox o WHERE object_id=ANY($2)),
          'deliveries', (SELECT jsonb_agg(to_jsonb(d) ORDER BY d.id) FROM inventory_event_delivery d
                        JOIN inventory_event_outbox o ON o.id=d.event_id WHERE o.object_id=ANY($2)),
          'other_audit', (SELECT jsonb_agg(to_jsonb(a) ORDER BY id) FROM audit_event a
                          WHERE target_id=$1 AND metadata->>'request_id' IS DISTINCT FROM $3)
        )",
    )
    .bind(provider).bind(ids).bind(request_id).fetch_one(pool).await
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_netbox_source_flow -- --ignored
async fn signed_webhook_is_accepted_and_persisted_in_journal()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = "netbox-secret";
    let provider_id = create_provider_with_secret(&app, secret).await?;
    let created_name = format!("site-created-{}", unique_suffix());
    app.inbound_mock.put_site(8104, &created_name).await;
    let request_id = Uuid::now_v7().to_string();
    let mut payload = webhook_payload(
        "created",
        "dcim.site",
        Some("8104".to_string()),
        &request_id,
        Some(&created_name),
    );
    payload["data"]["id"] = json!(8104);

    let (status, body) = send_signed_webhook(&app.router, provider_id, &payload, secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert_eq!(body["model"], "dcim.site");
    assert_eq!(body["request_id"], request_id);
    assert_eq!(
        body.get("status").and_then(Value::as_str),
        Some("applied"),
        "expected applied for supported model create"
    );

    let row = sqlx::query(
        r#"
        SELECT model, request_id, dedup_key
        FROM sync_webhook_event
        WHERE source_id = $1
        "#,
    )
    .bind(provider_id)
    .fetch_all(&app.state.db_pool)
    .await
    .expect("webhook journal");
    assert_eq!(row.len(), 1);
    assert_eq!(row[0].try_get::<String, _>("model")?, "dcim.site");
    assert_eq!(row[0].try_get::<String, _>("request_id")?, request_id);
    assert_eq!(
        row[0].try_get::<String, _>("dedup_key")?,
        format!("{request_id}:created:dcim.site:8104")
    );

    let row = sqlx::query(
        r#"
        SELECT COUNT(*) AS count
        FROM audit_event
        WHERE target_id = $1
          AND event_type IN ('sync.webhook.inbound.accepted', 'sync.webhook.inbound.applied')
        "#,
    )
    .bind(provider_id)
    .fetch_one(&app.state.db_pool)
    .await
    .expect("audit count");
    let audit_count: i64 = row.try_get("count").expect("count");
    assert_eq!(audit_count, 2, "expected accepted+applied audit events");
    let typed_actor: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_event a \
         JOIN sync_provider p ON p.id=a.target_id AND p.service_principal_id=a.actor_service_principal_id \
         JOIN sync_webhook_event e ON e.source_id=p.id \
         WHERE p.id=$1 AND a.event_type='sync.webhook.inbound.applied' \
           AND a.actor_kind='service_principal' AND a.actor_user_id IS NULL \
           AND a.metadata #>> '{audit_context,correlation,causation_id}' = e.id::text",
    )
    .bind(provider_id)
    .fetch_one(&app.state.db_pool)
    .await?;
    assert_eq!(typed_actor, 1);
    Ok(())
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_netbox_source_flow -- --ignored
async fn duplicate_webhook_delivery_is_deduplicated()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = "netbox-secret";
    let provider_id = create_provider_with_secret(&app, secret).await?;
    let site_id = "8105".to_string();
    let dedup_name = format!("site-dup-{}", unique_suffix());
    app.inbound_mock.put_site(8105, &dedup_name).await;
    let payload = webhook_payload(
        "created",
        "dcim.site",
        Some(site_id),
        "request-flow-2",
        Some(&dedup_name),
    );

    let (status, _) = send_signed_webhook(&app.router, provider_id, &payload, secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    let (status, body) = send_signed_webhook(&app.router, provider_id, &payload, secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert_eq!(
        body.get("status").and_then(Value::as_str),
        Some("deduplicated")
    );

    let row = sqlx::query(
        r#"
        SELECT COUNT(*) AS count
        FROM sync_webhook_event
        WHERE source_id = $1
        "#,
    )
    .bind(provider_id)
    .fetch_one(&app.state.db_pool)
    .await
    .expect("journal count");
    let count: i64 = row.try_get("count").expect("count");
    assert_eq!(count, 1);
    Ok(())
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_netbox_source_flow -- --ignored
async fn unmapped_model_event_is_marked_ignored_without_inventory_mutation()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = "netbox-secret";
    let provider_id = create_provider_with_secret(&app, secret).await?;

    let before = inventory_site_count(&app.state.db_pool).await?;
    let payload = webhook_payload(
        "updated",
        "ipam.prefix",
        Some(Uuid::now_v7().to_string()),
        "request-flow-3",
        Some("ignored-resource"),
    );

    let (status, body) = send_signed_webhook(&app.router, provider_id, &payload, secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert_eq!(body.get("status").and_then(Value::as_str), Some("ignored"));
    let after = inventory_site_count(&app.state.db_pool).await?;
    assert_eq!(before, after, "unsupported model must not mutate sites");
    let unknown = webhook_payload(
        "updated",
        "dcim.unknown_model",
        Some("123".into()),
        "unknown-model",
        None,
    );
    let (status, body) = send_signed_webhook(&app.router, provider_id, &unknown, secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert_eq!(body["status"], "ignored");
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn provider_without_active_mapping_ignores_webhook()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = format!("no-mapping-{}", unique_suffix());
    let provider = create_provider(
        &app.router,
        &app.cookie,
        &app.inbound_mock.base_url,
        "bidirectional",
        &secret,
    )
    .await?;
    let name = format!("unmapped-{}", unique_suffix());
    app.inbound_mock.put_site(8120, &name).await;
    let before = inventory_site_count(&app.state.db_pool).await?;
    let payload = webhook_payload(
        "created",
        "dcim.site",
        Some("8120".into()),
        "no-active-mapping",
        Some(&name),
    );
    let (status, body) = send_signed_webhook(&app.router, provider, &payload, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert_eq!(body["status"], "ignored");
    assert_eq!(inventory_site_count(&app.state.db_pool).await?, before);
    assert_eq!(site_binding_count(&app.state.db_pool, provider).await?, 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn supported_update_event_updates_local_site_entity()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = "netbox-secret";
    let provider_id = create_provider_with_secret(&app, secret).await?;
    let old_name = format!("site-old-name-{}", unique_suffix());
    let new_name = format!("site-new-name-{}", unique_suffix());
    app.inbound_mock.put_site(41, &old_name).await;
    {
        let mut sites = app.inbound_mock.state.sites.lock().await;
        let record = sites
            .iter_mut()
            .find(|record| record["id"] == 41)
            .ok_or("mock site missing")?;
        record["description"] = json!("retained description");
        record["comments"] = json!("retained comment");
    }
    let create = webhook_payload(
        "created",
        "dcim.site",
        Some("41".into()),
        "initial-site",
        None,
    );
    let (status, body) = send_signed_webhook(&app.router, provider_id, &create, secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "applied");
    let (site_id, job_id): (Uuid, Uuid) = sqlx::query_as(
        "SELECT local_id,last_seen_job_id FROM sync_inventory_binding \
         WHERE domain_id=$1 AND source_entity='dcim.sites' AND external_id='41' \
           AND target_entity='piping.inventory.site'",
    )
    .bind(provider_id)
    .fetch_one(&app.state.db_pool)
    .await?;
    let other_name = format!("unrelated-site-{}", unique_suffix());
    let other_id = create_site(&app.router, &app.cookie, &other_name).await?;
    {
        let mut sites = app.inbound_mock.state.sites.lock().await;
        let record = sites
            .iter_mut()
            .find(|record| record["id"] == 41)
            .ok_or("mock site missing")?;
        record["name"] = json!(new_name);
    }

    let mut payload = webhook_payload(
        "updated",
        "dcim.site",
        Some("41".to_string()),
        "request-flow-4",
        Some("payload-name-must-not-be-used"),
    );
    payload["data"]["local_id"] = json!(other_id);
    let (status, body) = send_signed_webhook(&app.router, provider_id, &payload, secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{body}");
    assert_eq!(body.get("status").and_then(Value::as_str), Some("applied"));

    let (status, body) = request(
        &app.router,
        "GET",
        &format!("/api/v1/inventory/sites/{site_id}"),
        None,
        Some(&app.cookie),
    )
    .await
    .expect("get site");
    assert_eq!(status, axum::http::StatusCode::OK);
    let site: Value = serde_json::from_slice(&body).expect("site json");
    assert_eq!(
        site.get("name").and_then(Value::as_str),
        Some(new_name.as_str())
    );
    assert_eq!(site["description"], "retained description");
    assert_eq!(site["comments"], "retained comment");
    let binding = sqlx::query("SELECT local_id,last_seen_job_id FROM sync_inventory_binding WHERE domain_id=$1 AND source_entity='dcim.sites' AND external_id='41' AND target_entity='piping.inventory.site'")
        .bind(provider_id).fetch_one(&app.state.db_pool).await?;
    assert_eq!(binding.try_get::<Uuid, _>("local_id")?, site_id);
    let last_seen = binding.try_get::<Option<Uuid>, _>("last_seen_job_id")?;
    assert!(last_seen.is_some());
    assert_ne!(
        last_seen,
        Some(job_id),
        "live commit records its own sync job"
    );
    let other: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id=$1")
        .bind(other_id)
        .fetch_one(&app.state.db_pool)
        .await?;
    assert_eq!(
        other, other_name,
        "payload local_id is not an identity authority"
    );
    let (status, captured): (String, bool) = sqlx::query_as(
        "SELECT w.status, EXISTS (SELECT 1 FROM sync_captured_change \
         WHERE source_entity='dcim.sites' AND local_id=$2) \
         FROM sync_webhook_event w WHERE w.source_id=$1 AND w.request_id='request-flow-4'",
    )
    .bind(provider_id)
    .bind(site_id)
    .fetch_one(&app.state.db_pool)
    .await?;
    assert_eq!(status, "applied");
    assert!(!captured, "the source update must not emit a native change");
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn requestless_updates_use_upstream_timestamp_for_delivery_identity()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = format!("requestless-{}", unique_suffix());
    let provider = create_provider_with_secret(&app, &secret).await?;
    let initial_name = format!("requestless-initial-{}", unique_suffix());
    let first_name = format!("requestless-first-{}", unique_suffix());
    let second_name = format!("requestless-second-{}", unique_suffix());
    app.inbound_mock.put_site(8141, &initial_name).await;

    let create = webhook_payload("created", "dcim.site", Some("8141".into()), "initial", None);
    let (status, body) = send_signed_webhook(&app.router, provider, &create, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert_eq!(body["status"], "applied");
    let site_id: Uuid = sqlx::query_scalar(
        "SELECT local_id FROM sync_inventory_binding \
         WHERE domain_id=$1 AND source_entity='dcim.sites' AND external_id='8141' \
           AND target_entity='piping.inventory.site'",
    )
    .bind(provider)
    .fetch_one(&app.state.db_pool)
    .await?;

    app.inbound_mock.put_site(8141, &first_name).await;
    let mut update = webhook_payload("updated", "dcim.site", Some("8141".into()), "unused", None);
    update
        .as_object_mut()
        .ok_or("webhook object")?
        .remove("request");
    update["data"]["id"] = json!(8141);
    update["timestamp"] = json!("2026-02-11T12:00:01Z");
    let (status, body) = send_signed_webhook(&app.router, provider, &update, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert_eq!(body["status"], "applied");
    assert!(body["request_id"].is_null());

    let (status, body) = send_signed_webhook(&app.router, provider, &update, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert_eq!(body["status"], "deduplicated");
    assert!(body["request_id"].is_null());

    app.inbound_mock.put_site(8141, &second_name).await;
    let mut different = update.clone();
    different["data"]["id"] = json!("08141");
    let (status, _) = send_signed_webhook(&app.router, provider, &different, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    let name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id=$1")
        .bind(site_id)
        .fetch_one(&app.state.db_pool)
        .await?;
    assert_eq!(name, first_name);

    update["timestamp"] = json!("2026-02-11T12:00:02Z");
    let (status, body) = send_signed_webhook(&app.router, provider, &update, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert_eq!(body["status"], "applied");
    assert!(body["request_id"].is_null());
    let (bound_site, name): (Uuid, String) = sqlx::query_as(
        "SELECT b.local_id,s.name FROM sync_inventory_binding b \
         JOIN dcim_site s ON s.id=b.local_id \
         WHERE b.domain_id=$1 AND b.source_entity='dcim.sites' AND b.external_id='8141' \
           AND b.target_entity='piping.inventory.site'",
    )
    .bind(provider)
    .fetch_one(&app.state.db_pool)
    .await?;
    assert_eq!(bound_site, site_id);
    assert_eq!(name, second_name);
    let (total, applied_without_request): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE status='applied' AND request_id IS NULL) \
         FROM sync_webhook_event WHERE source_id=$1 AND event_type='updated'",
    )
    .bind(provider)
    .fetch_one(&app.state.db_pool)
    .await?;
    assert_eq!((total, applied_without_request), (2, 2));
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn revoked_principal_refuses_signed_live_delivery_without_an_inventory_write()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = format!("webhook-{}", unique_suffix());
    let provider = create_provider_with_secret(&app, &secret).await?;
    let pool = &app.state.db_pool;
    let revoked = sqlx::query(
        "UPDATE service_principal sp SET status='revoked', revoked_at=now() \
         FROM sync_provider p WHERE p.id=$1 AND p.service_principal_id=sp.id",
    )
    .bind(provider)
    .execute(pool)
    .await?;
    assert_eq!(revoked.rows_affected(), 1);
    let before = inventory_site_count(pool).await?;
    let site_name = format!("revoked-provider-site-{}", unique_suffix());
    app.inbound_mock.put_site(8190, &site_name).await;
    let payload = webhook_payload(
        "created",
        "dcim.site",
        Some("8190".into()),
        "revoked-source",
        Some(&site_name),
    );
    let (status, _) = send_signed_webhook(&app.router, provider, &payload, &secret).await?;

    assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
    assert_eq!(inventory_site_count(pool).await?, before);
    assert_eq!(site_binding_count(pool, provider).await?, 0);
    let status: String = sqlx::query_scalar(
        "SELECT status FROM sync_webhook_event WHERE source_id=$1 AND request_id='revoked-source'",
    )
    .bind(provider)
    .fetch_one(pool)
    .await?;
    assert_eq!(status, "failed");
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn inbound_create_rolls_back_when_the_source_is_revoked_during_write()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = format!("webhook-{}", unique_suffix());
    let provider = create_provider_with_secret(&app, &secret).await?;
    let pool = &app.state.db_pool;
    let site = format!("site-revoked-during-write-{}", unique_suffix());
    app.inbound_mock.put_site(8191, &site).await;
    let payload = webhook_payload(
        "created",
        "dcim.site",
        Some("8191".into()),
        "revoked-during-write",
        Some(&site),
    );

    // Do not consume the two connections used by the webhook writer.
    let control = common::build_test_db_pool().await?;
    let mut gate = control.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    // Allow observation, but hold the INSERT until revocation has committed.
    sqlx::query("LOCK TABLE dcim_site IN SHARE MODE")
        .execute(&mut *gate)
        .await?;
    let delivery = send_signed_webhook(&app.router, provider, &payload, &secret);
    tokio::pin!(delivery);
    tokio::select! {
        early = &mut delivery => {
            let (status, body) = early?;
            return Err(format!("writer never reached the INSERT fence: {status} {body}").into());
        }
        result = wait_for_site_insert(&control, blocker) => result?,
    }
    let revoked = sqlx::query(
        "UPDATE service_principal sp SET status='revoked', revoked_at=now() \
         FROM sync_provider p WHERE p.id=$1 AND p.service_principal_id=sp.id",
    )
    .bind(provider)
    .execute(&control)
    .await?;
    assert_eq!(revoked.rows_affected(), 1);
    gate.commit().await?;
    let (status, body) = tokio::time::timeout(std::time::Duration::from_secs(15), &mut delivery)
        .await
        .map_err(|_| "revoked writer did not return after releasing its INSERT")??;
    assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
    let persisted: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM dcim_site WHERE name=$1)")
        .bind(&site)
        .fetch_one(pool)
        .await?;
    assert!(!persisted);
    assert_eq!(site_binding_count(pool, provider).await?, 0);
    let status: String = sqlx::query_scalar(
        "SELECT status FROM sync_webhook_event WHERE source_id=$1 AND request_id='revoked-during-write'",
    )
    .bind(provider)
    .fetch_one(pool)
    .await?;
    assert_eq!(status, "failed");
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn contested_inbound_create_does_not_adopt_the_winning_native_row()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use piping_inventory_domain::inventory::application::mutation_context::{
        InternalMutationOrigin, InventoryMutationContext,
    };
    use piping_inventory_domain::inventory::infrastructure::persistence::repositories::write_transaction;

    let app = build_authed_app().await?;
    let secret = format!("webhook-{}", unique_suffix());
    let provider = create_provider_with_secret(&app, &secret).await?;
    let pool = &app.state.db_pool;
    let name = format!("contested-source-{}", unique_suffix());
    let winner = Uuid::now_v7();
    let control = common::build_test_db_pool().await?;
    let mut gate = control.begin().await?;
    InventoryMutationContext::internal(InternalMutationOrigin::RestoreRun(Uuid::now_v7()))?
        .scope(write_transaction::initialize(&mut gate))
        .await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    sqlx::query(
        "INSERT INTO dcim_site (id,name,slug,status,description,custom_field_data,facility,physical_address,shipping_address,comments) \
         VALUES ($1,$2,$2,'active','competing local row','{}','','','','')",
    )
    .bind(winner)
    .bind(&name)
    .execute(&mut *gate)
    .await?;
    app.inbound_mock.put_site(8192, &name).await;
    let body = webhook_payload(
        "created",
        "dcim.site",
        Some("8192".into()),
        "contested-site",
        Some(&name),
    );
    let delivery = send_signed_webhook(&app.router, provider, &body, &secret);
    tokio::pin!(delivery);
    tokio::select! {
        early = &mut delivery => {
            let (status, body) = early?;
            return Err(format!("writer never reached the contested insert: {status} {body}").into());
        }
        result = wait_for_site_insert(&control, blocker) => result?,
    }
    gate.commit().await?;
    let (status, body) = tokio::time::timeout(std::time::Duration::from_secs(15), &mut delivery)
        .await
        .map_err(|_| "contested writer did not return after the native INSERT committed")??;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{body}");
    let persisted: (Uuid, String) =
        sqlx::query_as("SELECT id,description FROM dcim_site WHERE name=$1")
            .bind(&name)
            .fetch_one(pool)
            .await?;
    assert_eq!(persisted, (winner, "competing local row".into()));
    assert_eq!(site_binding_count(pool, provider).await?, 0);
    let status: String = sqlx::query_scalar(
        "SELECT status FROM sync_webhook_event WHERE source_id=$1 AND request_id='contested-site'",
    )
    .bind(provider)
    .fetch_one(pool)
    .await?;
    assert_eq!(status, "failed");
    Ok(())
}

async fn wait_for_site_insert(
    pool: &sqlx::PgPool,
    blocker: i32,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let wait = async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
                 WHERE datname=current_database() AND query LIKE 'INSERT INTO dcim_site%' \
                 AND $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(pool)
            .await?;
            if blocked {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(15), wait)
        .await
        .map_err(|_| "webhook writer did not reach the blocked Site INSERT")??;
    Ok(())
}

#[tokio::test]
#[ignore] // Requires isolated PostgreSQL and Redis.
async fn unbound_webhook_cannot_adopt_a_local_site_by_uuid_or_name()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = Uuid::now_v7().to_string();
    let provider = create_provider_with_secret(&app, &secret).await?;
    let name = format!("local-only-{}", unique_suffix());
    let site = create_site(&app.router, &app.cookie, &name).await?;
    let remote_name = format!("remote-only-{}", unique_suffix());
    app.inbound_mock.put_site(8103, &remote_name).await;
    for (remote_id, expected) in [
        ("8103".to_string(), axum::http::StatusCode::ACCEPTED),
        (site.to_string(), axum::http::StatusCode::BAD_REQUEST),
    ] {
        let mut payload = webhook_payload(
            "updated",
            "dcim.site",
            Some(remote_id),
            "unbound-identity",
            Some("must-not-overwrite"),
        );
        payload["data"]["local_id"] = json!(site);
        let (status, body) = send_signed_webhook(&app.router, provider, &payload, &secret).await?;
        assert_eq!(status, expected);
        if expected == axum::http::StatusCode::ACCEPTED {
            assert_eq!(body["status"], "applied");
        }
    }
    let original_slug: Option<String> =
        sqlx::query_scalar("SELECT slug FROM dcim_site WHERE id=$1")
            .bind(site)
            .fetch_one(&app.state.db_pool)
            .await?;
    let mut payload = webhook_payload(
        "updated",
        "dcim.site",
        Some("8108".to_string()),
        "natural-key-adoption",
        Some(&name),
    );
    app.inbound_mock.put_site(8108, &name).await;
    payload["data"]["slug"] = json!("must-not-adopt-by-name");
    let (status, body) = send_signed_webhook(&app.router, provider, &payload, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
    let retained_slug: Option<String> =
        sqlx::query_scalar("SELECT slug FROM dcim_site WHERE id=$1")
            .bind(site)
            .fetch_one(&app.state.db_pool)
            .await?;
    assert_eq!(retained_slug, original_slug);
    let retained: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id=$1")
        .bind(site)
        .fetch_one(&app.state.db_pool)
        .await?;
    assert_eq!(retained, name);
    assert_eq!(site_binding_count(&app.state.db_pool, provider).await?, 1);
    Ok(())
}

#[tokio::test]
#[ignore] // Requires isolated PostgreSQL and Redis.
async fn inbound_create_refuses_a_reference_bound_only_to_another_domain_then_accepts_its_own()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = format!("webhook-{}", unique_suffix());
    let source = create_provider_with_secret(&app, &secret).await?;
    let other_source =
        create_provider_with_secret(&app, &format!("webhook-{}", unique_suffix())).await?;
    let pool = &app.state.db_pool;
    let suffix = unique_suffix();

    let own_tenant = seed_tenant(pool, &format!("tenant-own-{suffix}")).await?;
    let other_tenant = seed_tenant(pool, &format!("tenant-other-{suffix}")).await?;
    seed_tenant_binding(pool, source, "900", own_tenant).await?;
    seed_tenant_binding(pool, other_source, "901", other_tenant).await?;

    let refused_name = format!("tenant-outside-domain-{suffix}");
    app.inbound_mock.put_site(8130, &refused_name).await;
    point_mock_site_at_tenant(&app, 8130, 901).await?;
    let before = inventory_site_count(pool).await?;
    let payload = webhook_payload(
        "created",
        "dcim.site",
        Some("8130".into()),
        "reference-outside-domain",
        Some(&refused_name),
    );
    let (status, body) = send_signed_webhook(&app.router, source, &payload, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string().contains("target_reference_missing"),
        "the refusal must name the unresolvable reference, got {body}"
    );
    assert_eq!(inventory_site_count(pool).await?, before);
    assert_eq!(site_binding_count(pool, source).await?, 0);
    let refused_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_site WHERE name=$1")
        .bind(&refused_name)
        .fetch_one(pool)
        .await?;
    assert_eq!(refused_rows, 0, "a refused reference leaves no native row");
    let journal: String = sqlx::query_scalar(
        "SELECT status FROM sync_webhook_event \
         WHERE source_id=$1 AND request_id='reference-outside-domain'",
    )
    .bind(source)
    .fetch_one(pool)
    .await?;
    assert_eq!(journal, "failed");

    let retained: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM tenancy_tenant WHERE id=$1)")
            .bind(other_tenant)
            .fetch_one(pool)
            .await?;
    assert!(retained);
    let other_binding: Option<Uuid> = sqlx::query_scalar(
        "SELECT local_id FROM sync_inventory_binding \
         WHERE domain_id=$1 AND source_entity=$2 AND external_id='901' AND target_entity=$3",
    )
    .bind(other_source)
    .bind(InventoryEntity::Tenant.source_key())
    .bind(InventoryEntity::Tenant.target_key())
    .fetch_optional(pool)
    .await?;
    assert_eq!(other_binding, Some(other_tenant));

    let accepted_name = format!("tenant-inside-domain-{suffix}");
    app.inbound_mock.put_site(8131, &accepted_name).await;
    point_mock_site_at_tenant(&app, 8131, 900).await?;
    let payload = webhook_payload(
        "created",
        "dcim.site",
        Some("8131".into()),
        "reference-inside-domain",
        Some(&accepted_name),
    );
    let (status, body) = send_signed_webhook(&app.router, source, &payload, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "applied");
    let site: Uuid = sqlx::query_scalar("SELECT id FROM dcim_site WHERE name=$1")
        .bind(&accepted_name)
        .fetch_one(pool)
        .await?;
    let site_tenant: Option<Uuid> =
        sqlx::query_scalar("SELECT tenant_id FROM dcim_site WHERE id=$1")
            .bind(site)
            .fetch_one(pool)
            .await?;
    assert_eq!(site_tenant, Some(own_tenant));
    assert_eq!(site_binding_count(pool, source).await?, 1);
    let bound: Uuid = sqlx::query_scalar(
        "SELECT local_id FROM sync_inventory_binding \
         WHERE domain_id=$1 AND source_entity='dcim.sites' AND external_id='8131' \
           AND target_entity='piping.inventory.site'",
    )
    .bind(source)
    .fetch_one(pool)
    .await?;
    assert_eq!(bound, site);
    Ok(())
}

#[tokio::test]
#[ignore] // Requires isolated PostgreSQL and Redis.
async fn webhook_equal_remote_ids_are_provider_qualified_and_delete_only_their_binding()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = Uuid::now_v7().to_string();
    let first = create_provider_with_secret(&app, &secret).await?;
    let second = create_provider_with_secret(&app, &secret).await?;
    let mut ids = Vec::new();
    for (provider, prefix) in [(first, "first"), (second, "second")] {
        let name = format!("{prefix}-{}", unique_suffix());
        app.inbound_mock.put_site(8100, &name).await;
        let payload = webhook_payload(
            "created",
            "dcim.site",
            Some("8100".to_string()),
            "same-remote-id",
            Some(&name),
        );
        let (status, body) = send_signed_webhook(&app.router, provider, &payload, &secret).await?;
        assert_eq!(status, axum::http::StatusCode::ACCEPTED);
        assert_eq!(body["status"], "applied");
        let id: Uuid = sqlx::query_scalar("SELECT local_id FROM sync_inventory_binding WHERE domain_id=$1 AND source_entity='dcim.sites' AND external_id='8100' AND target_entity='piping.inventory.site'")
            .bind(provider).fetch_one(&app.state.db_pool).await?;
        ids.push(id);
    }
    assert_ne!(ids[0], ids[1]);
    let payload = webhook_payload(
        "deleted",
        "dcim.site",
        Some("8100".to_string()),
        "delete-first-binding",
        None,
    );
    let (status, body) = send_signed_webhook(&app.router, first, &payload, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "applied");
    assert_eq!(site_binding_count(&app.state.db_pool, first).await?, 0);
    assert_eq!(site_binding_count(&app.state.db_pool, second).await?, 1);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_site WHERE id=ANY($1)")
        .bind(&ids)
        .fetch_one(&app.state.db_pool)
        .await?;
    assert_eq!(count, 1);
    let retained: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM dcim_site WHERE id=$1)")
        .bind(ids[1])
        .fetch_one(&app.state.db_pool)
        .await?;
    assert!(retained);
    Ok(())
}

#[tokio::test]
#[ignore] // Requires isolated PostgreSQL and Redis.
async fn guarded_webhook_delete_rolls_back_row_and_binding_together()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = Uuid::now_v7().to_string();
    let provider = create_provider_with_secret(&app, &secret).await?;
    let name = format!("protected-site-{}", unique_suffix());
    // A binding without a synchronized baseline would hold the delete before
    // reaching the native dependency check.
    app.inbound_mock.put_site(8101, &name).await;
    let created = webhook_payload(
        "created",
        "dcim.site",
        Some("8101".into()),
        "protected-create",
        Some(&name),
    );
    let (status, body) = send_signed_webhook(&app.router, provider, &created, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert_eq!(body["status"], "applied");
    let site: Uuid = sqlx::query_scalar(
        "SELECT local_id FROM sync_inventory_binding
         WHERE domain_id=$1 AND source_entity='dcim.sites' AND external_id='8101'
           AND target_entity='piping.inventory.site'",
    )
    .bind(provider)
    .fetch_one(&app.state.db_pool)
    .await?;
    let locations = "/api/v1/inventory/locations";
    let child = json!({ "name": format!("location-{}", unique_suffix()), "site_id": site });
    let (status, bytes) = request(
        &app.router,
        "POST",
        locations,
        Some(&child.to_string()),
        Some(&app.cookie),
    )
    .await?;
    assert_eq!(status, axum::http::StatusCode::CREATED);
    let location: Uuid =
        serde_json::from_value(serde_json::from_slice::<Value>(&bytes)?["id"].clone())?;
    let protected = || async {
        sqlx::query_as::<_, (Uuid, i64, String)>(
            "SELECT b.local_id, count(f.source_field),
                    md5(jsonb_agg(to_jsonb(f) ORDER BY f.source_field)::text)
             FROM sync_inventory_binding b
             JOIN dcim_site s ON s.id=b.local_id
             JOIN dcim_location l ON l.site_id=s.id AND l.id=$3
             JOIN sync_live_field f ON (f.domain_id,f.source_entity,f.local_id) =
                                       (b.domain_id,b.source_entity,b.local_id)
             WHERE b.domain_id=$1 AND b.local_id=$2 AND b.source_entity='dcim.sites'
               AND b.external_id='8101' AND b.target_entity='piping.inventory.site'
             GROUP BY b.local_id",
        )
        .bind(provider)
        .bind(site)
        .bind(location)
        .fetch_one(&app.state.db_pool)
        .await
    };
    let before = protected().await?;
    assert_eq!(before.0, site);
    assert!(before.1 > 0);
    let payload = webhook_payload(
        "deleted",
        "dcim.site",
        Some("8101".to_string()),
        "protected-delete",
        None,
    );
    let (status, rejection) = send_signed_webhook(&app.router, provider, &payload, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    assert_eq!(rejection["reason_code"], "DELETE_BLOCKED");
    assert_eq!(protected().await?, before);
    let (status, _) = request(
        &app.router,
        "DELETE",
        &format!("{locations}/{location}"),
        None,
        Some(&app.cookie),
    )
    .await?;
    assert_eq!(status, axum::http::StatusCode::NO_CONTENT);
    Ok(())
}

#[tokio::test]
#[ignore] // Requires isolated PostgreSQL and Redis.
async fn provider_lease_contention_does_not_poison_webhook_deduplication()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = Uuid::now_v7().to_string();
    let provider = create_provider_with_secret(&app, &secret).await?;
    let owner = hold_provider_lease(&app, provider).await?;
    let name = format!("lease-site-{}", unique_suffix());
    app.inbound_mock.put_site(8102, &name).await;
    let payload = webhook_payload(
        "created",
        "dcim.site",
        Some("8102".to_string()),
        "held-provider-lease",
        Some(&name),
    );
    let before = inventory_site_count(&app.state.db_pool).await?;
    let (status, _) = send_signed_webhook(&app.router, provider, &payload, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    assert_eq!(inventory_site_count(&app.state.db_pool).await?, before);
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM sync_webhook_event WHERE source_id=$1 AND request_id='held-provider-lease'")
        .bind(provider).fetch_one(&app.state.db_pool).await?;
    assert_eq!(
        receipts, 0,
        "contention must not persist a failed/deduplicating receipt"
    );
    release_provider_lease(&app, provider, &owner).await?;
    let (status, body) = send_signed_webhook(&app.router, provider, &payload, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert_eq!(body["status"], "applied");
    assert_eq!(site_binding_count(&app.state.db_pool, provider).await?, 1);
    Ok(())
}

#[tokio::test]
#[ignore] // Requires isolated PostgreSQL and Redis.
async fn accepted_webhook_receipt_without_application_is_retryable()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use piping_backend::contexts::sync::infrastructure::persistence::repositories::repository::WebhookEventRepository;

    let app = build_authed_app().await?;
    let secret = Uuid::now_v7().to_string();
    let provider = create_provider_with_secret(&app, &secret).await?;
    let name = format!("accepted-recovery-{}", unique_suffix());
    app.inbound_mock.put_site(8113, &name).await;
    let payload = webhook_payload(
        "created",
        "dcim.site",
        Some("8113".to_string()),
        "accepted-but-not-applied",
        Some(&name),
    );
    let bytes = serde_json::to_vec(&payload)?;
    let event = app
        .state
        .services
        .webhook_service
        .normalize_payload(provider, &bytes)?;
    app.state
        .repositories
        .sync_webhook_events
        .create(&event)
        .await?;
    let before = inventory_site_count(&app.state.db_pool).await?;
    let (status, body) = send_signed_webhook(&app.router, provider, &payload, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert_eq!(body["status"], "applied");
    assert_eq!(inventory_site_count(&app.state.db_pool).await?, before + 1);
    assert_eq!(site_binding_count(&app.state.db_pool, provider).await?, 1);
    let receipt: Uuid = sqlx::query_scalar("SELECT id FROM sync_webhook_event WHERE source_id=$1 AND request_id='accepted-but-not-applied' AND status='applied'")
        .bind(provider).fetch_one(&app.state.db_pool).await?;
    assert_eq!(receipt, event.id);
    Ok(())
}

#[tokio::test]
#[ignore] // Requires isolated PostgreSQL and Redis.
async fn webhook_lost_lease_after_journaling_is_applied_on_redelivery()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = Uuid::now_v7().to_string();
    let provider = create_provider_with_secret(&app, &secret).await?;
    let name = format!("lease-recovery-{}", unique_suffix());
    app.inbound_mock.put_site(8112, &name).await;
    let payload = webhook_payload(
        "created",
        "dcim.site",
        Some("8112".to_string()),
        "lost-lease-after-journal",
        Some(&name),
    );
    let before = inventory_site_count(&app.state.db_pool).await?;

    // Block the inventory transaction, not the earlier durable journal insert.
    let mut connection = sqlx::PgConnection::connect(&common::database_url()).await?;
    let mut blocker = connection.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(provider.to_string())
        .execute(&mut *blocker)
        .await?;
    let successor = Uuid::now_v7().to_string();
    let interrupt_after_receipt = async {
        let receipt = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut ticks = tokio::time::interval(std::time::Duration::from_millis(10));
            loop {
                ticks.tick().await;
                let receipt: Option<Uuid> = sqlx::query_scalar(
                    "SELECT id FROM sync_webhook_event WHERE source_id=$1 AND request_id='lost-lease-after-journal' AND status='accepted'",
                )
                .bind(provider)
                .fetch_optional(&app.state.db_pool)
                .await?;
                if let Some(receipt) = receipt {
                    break Ok::<Uuid, sqlx::Error>(receipt);
                }
            }
        })
        .await??;
        let mut redis = app.state.redis.clone();
        let replaced: String = redis::cmd("SET")
            .arg(format!("sync:provider:{provider}"))
            .arg(&successor)
            .arg("EX")
            .arg(120)
            .query_async(&mut redis)
            .await?;
        assert_eq!(replaced, "OK");
        blocker.commit().await?;
        Ok::<Uuid, Box<dyn std::error::Error + Send + Sync>>(receipt)
    };
    let (response, receipt) = tokio::join!(
        send_signed_webhook(&app.router, provider, &payload, &secret),
        interrupt_after_receipt,
    );
    let receipt = receipt?;
    assert_eq!(response?.0, axum::http::StatusCode::CONFLICT);
    assert_eq!(inventory_site_count(&app.state.db_pool).await?, before);
    assert_eq!(site_binding_count(&app.state.db_pool, provider).await?, 0);
    release_provider_lease(&app, provider, &successor).await?;

    // A receipt with another body must never authorize a retry of this delivery.
    let mut different_payload = payload.clone();
    different_payload["data"]["name"] = json!("must-not-replace-original-delivery");
    let (status, _) =
        send_signed_webhook(&app.router, provider, &different_payload, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    assert_eq!(site_binding_count(&app.state.db_pool, provider).await?, 0);

    let (status, body) = send_signed_webhook(&app.router, provider, &payload, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert_eq!(body["status"], "applied");
    assert_eq!(inventory_site_count(&app.state.db_pool).await?, before + 1);
    assert_eq!(site_binding_count(&app.state.db_pool, provider).await?, 1);
    let row = sqlx::query(
        "SELECT id,status,last_error FROM sync_webhook_event WHERE source_id=$1 AND request_id='lost-lease-after-journal'",
    )
    .bind(provider)
    .fetch_one(&app.state.db_pool)
    .await?;
    assert_eq!(row.try_get::<Uuid, _>("id")?, receipt);
    assert_eq!(row.try_get::<String, _>("status")?, "applied");
    assert_eq!(row.try_get::<Option<String>, _>("last_error")?, None);
    let (status, body) = send_signed_webhook(&app.router, provider, &payload, &secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert_eq!(body["status"], "deduplicated");
    assert_eq!(inventory_site_count(&app.state.db_pool).await?, before + 1);
    Ok(())
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_netbox_source_flow -- --ignored
async fn delete_event_for_absent_local_entity_is_idempotent_ignored()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = "netbox-secret";
    let provider_id = create_provider_with_secret(&app, secret).await?;

    let payload = webhook_payload(
        "deleted",
        "dcim.site",
        Some("8106".to_string()),
        "request-flow-5",
        None,
    );
    let (status, body) = send_signed_webhook(&app.router, provider_id, &payload, secret).await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    assert_eq!(body.get("status").and_then(Value::as_str), Some("ignored"));
    Ok(())
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_netbox_source_flow -- --ignored
async fn failed_apply_marks_journal_runtime_and_writes_failed_audit_event()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let secret = "netbox-secret";
    let provider_id = create_provider_with_secret(&app, secret).await?;
    let conflict_name = format!("site-conflict-{}", unique_suffix());
    let _ = create_site(&app.router, &app.cookie, &conflict_name).await?;
    app.inbound_mock.put_site(8107, &conflict_name).await;

    let payload = webhook_payload(
        "created",
        "dcim.site",
        Some("8107".to_string()),
        "request-flow-6",
        Some(&conflict_name),
    );
    let (status, body) = send_signed_webhook(&app.router, provider_id, &payload, secret).await?;
    // The live planner reports target natural-key collisions as validation findings.
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(
        body.get("code").and_then(Value::as_str),
        Some("VALIDATION_ERROR"),
        "expected canonical error payload, got {body}"
    );

    let row = sqlx::query(
        r#"
        SELECT status, last_error
        FROM sync_webhook_event
        WHERE source_id = $1 AND request_id = 'request-flow-6'
        ORDER BY received_at DESC
        LIMIT 1
        "#,
    )
    .bind(provider_id)
    .fetch_one(&app.state.db_pool)
    .await
    .expect("failed webhook event row");
    let webhook_status: String = row.try_get("status").expect("status");
    let last_error: Option<String> = row.try_get("last_error").expect("last_error");
    assert_eq!(webhook_status, "failed");
    assert!(
        last_error.is_some(),
        "expected failure details in webhook row"
    );

    let row = sqlx::query(
        r#"
        SELECT last_error_code
        FROM sync_source_runtime
        WHERE source_id = $1
        "#,
    )
    .bind(provider_id)
    .fetch_one(&app.state.db_pool)
    .await
    .expect("source runtime row");
    let runtime_error_code: Option<String> =
        row.try_get("last_error_code").expect("last_error_code");
    assert_eq!(runtime_error_code.as_deref(), Some("webhook_apply_failed"));

    let row = sqlx::query(
        r#"
        SELECT COUNT(*) AS count
        FROM audit_event
        WHERE target_id = $1
          AND event_type = 'sync.webhook.inbound.failed'
        "#,
    )
    .bind(provider_id)
    .fetch_one(&app.state.db_pool)
    .await
    .expect("failed audit count");
    let failed_audit_count: i64 = row.try_get("count").expect("count");
    assert_eq!(failed_audit_count, 1);
    Ok(())
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_netbox_source_flow -- --ignored
async fn bidirectional_site_update_enqueues_outbound_event()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let site_id = create_site(
        &app.router,
        &app.cookie,
        &format!("site-{}", unique_suffix()),
    )
    .await?;
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        "http://127.0.0.1:8000",
        "bidirectional",
        "netbox-secret",
    )
    .await?;
    isolate_provider(&app.state.db_pool, provider_id).await?;

    seed_site_binding(&app.state.db_pool, provider_id, "8111", site_id, None).await?;

    let (status, _) = request(
        &app.router,
        "PUT",
        &format!("/api/v1/inventory/sites/{site_id}"),
        Some(
            &json!({
                "name": format!("site-updated-{}", unique_suffix()),
                "status": "active"
            })
            .to_string(),
        ),
        Some(&app.cookie),
    )
    .await
    .expect("update site");
    assert_eq!(status, axum::http::StatusCode::OK);

    let pending = outbox_count(&app.state.db_pool, provider_id, "update", "pending").await?;
    assert_eq!(pending, 1);
    Ok(())
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_netbox_source_flow -- --ignored
async fn pull_only_mode_does_not_enqueue_outbound_events()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let site_id = create_site(
        &app.router,
        &app.cookie,
        &format!("site-{}", unique_suffix()),
    )
    .await?;
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        "http://127.0.0.1:8000",
        "pull_only",
        "netbox-secret",
    )
    .await?;
    isolate_provider(&app.state.db_pool, provider_id).await?;

    let (status, _) = request(
        &app.router,
        "PUT",
        &format!("/api/v1/inventory/sites/{site_id}"),
        Some(
            &json!({
                "name": format!("site-updated-{}", unique_suffix()),
                "status": "active"
            })
            .to_string(),
        ),
        Some(&app.cookie),
    )
    .await
    .expect("update site");
    assert_eq!(status, axum::http::StatusCode::OK);

    let total = outbox_count_any_status(&app.state.db_pool, provider_id).await?;
    assert_eq!(total, 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn source_preset_does_not_export_an_unbound_native_site()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &netbox.base_url,
        "bidirectional",
        "netbox-secret",
    )
    .await?;
    isolate_provider(&app.state.db_pool, provider_id).await?;
    seed_bidirectional_site_mapping(&app, provider_id).await?;

    let site_id = create_site(
        &app.router,
        &app.cookie,
        &format!("site-{}", unique_suffix()),
    )
    .await?;
    let requests = netbox.state.request_count.load(Ordering::SeqCst);
    dispatch_captured(&app, 10).await?;
    let processed = process_outbox(&app, 10).await?;
    assert!(processed >= 1);
    assert_eq!(netbox.state.request_count.load(Ordering::SeqCst), requests);
    let status = latest_outbox_status(&app.state.db_pool, provider_id, "create").await?;
    assert_eq!(status.as_deref(), Some("dead_letter"));
    assert_eq!(
        site_binding_count(&app.state.db_pool, provider_id).await?,
        0
    );
    let (status, _) = request(
        &app.router,
        "GET",
        &format!("/api/v1/inventory/sites/{site_id}"),
        None,
        Some(&app.cookie),
    )
    .await?;
    assert_eq!(
        status,
        axum::http::StatusCode::OK,
        "denying delivery must not undo the native create"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn revoked_source_principal_dead_letters_outbound_without_a_remote_write()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider = create_provider(
        &app.router,
        &app.cookie,
        &netbox.base_url,
        "bidirectional",
        &Uuid::now_v7().to_string(),
    )
    .await?;
    isolate_provider(&app.state.db_pool, provider).await?;
    let name = format!("outbound-revoked-{}", unique_suffix());
    let site = create_site(&app.router, &app.cookie, &name).await?;
    queue_site_event(
        &app,
        provider,
        "create",
        site,
        json!({ "name": name, "slug": name, "status": "active" }),
    )
    .await?;
    let pool = &app.state.db_pool;
    assert_eq!(
        sqlx::query(
            "UPDATE service_principal sp SET status='revoked', revoked_at=now() \
             FROM sync_provider p WHERE p.id=$1 AND p.service_principal_id=sp.id",
        )
        .bind(provider)
        .execute(pool)
        .await?
        .rows_affected(),
        1
    );

    assert!(process_outbox(&app, 10).await? >= 1);
    assert_eq!(netbox.state.post_count.load(Ordering::SeqCst), 0);
    assert_eq!(site_binding_count(pool, provider).await?, 0);
    assert_eq!(
        latest_outbox_status(pool, provider, "create")
            .await?
            .as_deref(),
        Some("dead_letter")
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_sends_the_mapped_local_row_under_the_observed_validator()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider_id = update_flow_provider(&app, &netbox).await?;
    let original_name = format!("site-synced-{}", unique_suffix());
    let site_id = synchronized_remote_site(&app, &netbox, provider_id, 1, &original_name).await?;
    assert_eq!(
        netbox.version(1).await,
        1,
        "the acknowledged baseline was observed at version 1"
    );

    let updated_name = format!("site-updated-{}", unique_suffix());
    let (status, _) = request(
        &app.router,
        "PUT",
        &format!("/api/v1/inventory/sites/{site_id}"),
        Some(&json!({"name": updated_name, "slug": original_name, "status": "active"}).to_string()),
        Some(&app.cookie),
    )
    .await
    .expect("update site");
    assert_eq!(status, axum::http::StatusCode::OK);
    dispatch_captured(&app, 10).await?;
    assert!(
        outbox_count(&app.state.db_pool, provider_id, "update", "pending").await? >= 1,
        "the ordinary edit must capture an outbound update"
    );
    let _ = process_outbox(&app, 10).await?;

    let patch = netbox
        .last_patch()
        .await
        .ok_or("the guarded update must reach the remote")?;
    assert_eq!(patch.id, 1);
    assert_eq!(
        patch.if_match.as_deref(),
        Some(site_validator(1).as_bytes()),
        "If-Match must carry the observed validator byte for byte"
    );
    assert_eq!(patch.body, json!({"name": updated_name}));
    assert_eq!(
        remote_name(&netbox, 1).await.as_deref(),
        Some(updated_name.as_str()),
        "the conditional write must change the remote value"
    );

    let update_state = outbox_retry_state(&app.state.db_pool, provider_id, "update").await?;
    assert_eq!(
        update_state.status.as_deref(),
        Some("succeeded"),
        "{update_state:?}"
    );
    assert_eq!(
        outbox_count(&app.state.db_pool, provider_id, "update", "succeeded").await?,
        1,
        "the confirmed write completes the outbox exactly once"
    );

    let domain = provider_domain(&app.state.db_pool, provider_id).await?;
    let (local_generation, acknowledged_generation) =
        live_generations(&app.state.db_pool, domain, site_id).await?;
    assert!(
        local_generation > 0,
        "the captured edit must advance the local generation"
    );
    assert_eq!(
        acknowledged_generation, local_generation,
        "the confirmed write acknowledges the generation it sent"
    );
    Ok(())
}

const SITE_DISJOINT_DESCRIPTION_BEFORE: &str = "Synchronized description";
const SITE_DISJOINT_DESCRIPTION_INBOUND: &str = "Description from NetBox";
const SITE_DISJOINT_COMMENTS: &str = "Comments not changed by either writer";
const SITE_DISJOINT_REQUEST: &str = "site-disjoint-description-update";

struct DisjointSite {
    provider: Uuid,
    domain: Uuid,
    local: Uuid,
    original_name: String,
    native_name: String,
}

impl DisjointSite {
    async fn edit(
        app: &AuthedApp,
        netbox: &MockNetboxHandle,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let provider = update_flow_provider(app, netbox).await?;
        let original_name = format!("site-synced-{}", unique_suffix());
        let mut remote = site_record(1, &original_name);
        remote["description"] = json!(SITE_DISJOINT_DESCRIPTION_BEFORE);
        remote["comments"] = json!(SITE_DISJOINT_COMMENTS);
        let local = synchronized_remote_record(app, netbox, provider, remote.clone()).await?;
        let native_name = format!("site-native-{}", unique_suffix());
        let (status, body) = request(
            &app.router,
            "PUT",
            &format!("/api/v1/inventory/sites/{local}"),
            Some(
                &json!({
                    "name": native_name, "slug": original_name, "status": "active",
                    "description": SITE_DISJOINT_DESCRIPTION_BEFORE, "comments": SITE_DISJOINT_COMMENTS
                })
                .to_string(),
            ),
            Some(&app.cookie),
        )
        .await?;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&body)
        );
        remote["description"] = json!(SITE_DISJOINT_DESCRIPTION_INBOUND);
        netbox.put_site_record(1, remote).await;
        Ok(Self {
            provider,
            domain: provider_domain(&app.state.db_pool, provider).await?,
            local,
            original_name,
            native_name,
        })
    }

    async fn callback(
        &self,
        app: &AuthedApp,
    ) -> Result<(axum::http::StatusCode, Value), Box<dyn std::error::Error + Send + Sync>> {
        let mut payload = webhook_payload(
            "updated",
            "dcim.site",
            Some("1".into()),
            SITE_DISJOINT_REQUEST,
            Some(&self.original_name),
        );
        payload["data"]["description"] = json!(SITE_DISJOINT_DESCRIPTION_INBOUND);
        send_signed_webhook(
            &app.router,
            self.provider,
            &payload,
            UPDATE_FLOW_WEBHOOK_SECRET,
        )
        .await
    }

    async fn apply_callback(
        &self,
        app: &AuthedApp,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let (status, body) = self.callback(app).await?;
        assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["status"], "applied");
        Ok(())
    }

    async fn assert_local(
        &self,
        pool: &sqlx::PgPool,
        description: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let (name, slug, actual_description, comments): (String, String, String, String) =
            sqlx::query_as("SELECT name, slug, description, comments FROM dcim_site WHERE id=$1")
                .bind(self.local)
                .fetch_one(pool)
                .await?;
        assert_eq!(name, self.native_name);
        assert_eq!(slug, self.original_name);
        assert_eq!(actual_description, description);
        assert_eq!(comments, SITE_DISJOINT_COMMENTS);
        Ok(())
    }

    async fn assert_baselines(
        &self,
        pool: &sqlx::PgPool,
        name: &str,
        description: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let fields: Vec<(String, Value, Value)> = sqlx::query_as(
            "SELECT source_field,local_value,remote_value FROM sync_live_field
             WHERE domain_id=$1 AND source_entity='dcim.sites' AND local_id=$2
               AND local_present AND remote_present
               AND source_field IN ('name','description','comments')
             ORDER BY source_field",
        )
        .bind(self.domain)
        .bind(self.local)
        .fetch_all(pool)
        .await?;
        assert_eq!(
            fields,
            [
                ("comments", SITE_DISJOINT_COMMENTS),
                ("description", description),
                ("name", name),
            ]
            .map(|(field, value)| (field.to_string(), json!(value), json!(value)))
        );
        Ok(())
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_site_disjoint_webhook_first_sends_name_once()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let site = DisjointSite::edit(&app, &netbox).await?;
    let pool = &app.state.db_pool;
    let baseline = live_generations(pool, site.domain, site.local).await?;
    assert_eq!(baseline.0, baseline.1);
    site.assert_baselines(pool, &site.original_name, SITE_DISJOINT_DESCRIPTION_BEFORE)
        .await?;

    site.apply_callback(&app).await?;
    site.assert_local(pool, SITE_DISJOINT_DESCRIPTION_INBOUND)
        .await?;
    site.assert_baselines(pool, &site.original_name, SITE_DISJOINT_DESCRIPTION_INBOUND)
        .await?;
    assert_eq!(
        remote_name(&netbox, 1).await.as_deref(),
        Some(site.original_name.as_str())
    );
    assert_eq!(
        outbox_count(pool, site.provider, "update", "pending").await?,
        1
    );

    // The callback's signal can wake the worker before the native capture has
    // a generation. It cannot dispatch or acknowledge that edit yet.
    assert_eq!(process_outbox(&app, 1).await?, 1);
    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 0);
    assert!(site_update_attempt(pool, site.provider).await?.is_none());
    assert_eq!(
        live_generations(pool, site.domain, site.local).await?,
        baseline
    );

    dispatch_captured(&app, 10).await?;
    force_next_attempt_now(pool, site.provider, "update").await?;
    let (generation, acknowledged) = live_generations(pool, site.domain, site.local).await?;
    assert_eq!((generation, acknowledged), (baseline.0 + 1, baseline.1));
    assert_eq!(outbox_count_any_status(pool, site.provider).await?, 2);

    // The latest validator was not available to the already committed callback.
    let validator = site_validator(netbox.bump_version(1).await);
    assert_eq!(process_outbox(&app, 1).await?, 1);
    let patch = netbox
        .last_patch()
        .await
        .ok_or("missing conditional PATCH")?;
    assert_eq!(patch.id, 1);
    assert_eq!(patch.if_match.as_deref(), Some(validator.as_bytes()));
    assert_eq!(patch.body, json!({"name": site.native_name}));
    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        live_generations(pool, site.domain, site.local).await?,
        (generation, generation)
    );
    site.assert_baselines(pool, &site.native_name, SITE_DISJOINT_DESCRIPTION_INBOUND)
        .await?;
    let remote = netbox.site(1).await.ok_or("remote site missing")?;
    assert_eq!(remote["name"], site.native_name);
    assert_eq!(remote["description"], SITE_DISJOINT_DESCRIPTION_INBOUND);
    assert_eq!(remote["comments"], SITE_DISJOINT_COMMENTS);

    assert_eq!(process_outbox(&app, 1).await?, 1);
    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 1);
    assert!(netbox.last_patch().await.is_none());
    let outcomes: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT payload->'site_update_attempt'->>'outcome' FROM sync_outbound_event
         WHERE source_id=$1 AND status='succeeded' ORDER BY 1 NULLS LAST",
    )
    .bind(site.provider)
    .fetch_all(pool)
    .await?;
    assert_eq!(outcomes, [Some("confirmed".into()), None]);
    assert_eq!(
        live_generations(pool, site.domain, site.local).await?,
        (generation, generation)
    );
    assert!(
        live_conflict_reason(pool, site.domain, site.local)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_site_disjoint_worker_first_holds_the_late_webhook()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let site = DisjointSite::edit(&app, &netbox).await?;
    let pool = &app.state.db_pool;
    dispatch_captured(&app, 10).await?;
    let generations = live_generations(pool, site.domain, site.local).await?;
    assert!(generations.0 > generations.1);
    assert_eq!(process_outbox(&app, 1).await?, 1);
    assert_eq!(
        outbox_count(pool, site.provider, "update", "dead_letter").await?,
        1
    );
    assert_eq!(
        live_conflict_reason(pool, site.domain, site.local)
            .await?
            .as_deref(),
        Some("manual_conflict"),
    );

    let (status, body) = site.callback(&app).await?;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{body}");
    let journal: String = sqlx::query_scalar(
        "SELECT status FROM sync_webhook_event WHERE source_id=$1 AND request_id=$2",
    )
    .bind(site.provider)
    .bind(SITE_DISJOINT_REQUEST)
    .fetch_one(pool)
    .await?;
    assert_eq!(journal, "failed");
    site.assert_local(pool, SITE_DISJOINT_DESCRIPTION_BEFORE)
        .await?;
    site.assert_baselines(pool, &site.original_name, SITE_DISJOINT_DESCRIPTION_BEFORE)
        .await?;
    assert_eq!(
        live_generations(pool, site.domain, site.local).await?,
        generations
    );
    assert_eq!(outbox_count_any_status(pool, site.provider).await?, 1);
    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 0);
    assert!(site_update_attempt(pool, site.provider).await?.is_none());
    let remote = netbox.site(1).await.ok_or("remote site missing")?;
    assert_eq!(remote["name"], site.original_name);
    assert_eq!(remote["description"], SITE_DISJOINT_DESCRIPTION_INBOUND);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_site_disjoint_post_get_drift_returns_412_without_retry()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let newer = "A second NetBox edit after the worker's GET";
    let site = prepare_disjoint_site_patch(&app, &netbox).await?;
    *netbox.state.description_before_patch.lock().await = Some(newer.into());
    assert_unconfirmed_disjoint_site_patch(&app, &netbox, &site, "manual_conflict", "not_applied")
        .await?;
    let remote = netbox.site(1).await.ok_or("remote site missing")?;
    assert_eq!(remote["name"], site.original_name);
    assert_eq!(remote["description"], newer);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_site_disjoint_missing_unsent_field_never_confirms()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let site = prepare_disjoint_site_patch(&app, &netbox).await?;
    netbox
        .state
        .partial_patch_response_remaining
        .store(1, Ordering::SeqCst);
    assert_unconfirmed_disjoint_site_patch(&app, &netbox, &site, "observation_missing", "possible")
        .await?;
    let remote = netbox.site(1).await.ok_or("remote site missing")?;
    assert_eq!(remote["name"], site.native_name);
    assert_eq!(remote["description"], SITE_DISJOINT_DESCRIPTION_INBOUND);
    assert_eq!(remote["comments"], SITE_DISJOINT_COMMENTS);
    Ok(())
}

async fn prepare_disjoint_site_patch(
    app: &AuthedApp,
    netbox: &MockNetboxHandle,
) -> Result<DisjointSite, Box<dyn std::error::Error + Send + Sync>> {
    let site = DisjointSite::edit(app, netbox).await?;
    dispatch_captured(app, 10).await?;
    site.apply_callback(app).await?;
    Ok(site)
}

async fn assert_unconfirmed_disjoint_site_patch(
    app: &AuthedApp,
    netbox: &MockNetboxHandle,
    site: &DisjointSite,
    reason: &str,
    marker: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let pool = &app.state.db_pool;
    let generations = live_generations(pool, site.domain, site.local).await?;
    let validator = site_validator(netbox.version(1).await);
    assert!(generations.0 > generations.1);
    assert_eq!(
        outbox_count(pool, site.provider, "update", "pending").await?,
        2
    );
    assert_eq!(process_outbox(app, 10).await?, 2);
    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 1);
    let patch = netbox
        .last_patch()
        .await
        .ok_or("missing conditional PATCH")?;
    assert_eq!(patch.if_match.as_deref(), Some(validator.as_bytes()));
    assert_eq!(patch.body, json!({"name": site.native_name}));
    let outcomes: Vec<String> = sqlx::query_scalar(
        "SELECT payload->'site_update_attempt'->>'outcome' FROM sync_outbound_event
         WHERE source_id=$1 AND payload ? 'site_update_attempt'",
    )
    .bind(site.provider)
    .fetch_all(pool)
    .await?;
    assert_eq!(outcomes, [marker]);
    assert_eq!(
        outbox_count(pool, site.provider, "update", "dead_letter").await?,
        2
    );
    assert_eq!(
        live_conflict_reason(pool, site.domain, site.local)
            .await?
            .as_deref(),
        Some(reason)
    );
    assert_eq!(
        live_generations(pool, site.domain, site.local).await?,
        generations
    );
    site.assert_local(pool, SITE_DISJOINT_DESCRIPTION_INBOUND)
        .await?;
    site.assert_baselines(pool, &site.original_name, SITE_DISJOINT_DESCRIPTION_INBOUND)
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_site_noop_refuses_a_prior_possible_attempt()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let site = prepare_disjoint_site_patch(&app, &netbox).await?;
    let pool = &app.state.db_pool;

    cancel_worker_after_site_patch(&app, &netbox, site.domain, 1).await?;
    let [attempt, (_, wakeup)] = site_update_signals(pool, &site).await?;
    assert_eq!(attempt.1["status"], "in_progress");
    let marker = &attempt.1["payload"]["site_update_attempt"];
    assert_eq!(marker["outcome"], "possible");
    assert_eq!(marker["domain_id"], json!(site.domain));
    assert_eq!(marker["local_id"], json!(site.local));
    assert_eq!(marker["external_id"], "1");
    assert_eq!(wakeup["status"], "pending");
    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 1);

    // Recovery claims skip locked rows. Wait for the cancelled transaction to
    // lose its row lock rather than racing its asynchronous rollback.
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM sync_outbound_event WHERE id=$1 FOR UPDATE")
            .bind(attempt.0)
            .fetch_one(pool),
    )
    .await??;
    assert_eq!(process_outbox(&app, 1).await?, 1);

    // NetBox independently converges on the local name. Its callback supplies a
    // full baseline, but it does not prove that the cancelled PATCH applied.
    let (generation, prior_ack, _) = site_update_progress(pool, &site).await?;
    assert!(generation > prior_ack);
    let mut remote = netbox.site(1).await.ok_or("remote site missing")?;
    remote["name"] = json!(site.native_name);
    netbox.put_site_record(1, remote).await;
    let payload = webhook_payload(
        "updated",
        "dcim.site",
        Some("1".into()),
        "site-noop-independent-convergence",
        Some(&site.native_name),
    );
    let (status, body) = send_signed_webhook(
        &app.router,
        site.provider,
        &payload,
        UPDATE_FLOW_WEBHOOK_SECRET,
    )
    .await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "applied");
    site.assert_baselines(pool, &site.native_name, SITE_DISJOINT_DESCRIPTION_INBOUND)
        .await?;
    let progress = site_update_progress(pool, &site).await?;
    assert_eq!((progress.0, progress.1), (generation, generation));
    assert!(
        live_conflict_reason(pool, site.domain, site.local)
            .await?
            .is_none()
    );
    let [prior, (wakeup_id, wakeup)] = site_update_signals(pool, &site).await?;
    assert_eq!(prior.0, attempt.0);
    assert_eq!(prior.1["status"], "dead_letter");
    assert_eq!(&prior.1["payload"]["site_update_attempt"], marker);
    assert_eq!(wakeup["status"], "pending");

    assert_eq!(process_outbox(&app, 1).await?, 1);
    let [after, (refused_id, refused)] = site_update_signals(pool, &site).await?;
    assert_eq!(
        after, prior,
        "the older terminal record and its marker stay intact"
    );
    assert_eq!(refused_id, wakeup_id);
    assert_eq!(refused["status"], "dead_letter");
    assert!(
        refused["last_error"]
            .as_str()
            .is_some_and(|error| { error.starts_with("SITE_UPDATE_RECONCILIATION_REQUIRED:") })
    );
    assert!(refused["payload"].get("site_update_attempt").is_none());
    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 1);
    assert_eq!(site_update_progress(pool, &site).await?, progress);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_site_noop_cannot_finish_a_reclaimed_signal()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let site = prepare_disjoint_site_patch(&app, &netbox).await?;
    let pool = &app.state.db_pool;
    assert_eq!(process_outbox(&app, 1).await?, 1);
    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 1);
    let progress = site_update_progress(pool, &site).await?;
    assert_eq!(progress.0, progress.1);
    let [confirmed, (wakeup_id, pending)] = site_update_signals(pool, &site).await?;
    assert_eq!(confirmed.1["status"], "succeeded");
    assert_eq!(
        confirmed.1["payload"]["site_update_attempt"]["outcome"],
        "confirmed"
    );
    assert_eq!(pending["status"], "pending");

    // Test the repository boundary directly: HTTP failure cannot masquerade
    // as CAS refusal, and the same row is eligible for the replacement claim.
    let repository = &app.state.repositories.sync_outbound_events;
    let obsolete = repository
        .claim(wakeup_id)
        .await?
        .ok_or("the pending signal must be claimable")?;
    assert!(!obsolete.recovered);
    let replacement = repository
        .claim(wakeup_id)
        .await?
        .ok_or("the worker must be able to reclaim the signal")?;
    assert!(replacement.recovered);
    assert_ne!(obsolete.claim_id, replacement.claim_id);
    assert_eq!(replacement.claim_generation, obsolete.claim_generation + 1);
    let [prior, (reclaimed_id, reclaimed)] = site_update_signals(pool, &site).await?;
    assert_eq!(prior, confirmed);
    assert_eq!(reclaimed_id, wakeup_id);
    assert_eq!(reclaimed["status"], "in_progress");
    assert_eq!(reclaimed["claim_id"], json!(replacement.claim_id));
    assert_eq!(reclaimed["claim_generation"], replacement.claim_generation);
    assert!(reclaimed["payload"].get("site_update_attempt").is_none());

    let mapping = MappingRef::parse(
        replacement.payload["mapping_version"]
            .as_str()
            .ok_or("the signal must pin its mapping")?,
    )?;
    let binding = InventoryBinding {
        identity: InventoryIdentity {
            domain_id: site.domain,
            entity: InventoryEntity::Site,
            external_id: "1".into(),
        },
        local_id: site.local,
    };
    let mut transaction = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(site.domain.to_string())
        .execute(&mut *transaction)
        .await?;
    let old_id = OutboundEvent {
        claim_id: obsolete.claim_id,
        ..replacement.clone()
    };
    let old_generation = OutboundEvent {
        claim_generation: obsolete.claim_generation,
        ..replacement.clone()
    };
    for stale in [&obsolete, &old_id, &old_generation] {
        assert!(
            !repository
                .complete_unchanged_site_update(&mut transaction, stale, &binding, &mapping)
                .await?,
            "no-op settled stale claim {:?} at generation {}",
            stale.claim_id,
            stale.claim_generation
        );
    }
    let mut control = sqlx::Acquire::begin(&mut transaction).await?;
    assert!(
        repository
            .complete_unchanged_site_update(&mut control, &replacement, &binding, &mapping)
            .await?,
        "only the current claim can settle the same signal"
    );
    control.rollback().await?;
    transaction.commit().await?;

    assert_eq!(
        site_update_signals(pool, &site).await?,
        [prior, (reclaimed_id, reclaimed)]
    );
    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 1);
    assert_eq!(site_update_progress(pool, &site).await?, progress);
    Ok(())
}

async fn site_update_signals(
    pool: &sqlx::PgPool,
    site: &DisjointSite,
) -> Result<[(Uuid, Value); 2], Box<dyn std::error::Error + Send + Sync>> {
    let rows: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT e.id, to_jsonb(e) FROM sync_outbound_event e
         WHERE source_id=$1 AND resource_type='dcim.sites' AND operation='update'
           AND payload->>'local_id'=$2 ORDER BY created_at,id",
    )
    .bind(site.provider)
    .bind(site.local.to_string())
    .fetch_all(pool)
    .await?;
    rows.try_into()
        .map_err(|_| "expected exactly two update signals for this binding".into())
}

async fn site_update_progress(
    pool: &sqlx::PgPool,
    site: &DisjointSite,
) -> Result<(i64, i64, i64), Box<dyn std::error::Error + Send + Sync>> {
    Ok(sqlx::query_as(
        "SELECT local_generation,acknowledged_generation,sync_revision FROM sync_live_state
         WHERE domain_id=$1 AND source_entity='dcim.sites' AND local_id=$2",
    )
    .bind(site.domain)
    .bind(site.local)
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_holds_a_generation_with_a_forward_only_local_edit()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider = update_flow_provider(&app, &netbox).await?;
    let original_name = format!("site-synced-{}", unique_suffix());
    let original_address = json!("1 Baseline Street");
    let edited_address = json!("2 Local Street");
    let mut record = site_record(1, &original_name);
    record["physical_address"] = original_address.clone();
    let local = synchronized_remote_record(&app, &netbox, provider, record).await?;
    let pool = &app.state.db_pool;
    let domain = provider_domain(pool, provider).await?;
    let (prior_generation, prior_ack) = live_generations(pool, domain, local).await?;

    let (status, _) = request(
        &app.router,
        "PUT",
        &format!("/api/v1/inventory/sites/{local}"),
        Some(
            &json!({
                "name": format!("site-updated-{}", unique_suffix()),
                "slug": original_name,
                "status": "active",
                "physical_address": edited_address,
            })
            .to_string(),
        ),
        Some(&app.cookie),
    )
    .await?;
    assert_eq!(status, axum::http::StatusCode::OK);
    dispatch_captured(&app, 10).await?;
    process_outbox(&app, 10).await?;

    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 0);
    assert!(site_update_attempt(pool, provider).await?.is_none());
    assert_eq!(
        latest_outbox_status(pool, provider, "update")
            .await?
            .as_deref(),
        Some("dead_letter")
    );
    let (generation, acknowledged) = live_generations(pool, domain, local).await?;
    assert!(generation > prior_generation);
    assert_eq!(acknowledged, prior_ack);
    let (saved_local, saved_remote): (Value, Value) = sqlx::query_as(
        "SELECT local_value, remote_value FROM sync_live_field
         WHERE domain_id=$1 AND source_entity='dcim.sites' AND local_id=$2
           AND source_field='physical_address' AND local_present AND remote_present",
    )
    .bind(domain)
    .bind(local)
    .fetch_one(pool)
    .await?;
    assert_eq!(saved_local, original_address);
    assert_eq!(saved_remote, original_address);
    let (reason, observation): (String, Value) = sqlx::query_as(
        "SELECT reason, observation FROM sync_live_conflict
         WHERE domain_id=$1 AND source_entity='dcim.sites' AND local_id=$2 AND resolved_at IS NULL",
    )
    .bind(domain)
    .bind(local)
    .fetch_one(pool)
    .await?;
    assert_eq!(reason, "direction_unavailable");
    let address = observation
        .as_array()
        .and_then(|fields| {
            fields
                .iter()
                .find(|field| field["field"] == "physical_address")
        })
        .ok_or("missing address observation")?;
    assert_eq!(address["local"], edited_address);
    assert_eq!(address["remote"], original_address);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_keeps_its_claim_locked_during_conditional_patch()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider = update_flow_provider(&app, &netbox).await?;
    let original_name = format!("site-synced-{}", unique_suffix());
    let local = synchronized_remote_site(&app, &netbox, provider, 1, &original_name).await?;
    let (status, _) = request(
        &app.router,
        "PUT",
        &format!("/api/v1/inventory/sites/{local}"),
        Some(
            &json!({"name": format!("site-updated-{}", unique_suffix()), "status": "active"})
                .to_string(),
        ),
        Some(&app.cookie),
    )
    .await?;
    assert_eq!(status, axum::http::StatusCode::OK);
    dispatch_captured(&app, 10).await?;
    let pool = &app.state.db_pool;
    let event: Uuid = sqlx::query_scalar(
        "SELECT id FROM sync_outbound_event WHERE source_id=$1 AND resource_type='dcim.sites'
         AND operation='update' AND status='pending' AND payload->>'local_id'=$2",
    )
    .bind(provider)
    .bind(local.to_string())
    .fetch_one(pool)
    .await?;

    netbox
        .state
        .pause_patch_response
        .store(true, Ordering::SeqCst);
    let mut worker = Box::pin(process_outbox(&app, 10));
    tokio::select! {
        _ = netbox.state.patch_started.notified() => {}
        result = &mut worker => return Err(format!("worker stopped before PATCH: {result:?}").into()),
    }
    let sending_state = outbox_event_state(pool, event).await;
    let competing_claim = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        app.state.repositories.sync_outbound_events.claim(event),
    )
    .await;
    netbox.state.allow_patch_response.notify_one();
    worker.await?;
    assert_eq!(sending_state?.0, "in_progress");
    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 1);
    assert!(
        competing_claim??.is_none(),
        "recovery must skip the dispatching claim without waiting"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_with_a_moved_remote_value_holds_without_writing()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider_id = update_flow_provider(&app, &netbox).await?;
    let original_name = format!("site-synced-{}", unique_suffix());
    let site_id = synchronized_remote_site(&app, &netbox, provider_id, 1, &original_name).await?;

    // An independent writer replaces the record after the baseline was taken.
    let moved_name = format!("remote-moved-{}", unique_suffix());
    netbox.put_site(1, &moved_name).await;

    let (status, _) = request(
        &app.router,
        "PUT",
        &format!("/api/v1/inventory/sites/{site_id}"),
        Some(
            &json!({"name": format!("site-local-{}", unique_suffix()), "status": "active"})
                .to_string(),
        ),
        Some(&app.cookie),
    )
    .await
    .expect("update site");
    assert_eq!(status, axum::http::StatusCode::OK);
    dispatch_captured(&app, 10).await?;
    let _ = process_outbox(&app, 10).await?;

    assert_eq!(
        netbox.state.patch_count.load(Ordering::SeqCst),
        0,
        "a remote that left its acknowledged baseline must never be written"
    );
    assert_eq!(
        remote_name(&netbox, 1).await.as_deref(),
        Some(moved_name.as_str()),
        "the other writer's value must survive"
    );
    let update_state = outbox_retry_state(&app.state.db_pool, provider_id, "update").await?;
    assert_eq!(
        update_state.status.as_deref(),
        Some("dead_letter"),
        "{update_state:?}"
    );
    assert!(update_state.terminal, "a durable hold schedules no retry");
    assert!(
        update_state
            .last_error
            .as_deref()
            .is_some_and(|error| error.starts_with("LIVE_CONFLICT_REQUIRES_RESOLUTION:")),
        "the terminal reason must name the durable hold, got {:?}",
        update_state.last_error
    );
    let domain = provider_domain(&app.state.db_pool, provider_id).await?;
    assert_eq!(
        live_conflict_reason(&app.state.db_pool, domain, site_id)
            .await?
            .as_deref(),
        Some("manual_conflict"),
        "the divergence is recorded for an administrator decision"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_412_holds_without_overwriting_the_newer_value()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider_id = update_flow_provider(&app, &netbox).await?;
    let original_name = format!("site-synced-{}", unique_suffix());
    let site_id = synchronized_remote_site(&app, &netbox, provider_id, 1, &original_name).await?;
    // The record changes between the guard's observation and its write.
    netbox
        .state
        .precondition_failure_remaining
        .store(1, Ordering::SeqCst);

    let (status, _) = request(
        &app.router,
        "PUT",
        &format!("/api/v1/inventory/sites/{site_id}"),
        Some(
            &json!({"name": format!("site-local-{}", unique_suffix()), "status": "active"})
                .to_string(),
        ),
        Some(&app.cookie),
    )
    .await
    .expect("update site");
    assert_eq!(status, axum::http::StatusCode::OK);
    dispatch_captured(&app, 10).await?;
    let _ = process_outbox(&app, 10).await?;

    assert_eq!(
        netbox.state.patch_count.load(Ordering::SeqCst),
        1,
        "the guard sends exactly one conditional request and no repeat"
    );
    assert_eq!(
        remote_name(&netbox, 1).await.as_deref(),
        Some(original_name.as_str()),
        "a rejected precondition must not change the remote value"
    );
    let update_state = outbox_retry_state(&app.state.db_pool, provider_id, "update").await?;
    assert_eq!(
        update_state.status.as_deref(),
        Some("dead_letter"),
        "{update_state:?}"
    );
    assert!(
        update_state.terminal,
        "a 412 is a durable hold, not a retry"
    );
    assert!(
        update_state
            .last_error
            .as_deref()
            .is_some_and(|error| error.starts_with("LIVE_CONFLICT_REQUIRES_RESOLUTION:")),
        "the terminal reason must name the durable hold, got {:?}",
        update_state.last_error
    );
    let domain = provider_domain(&app.state.db_pool, provider_id).await?;
    assert_eq!(
        live_conflict_reason(&app.state.db_pool, domain, site_id)
            .await?
            .as_deref(),
        Some("manual_conflict")
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_never_writes_without_the_domain_lease()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider_id = update_flow_provider(&app, &netbox).await?;
    let original_name = format!("site-synced-{}", unique_suffix());
    let site_id = synchronized_remote_site(&app, &netbox, provider_id, 1, &original_name).await?;
    let updated_name = format!("site-updated-{}", unique_suffix());

    let (status, _) = request(
        &app.router,
        "PUT",
        &format!("/api/v1/inventory/sites/{site_id}"),
        Some(&json!({"name": updated_name, "status": "active"}).to_string()),
        Some(&app.cookie),
    )
    .await
    .expect("update site");
    assert_eq!(status, axum::http::StatusCode::OK);
    dispatch_captured(&app, 10).await?;

    // A foreign owner holds the shared writer lease for this domain.
    let owner = hold_domain_lease(&app, provider_id).await?;
    assert_eq!(
        process_outbox(&app, 10).await?,
        0,
        "no worker runs without the domain lease"
    );
    assert_eq!(
        netbox.state.patch_count.load(Ordering::SeqCst),
        0,
        "an unheld lease must never reach the remote write"
    );
    assert_eq!(
        latest_outbox_status(&app.state.db_pool, provider_id, "update")
            .await?
            .as_deref(),
        Some("pending")
    );
    let attempts: i32 = sqlx::query_scalar(
        "SELECT attempts FROM sync_outbound_event WHERE source_id=$1 AND operation='update'",
    )
    .bind(provider_id)
    .fetch_one(&app.state.db_pool)
    .await?;
    assert_eq!(attempts, 0, "a lease contention is not an attempt");

    release_domain_lease(&app, provider_id, &owner).await?;
    assert!(process_outbox(&app, 10).await? >= 1);
    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        remote_name(&netbox, 1).await.as_deref(),
        Some(updated_name.as_str()),
        "the released lease admits the guarded write"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_without_a_fresh_observation_sends_no_http()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider_id = update_flow_provider(&app, &netbox).await?;
    let original_name = format!("site-synced-{}", unique_suffix());
    let site_id = synchronized_remote_site(&app, &netbox, provider_id, 1, &original_name).await?;

    // A recovered signal cannot prove whether its earlier request landed, and an
    // inbound echo needs no remote write at all.
    let recovered = outbound_update_event(provider_id, site_id, None);
    let recovered_id = recovered.id;
    app.state
        .services
        .outbound_service
        .enqueue(&recovered)
        .await?;
    // The previous claim never completed, so the next claim is recovered.
    sqlx::query("UPDATE sync_outbound_event SET status='in_progress', attempts=1 WHERE id=$1")
        .bind(recovered_id)
        .execute(&app.state.db_pool)
        .await?;
    let echo = outbound_update_event(provider_id, site_id, Some("inbound:test"));
    let echo_id = echo.id;
    app.state.services.outbound_service.enqueue(&echo).await?;
    let _ = process_outbox(&app, 10).await?;

    assert_eq!(
        netbox.state.patch_count.load(Ordering::SeqCst),
        0,
        "neither a recovered nor an echoed update may reach the remote"
    );
    let (status, last_error) = outbox_event_state(&app.state.db_pool, recovered_id).await?;
    assert_eq!(status, "dead_letter");
    assert!(
        last_error
            .as_deref()
            .is_some_and(|error| error.starts_with("FRESH_OBSERVATION_REQUIRED")),
        "a recovered mutation is refused until it is observed again, got {last_error:?}"
    );
    let (status, _) = outbox_event_state(&app.state.db_pool, echo_id).await?;
    assert_eq!(
        status, "succeeded",
        "an inbound echo is completed without a remote request"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_with_a_lost_patch_response_holds_and_never_repeats()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider_id = update_flow_provider(&app, &netbox).await?;
    let original_name = format!("site-synced-{}", unique_suffix());
    let site_id = synchronized_remote_site(&app, &netbox, provider_id, 1, &original_name).await?;
    // NetBox commits the PATCH, but the worker never receives the response.
    netbox
        .state
        .fail_patch_after_commit_remaining
        .store(1, Ordering::SeqCst);

    let updated_name = format!("site-updated-{}", unique_suffix());
    let (status, _) = request(
        &app.router,
        "PUT",
        &format!("/api/v1/inventory/sites/{site_id}"),
        Some(&json!({"name": updated_name, "status": "active"}).to_string()),
        Some(&app.cookie),
    )
    .await
    .expect("update site");
    assert_eq!(status, axum::http::StatusCode::OK);
    dispatch_captured(&app, 10).await?;
    let _ = process_outbox(&app, 10).await?;

    assert_eq!(
        netbox.state.patch_count.load(Ordering::SeqCst),
        1,
        "the ambiguous attempt sends exactly one conditional PATCH"
    );
    let patch = netbox
        .last_patch()
        .await
        .ok_or("the ambiguous attempt must send one PATCH")?;
    assert_eq!(
        patch.if_match.as_deref(),
        Some(site_validator(1).as_bytes()),
        "the ambiguous attempt must still carry the observed validator"
    );
    assert_eq!(
        remote_name(&netbox, 1).await.as_deref(),
        Some(updated_name.as_str()),
        "the committed write is really on the remote, so the outcome is ambiguous"
    );

    let update_state = outbox_retry_state(&app.state.db_pool, provider_id, "update").await?;
    assert_eq!(
        update_state.status.as_deref(),
        Some("dead_letter"),
        "{update_state:?}"
    );
    assert!(
        update_state.terminal,
        "an ambiguous outcome schedules no retry"
    );
    assert!(
        update_state
            .last_error
            .as_deref()
            .is_some_and(|error| error.starts_with("LIVE_CONFLICT_REQUIRES_RESOLUTION:")),
        "the terminal reason must name the durable hold, got {:?}",
        update_state.last_error
    );
    let domain = provider_domain(&app.state.db_pool, provider_id).await?;
    assert_eq!(
        live_conflict_reason(&app.state.db_pool, domain, site_id)
            .await?
            .as_deref(),
        Some("manual_conflict"),
        "the uncertain write is recorded for an administrator decision"
    );
    let (local_generation, acknowledged_generation) =
        live_generations(&app.state.db_pool, domain, site_id).await?;
    assert!(
        local_generation > 0,
        "the captured edit advanced the local generation"
    );
    assert_ne!(
        acknowledged_generation, local_generation,
        "a lost response must not acknowledge the sent generation"
    );

    // Re-processing the persisted state selects no terminal event and writes
    // nothing. A product replay refuses an attempted write outright: the
    // durable attempt marker excludes it, so nothing is re-observed or repeated.
    let _ = process_outbox(&app, 10).await?;
    assert_eq!(
        netbox.state.patch_count.load(Ordering::SeqCst),
        1,
        "a terminal ambiguous outcome is not replayed"
    );
    let requeued = app
        .state
        .services
        .outbound_service
        .replay_dead_letter(provider_id, Some(10))
        .await?;
    assert_eq!(
        requeued, 0,
        "an update that possibly reached the remote is never requeued"
    );
    let _ = process_outbox(&app, 10).await?;
    assert_eq!(
        netbox.state.patch_count.load(Ordering::SeqCst),
        1,
        "replay must not repeat an unconfirmed write"
    );
    assert!(
        netbox.last_patch().await.is_none(),
        "the replay must not even attempt a PATCH"
    );
    assert_eq!(
        remote_name(&netbox, 1).await.as_deref(),
        Some(updated_name.as_str()),
        "the committed value survives the replay"
    );
    let (_, acknowledged_after) = live_generations(&app.state.db_pool, domain, site_id).await?;
    assert_eq!(
        acknowledged_after, acknowledged_generation,
        "neither the ambiguous attempt nor its replay acknowledges the generation"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_holds_when_the_baseline_never_observed_a_mapped_scalar()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider_id =
        update_flow_provider_with_optional_mapping(&app, &netbox, Some("time_zone")).await?;
    let original_name = format!("site-synced-{}", unique_suffix());
    // The source representation omits the optional mapped scalar entirely.
    let mut initial = site_record(1, &original_name);
    initial
        .as_object_mut()
        .ok_or("site record must be a JSON object")?
        .remove("time_zone");
    let site_id = synchronized_remote_record(&app, &netbox, provider_id, initial).await?;
    let domain = provider_domain(&app.state.db_pool, provider_id).await?;
    let observed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sync_live_field WHERE domain_id=$1 \
         AND source_entity='dcim.sites' AND local_id=$2 AND source_field='time_zone' AND remote_present)",
    )
    .bind(domain)
    .bind(site_id)
    .fetch_one(&app.state.db_pool)
    .await?;
    assert!(
        !observed,
        "omitting the field must not record JSON null as an observation"
    );

    // An outside writer fills the scalar the baseline never observed. Every
    // other acknowledged field keeps its value, so only this one is unproven.
    let external_timezone = "Europe/Paris";
    let mut moved = site_record(1, &original_name);
    moved["time_zone"] = json!(external_timezone);
    netbox.put_site_record(1, moved).await;

    let (local_before, acknowledged_before) =
        live_generations(&app.state.db_pool, domain, site_id).await?;

    let (status, _) = request(
        &app.router,
        "PUT",
        &format!("/api/v1/inventory/sites/{site_id}"),
        Some(
            &json!({"name": format!("site-updated-{}", unique_suffix()), "status": "active"})
                .to_string(),
        ),
        Some(&app.cookie),
    )
    .await
    .expect("update site");
    assert_eq!(status, axum::http::StatusCode::OK);
    dispatch_captured(&app, 10).await?;
    let _ = process_outbox(&app, 10).await?;

    assert_eq!(
        netbox.state.patch_count.load(Ordering::SeqCst),
        0,
        "a mapped field without an observed baseline must never be replaced"
    );
    let update_state = outbox_retry_state(&app.state.db_pool, provider_id, "update").await?;
    assert_eq!(
        update_state.status.as_deref(),
        Some("dead_letter"),
        "{update_state:?}"
    );
    assert!(
        update_state.terminal,
        "an unproven baseline is a durable hold, not a retry"
    );
    assert!(
        update_state
            .last_error
            .as_deref()
            .is_some_and(|error| error.starts_with("LIVE_CONFLICT_REQUIRES_RESOLUTION:")),
        "the terminal reason must name the durable hold, got {:?}",
        update_state.last_error
    );
    assert_eq!(
        live_conflict_reason(&app.state.db_pool, domain, site_id)
            .await?
            .as_deref(),
        Some("baseline_unknown"),
        "a scalar the baseline never observed is not a divergence to overwrite"
    );
    let (local_after, acknowledged_after) =
        live_generations(&app.state.db_pool, domain, site_id).await?;
    assert!(
        local_after > local_before,
        "the captured edit advanced the local generation"
    );
    assert_eq!(
        acknowledged_after, acknowledged_before,
        "a held write acknowledges no sent generation"
    );

    let remote = netbox
        .state
        .sites
        .lock()
        .await
        .iter()
        .find(|site| site.get("id").and_then(Value::as_i64) == Some(1))
        .cloned()
        .ok_or("remote site missing")?;
    assert_eq!(
        remote.get("time_zone").and_then(Value::as_str),
        Some(external_timezone),
        "the outside writer's value survives the held write"
    );
    assert_eq!(
        remote.get("name").and_then(Value::as_str),
        Some(original_name.as_str()),
        "the acknowledged fields still match their baseline"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_holds_when_the_confirmed_response_omits_a_sent_field()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider_id = update_flow_provider(&app, &netbox).await?;
    let original_name = format!("site-synced-{}", unique_suffix());
    let site_id = synchronized_remote_site(&app, &netbox, provider_id, 1, &original_name).await?;
    // NetBox commits the guarded write, but the reply is an incomplete
    // representation: one field the request sent is absent from the answer.
    netbox
        .state
        .partial_patch_response_remaining
        .store(1, Ordering::SeqCst);

    let domain = provider_domain(&app.state.db_pool, provider_id).await?;
    let (local_before, acknowledged_before) =
        live_generations(&app.state.db_pool, domain, site_id).await?;
    let updated_name = format!("site-updated-{}", unique_suffix());
    let (status, _) = request(
        &app.router,
        "PUT",
        &format!("/api/v1/inventory/sites/{site_id}"),
        Some(
            &json!({
                "name": updated_name, "status": "active", "comments": "Changed local comments"
            })
            .to_string(),
        ),
        Some(&app.cookie),
    )
    .await
    .expect("update site");
    assert_eq!(status, axum::http::StatusCode::OK);
    dispatch_captured(&app, 10).await?;
    let _ = process_outbox(&app, 10).await?;

    assert_eq!(
        netbox.state.patch_count.load(Ordering::SeqCst),
        1,
        "the incomplete answer belongs to exactly one conditional request"
    );
    let patch = netbox
        .last_patch()
        .await
        .ok_or("the guarded update must reach the remote")?;
    assert_eq!(patch.id, 1);
    assert!(
        patch.body.get("comments").is_some(),
        "the omitted field was part of the conditional write"
    );
    assert_eq!(
        remote_name(&netbox, 1).await.as_deref(),
        Some(updated_name.as_str()),
        "the write itself committed before the incomplete answer"
    );
    let update_state = outbox_retry_state(&app.state.db_pool, provider_id, "update").await?;
    assert_eq!(
        update_state.status.as_deref(),
        Some("dead_letter"),
        "an unobserved sent field must not complete the write: {update_state:?}"
    );
    assert!(
        update_state.terminal,
        "a missing observation is a durable hold, not a retry"
    );
    assert!(
        update_state
            .last_error
            .as_deref()
            .is_some_and(|error| error.starts_with("LIVE_CONFLICT_REQUIRES_RESOLUTION:")),
        "the terminal reason must name the durable hold, got {:?}",
        update_state.last_error
    );
    assert_eq!(
        live_conflict_reason(&app.state.db_pool, domain, site_id)
            .await?
            .as_deref(),
        Some("observation_missing"),
        "the confirmed response proves no value for the sent field"
    );
    let (local_after, acknowledged_after) =
        live_generations(&app.state.db_pool, domain, site_id).await?;
    assert!(
        local_after > local_before,
        "the captured edit advanced the local generation"
    );
    assert_eq!(
        acknowledged_after, acknowledged_before,
        "an incomplete answer acknowledges no sent generation"
    );

    // The marked attempt is excluded from replay and never rewritten.
    let requeued = app
        .state
        .services
        .outbound_service
        .replay_dead_letter(provider_id, Some(10))
        .await?;
    assert_eq!(requeued, 0, "an attempted update is never requeued");
    let _ = process_outbox(&app, 10).await?;
    assert_eq!(
        netbox.state.patch_count.load(Ordering::SeqCst),
        1,
        "manual replay must not repeat the conditional request"
    );
    assert!(
        netbox.last_patch().await.is_none(),
        "no second conditional request is attempted"
    );
    assert_eq!(
        remote_name(&netbox, 1).await.as_deref(),
        Some(updated_name.as_str()),
        "the committed value is never rewritten by a replay"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_crash_after_the_guarded_request_is_never_replayed()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider_id = update_flow_provider(&app, &netbox).await?;
    let original_name = format!("site-synced-{}", unique_suffix());
    let site_id = synchronized_remote_site(&app, &netbox, provider_id, 1, &original_name).await?;
    let domain = provider_domain(&app.state.db_pool, provider_id).await?;
    let (_, acknowledged_before) = live_generations(&app.state.db_pool, domain, site_id).await?;

    let updated_name = format!("site-updated-{}", unique_suffix());
    let (status, _) = request(
        &app.router,
        "PUT",
        &format!("/api/v1/inventory/sites/{site_id}"),
        Some(&json!({"name": updated_name, "status": "active"}).to_string()),
        Some(&app.cookie),
    )
    .await
    .expect("update site");
    assert_eq!(status, axum::http::StatusCode::OK);
    dispatch_captured(&app, 10).await?;

    // The request arrived, but the worker disappears before its response.
    // Leave the record unchanged so a baseline-only replay would write again.
    cancel_worker_after_site_patch(&app, &netbox, domain, 10).await?;

    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        remote_name(&netbox, 1).await.as_deref(),
        Some(original_name.as_str()),
        "the response was lost with the remote still at the old baseline"
    );
    let attempt = site_update_attempt(&app.state.db_pool, provider_id).await?;
    assert_eq!(
        attempt
            .as_ref()
            .and_then(|marker| marker.get("outcome"))
            .and_then(Value::as_str),
        Some("possible"),
        "the claim records a possible attempt before the PATCH: {attempt:?}"
    );
    assert_eq!(
        latest_outbox_status(&app.state.db_pool, provider_id, "update")
            .await?
            .as_deref(),
        Some("in_progress"),
        "the crash leaves the claimed event without an outcome"
    );

    let _ = process_outbox(&app, 10).await?;

    assert_eq!(
        netbox.state.patch_count.load(Ordering::SeqCst),
        1,
        "recovery must not repeat a write whose outcome is unproven"
    );
    assert_eq!(
        remote_name(&netbox, 1).await.as_deref(),
        Some(original_name.as_str()),
        "the unchanged external baseline is still never written again"
    );
    let recovered = outbox_retry_state(&app.state.db_pool, provider_id, "update").await?;
    assert_eq!(
        recovered.status.as_deref(),
        Some("dead_letter"),
        "a recovered possible attempt is terminal: {recovered:?}"
    );
    assert!(
        recovered.terminal,
        "an unproven recovered outcome schedules no retry"
    );
    assert!(
        recovered
            .last_error
            .as_deref()
            .is_some_and(|error| { error.starts_with("SITE_UPDATE_RECONCILIATION_REQUIRED:") }),
        "recovery must hold the unproven attempt, got {:?}",
        recovered.last_error
    );
    let (_, acknowledged_after) = live_generations(&app.state.db_pool, domain, site_id).await?;
    assert_eq!(
        acknowledged_after, acknowledged_before,
        "a lost response never acknowledges the sent generation"
    );
    let attempt_after = site_update_attempt(&app.state.db_pool, provider_id).await?;
    assert_ne!(
        attempt_after
            .as_ref()
            .and_then(|marker| marker.get("outcome"))
            .and_then(Value::as_str),
        Some("confirmed"),
        "recovery cannot confirm an attempt whose answer was lost"
    );

    let requeued = app
        .state
        .services
        .outbound_service
        .replay_dead_letter(provider_id, Some(10))
        .await?;
    assert_eq!(requeued, 0, "an attempted update is never requeued");
    let _ = process_outbox(&app, 10).await?;
    assert_eq!(
        netbox.state.patch_count.load(Ordering::SeqCst),
        1,
        "manual replay must not send again"
    );
    Ok(())
}

async fn cancel_worker_after_site_patch(
    app: &AuthedApp,
    netbox: &MockNetboxHandle,
    domain: Uuid,
    limit: usize,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    netbox
        .state
        .pause_patch_response
        .store(true, Ordering::SeqCst);
    let mut worker = Box::pin(process_outbox(app, limit));
    tokio::select! {
        _ = netbox.state.patch_started.notified() => {}
        outcome = &mut worker => return Err(format!("worker stopped before Site PATCH: {outcome:?}").into()),
    }
    let mut redis = app.state.redis.clone();
    let lease_key = format!("sync:domain:{domain}");
    let owner: String = redis::cmd("GET")
        .arg(&lease_key)
        .query_async(&mut redis)
        .await?;
    drop(worker);
    netbox
        .state
        .pause_patch_response
        .store(false, Ordering::SeqCst);
    netbox.state.allow_patch_response.notify_one();
    // Model expiration of the cancelled worker's lease, not a successor's.
    let _: i32 = redis::Script::new("if redis.call('GET',KEYS[1]) == ARGV[1] then return redis.call('DEL',KEYS[1]) else return 0 end")
        .key(lease_key).arg(owner).invoke_async(&mut redis).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_keep_local_delivers_the_audited_observation()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    keep_local_after_remote_move(AfterKeepLocal::Unchanged).await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_keep_local_holds_if_the_remote_moves_again()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    keep_local_after_remote_move(AfterKeepLocal::RemoteMoved).await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_update_keep_local_rechecks_the_deciding_user()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    keep_local_after_remote_move(AfterKeepLocal::ActorDenied).await
}

#[derive(PartialEq, Eq)]
enum AfterKeepLocal {
    Unchanged,
    RemoteMoved,
    ActorDenied,
}

async fn scoped_keep_local_user(
    app: &AuthedApp,
    provider: Uuid,
    site: Uuid,
) -> Result<(Uuid, String), Box<dyn std::error::Error + Send + Sync>> {
    let username = format!("keep-local-{}", unique_suffix());
    let password = Uuid::now_v7().to_string();
    let user = json!({
        "username": username, "email": format!("{username}@example.invalid"),
        "status": "active", "auth_source": "local",
        "credential": {"mode": "manual", "password": password},
    });
    let (status, body) = request(
        &app.router,
        "POST",
        "/api/v1/admin/access-control/users",
        Some(&user.to_string()),
        Some(&app.cookie),
    )
    .await?;
    assert_eq!(status, axum::http::StatusCode::OK);
    let user: Value = serde_json::from_slice(&body)?;
    let user_id = Uuid::parse_str(user["id"].as_str().ok_or("KeepLocal user id")?)?;
    for (action, resources) in [
        ("EXECUTE", vec![]),
        (
            "READ",
            vec![
                format!("inventory:source:{provider}"),
                format!("inventory:{site}"),
            ],
        ),
        ("UPDATE", vec![format!("inventory:{site}")]),
    ] {
        let allow = json!({
            "name": format!("{username}-{action}"), "effect": "allow",
            "subjects": [format!("user:{user_id}")], "actions": [action],
            "resource_types": ["inventory"], "resources": resources, "enabled": true,
        });
        let (status, _) = request(
            &app.router,
            "POST",
            "/api/v1/admin/access-control/policies",
            Some(&allow.to_string()),
            Some(&app.cookie),
        )
        .await?;
        assert_eq!(status, axum::http::StatusCode::OK);
    }
    let check = json!({"user_id": user_id, "action": "UPDATE", "resource_type": "inventory"});
    let (status, body) = request(
        &app.router,
        "POST",
        "/api/v1/admin/access-control/access-evaluations",
        Some(&check.to_string()),
        Some(&app.cookie),
    )
    .await?;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(serde_json::from_slice::<Value>(&body)?["decision"], "deny");
    let cookie = login_and_get_cookie(&app.router, &username, &password)
        .await
        .ok_or("scoped KeepLocal login")?;
    Ok((user_id, cookie))
}

async fn keep_local_after_remote_move(
    change: AfterKeepLocal,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider = update_flow_provider(&app, &netbox).await?;
    let original = format!("site-baseline-{}", unique_suffix());
    let local = synchronized_remote_site(&app, &netbox, provider, 1, &original).await?;
    let pool = &app.state.db_pool;
    let domain = provider_domain(pool, provider).await?;
    let visible_remote = format!("site-observed-{}", unique_suffix());
    let mut remote = site_record(1, &original);
    remote["name"] = json!(visible_remote);
    netbox.put_site_record(1, remote.clone()).await;
    let local_name = format!("site-keep-{}", unique_suffix());
    let (status, _) = request(
        &app.router,
        "PUT",
        &format!("/api/v1/inventory/sites/{local}"),
        Some(&json!({"name": local_name, "status": "active"}).to_string()),
        Some(&app.cookie),
    )
    .await?;
    assert_eq!(status, axum::http::StatusCode::OK);
    dispatch_captured(&app, 10).await?;
    process_outbox(&app, 10).await?;
    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 0);
    let (conflict, revision): (Uuid, i64) = sqlx::query_as(
        "SELECT id, observation_revision FROM sync_live_conflict \
         WHERE domain_id=$1 AND source_entity='dcim.sites' AND local_id=$2 AND resolved_at IS NULL",
    )
    .bind(domain)
    .bind(local)
    .fetch_one(pool)
    .await?;
    let (decider, decider_cookie) = scoped_keep_local_user(&app, provider, local).await?;
    let (status, preview) = request(
        &app.router,
        "POST",
        &format!("/api/v1/sync/conflicts/{conflict}/preview?provider_id={provider}"),
        None,
        Some(&decider_cookie),
    )
    .await?;
    assert_eq!(status, axum::http::StatusCode::OK);
    let preview: Value = serde_json::from_slice(&preview)?;
    let command = json!({
        "command_id": Uuid::now_v7(), "decision": "keep_local",
        "expected_revision": preview["observation_revision"],
        "expected_fingerprint": preview["mapping_fingerprint"],
        "preview_token": preview["preview_token"],
    });
    let (status, receipt) = request(
        &app.router,
        "POST",
        &format!("/api/v1/sync/conflicts/{conflict}/decisions?provider_id={provider}"),
        Some(&command.to_string()),
        Some(&decider_cookie),
    )
    .await?;
    let receipt: Value = serde_json::from_slice(&receipt)?;
    assert_eq!(status, axum::http::StatusCode::OK, "{receipt}");
    assert_eq!(receipt["outcome"], "queued");
    let event = Uuid::parse_str(
        receipt["outbound_event_id"]
            .as_str()
            .ok_or("queued event id")?,
    )?;
    assert_eq!(outbox_event_state(pool, event).await?.0, "pending");
    let (_, prior_ack) = live_generations(pool, domain, local).await?;
    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 0);

    let newer_remote = format!("site-not-approved-{}", unique_suffix());
    if change == AfterKeepLocal::RemoteMoved {
        remote["name"] = json!(newer_remote);
        netbox.put_site_record(1, remote).await;
    }
    if change == AfterKeepLocal::ActorDenied {
        let actor: Uuid = sqlx::query_scalar(
            "SELECT actor_user_id FROM audit_event WHERE target_id=$1 AND event_type='sync.conflict.decided'",
        )
        .bind(conflict)
        .fetch_one(pool)
        .await?;
        assert_eq!(actor, decider);
        SqlxPolicyRepository::new(pool.clone())
            .create_policy(Policy {
                id: Uuid::now_v7(),
                name: format!("deny-keep-local-{}", unique_suffix()),
                description: None,
                effect: PolicyEffect::Deny,
                actions: vec![Action::Update],
                resource_types: vec![ResourceType::Inventory],
                constraints: None,
                subjects: vec![format!("user:{actor}")],
                resources: vec![format!("inventory:{local}")],
                enabled: true,
            })
            .await?;
    }
    process_outbox(&app, 10).await?;
    let (generation, acknowledged) = live_generations(pool, domain, local).await?;
    if change == AfterKeepLocal::ActorDenied {
        assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 0);
        assert_eq!(
            remote_name(&netbox, 1).await.as_deref(),
            Some(visible_remote.as_str())
        );
        let (status, last_error) = outbox_event_state(pool, event).await?;
        assert_eq!(status, "dead_letter");
        assert!(
            last_error
                .as_deref()
                .is_some_and(|error| error.contains("Access denied"))
        );
        assert_eq!(acknowledged, prior_ack);
    } else if change == AfterKeepLocal::RemoteMoved {
        assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 0);
        assert_eq!(
            remote_name(&netbox, 1).await.as_deref(),
            Some(newer_remote.as_str())
        );
        assert_eq!(outbox_event_state(pool, event).await?.0, "dead_letter");
        assert_eq!(acknowledged, prior_ack);
        let new_revision: i64 = sqlx::query_scalar(
            "SELECT observation_revision FROM sync_live_conflict \
             WHERE domain_id=$1 AND source_entity='dcim.sites' AND local_id=$2 AND resolved_at IS NULL",
        )
        .bind(domain).bind(local).fetch_one(pool).await?;
        assert!(
            new_revision > revision,
            "a fresh hold must not reuse the decided revision"
        );
    } else {
        assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 1);
        let patch = netbox.last_patch().await.ok_or("guarded decision PATCH")?;
        assert_eq!(
            patch.if_match.as_deref(),
            Some(site_validator(2).as_bytes())
        );
        assert_eq!(
            remote_name(&netbox, 1).await.as_deref(),
            Some(local_name.as_str())
        );
        assert_eq!(outbox_event_state(pool, event).await?.0, "succeeded");
        assert!(acknowledged > prior_ack);
        assert_eq!(acknowledged, generation);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_delete_obeys_current_policy_on_the_captured_preimage()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &netbox.base_url,
        "bidirectional",
        "netbox-secret",
    )
    .await?;
    isolate_provider(&app.state.db_pool, provider_id).await?;
    seed_bidirectional_site_mapping(&app, provider_id).await?;
    let site_id = bound_remote_site(&app, &netbox, provider_id).await?;
    let pool = &app.state.db_pool;
    let principal: Uuid =
        sqlx::query_scalar("SELECT service_principal_id FROM sync_provider WHERE id=$1")
            .bind(provider_id)
            .fetch_one(pool)
            .await?;
    SqlxPolicyRepository::new(pool.clone())
        .create_policy(Policy {
            id: Uuid::now_v7(),
            name: format!("deny-site-delete-{}", unique_suffix()),
            description: None,
            effect: PolicyEffect::Deny,
            actions: vec![Action::Delete],
            resource_types: vec![ResourceType::Inventory],
            constraints: Some(
                json!({"attributes": {"object_type": "dcim.site", "status": "active"}}),
            ),
            subjects: vec![format!("service_principal:{principal}")],
            resources: vec![format!("inventory:{site_id}")],
            enabled: true,
        })
        .await?;

    let (status, _) = request(
        &app.router,
        "DELETE",
        &format!("/api/v1/inventory/sites/{site_id}"),
        None,
        Some(&app.cookie),
    )
    .await
    .expect("delete site");
    assert_eq!(status, axum::http::StatusCode::NO_CONTENT);

    let requests = netbox.state.request_count.load(Ordering::SeqCst);
    dispatch_captured(&app, 10).await?;
    assert!(process_outbox(&app, 10).await? >= 1);
    assert_eq!(netbox.state.request_count.load(Ordering::SeqCst), requests);
    let status = latest_outbox_status(pool, provider_id, "delete").await?;
    assert_eq!(status.as_deref(), Some("dead_letter"));
    assert!(
        outbox_retry_state(pool, provider_id, "delete")
            .await?
            .last_error
            .is_some_and(|error| error.contains("Access denied"))
    );
    assert_eq!(site_binding_count(pool, provider_id).await?, 1);
    assert_eq!(netbox.state.sites.lock().await.len(), 1);
    Ok(())
}

#[tokio::test]
#[ignore] // Requires isolated PostgreSQL and Redis.
async fn outbound_delete_with_unconfirmed_remote_visibility_preserves_the_binding()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider = create_provider(
        &app.router,
        &app.cookie,
        &netbox.base_url,
        "bidirectional",
        &Uuid::now_v7().to_string(),
    )
    .await?;
    isolate_provider(&app.state.db_pool, provider).await?;
    seed_bidirectional_site_mapping(&app, provider).await?;
    let bound = bound_remote_site(&app, &netbox, provider).await?;
    netbox.state.sites.lock().await.clear();
    let (status, _) = request(
        &app.router,
        "DELETE",
        &format!("/api/v1/inventory/sites/{bound}"),
        None,
        Some(&app.cookie),
    )
    .await?;
    assert_eq!(status, axum::http::StatusCode::NO_CONTENT);
    dispatch_captured(&app, 10).await?;
    assert!(process_outbox(&app, 10).await? >= 1);
    assert_eq!(netbox.state.delete_count.load(Ordering::SeqCst), 0);
    assert_eq!(netbox.state.post_count.load(Ordering::SeqCst), 0);
    assert_eq!(site_binding_count(&app.state.db_pool, provider).await?, 1);
    let retry = outbox_retry_state(&app.state.db_pool, provider, "delete").await?;
    assert_eq!(retry.status.as_deref(), Some("failed"));
    assert!(
        retry.last_error.is_some_and(|error| error.contains("404")),
        "a detail 404 can mean lost permission, not a verified deletion"
    );
    Ok(())
}

#[tokio::test]
#[ignore] // Requires isolated PostgreSQL and Redis.
async fn local_create_rejects_ambiguous_destinations_before_persistence()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    for _ in 0..2 {
        create_provider(
            &app.router,
            &app.cookie,
            "http://127.0.0.1:8000",
            "bidirectional",
            &Uuid::now_v7().to_string(),
        )
        .await?;
    }
    let before = inventory_site_count(&app.state.db_pool).await?;
    let (status, _) = request(
        &app.router,
        "POST",
        "/api/v1/inventory/sites",
        Some(
            &json!({"name":format!("ambiguous-{}",unique_suffix()),"status":"active"}).to_string(),
        ),
        Some(&app.cookie),
    )
    .await?;
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    assert_eq!(inventory_site_count(&app.state.db_pool).await?, before);
    Ok(())
}

#[tokio::test]
#[ignore] // Requires isolated PostgreSQL and Redis.
async fn bound_site_updates_route_to_each_authoritative_provider()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let mut sites = Vec::new();
    for prefix in ["bound-first", "bound-second"] {
        sites.push(
            create_site(
                &app.router,
                &app.cookie,
                &format!("{prefix}-{}", unique_suffix()),
            )
            .await?,
        );
    }
    let mut providers = Vec::new();
    for _ in 0..2 {
        providers.push(
            create_provider(
                &app.router,
                &app.cookie,
                "http://127.0.0.1:8000",
                "bidirectional",
                &Uuid::now_v7().to_string(),
            )
            .await?,
        );
    }
    for index in 0..2 {
        seed_site_binding(
            &app.state.db_pool,
            providers[index],
            &format!("{}", index + 1),
            sites[index],
            None,
        )
        .await?;
        let (status, _) = request(
            &app.router,
            "PUT",
            &format!("/api/v1/inventory/sites/{}", sites[index]),
            Some(
                &json!({"name":format!("renamed-{index}-{}",unique_suffix()),"status":"active"})
                    .to_string(),
            ),
            Some(&app.cookie),
        )
        .await?;
        assert_eq!(status, axum::http::StatusCode::OK);
    }
    for provider in providers {
        assert_eq!(
            outbox_count(&app.state.db_pool, provider, "update", "pending").await?,
            1
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore] // Requires isolated PostgreSQL and Redis.
async fn missing_outbound_binding_never_uses_payload_remote_id_or_fallback_post()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let site = create_site(
        &app.router,
        &app.cookie,
        &format!("unbound-outbound-{}", unique_suffix()),
    )
    .await?;
    let netbox = spawn_mock_netbox().await?;
    netbox
        .state
        .sites
        .lock()
        .await
        .push(json!({"id":1,"name":"remote victim","slug":"remote-victim"}));
    let provider = create_provider(
        &app.router,
        &app.cookie,
        &netbox.base_url,
        "bidirectional",
        &Uuid::now_v7().to_string(),
    )
    .await?;
    for operation in ["update", "delete"] {
        queue_site_event(
            &app,
            provider,
            operation,
            site,
            json!({"remote_id":1,"id":1,"name":"must-not-adopt","slug":"remote-victim"}),
        )
        .await?;
        assert!(process_outbox(&app, 10).await? >= 1);
        let status = latest_outbox_status(&app.state.db_pool, provider, operation).await?;
        assert!(
            matches!(status.as_deref(), Some("failed" | "dead_letter")),
            "missing binding must fail, got {status:?}"
        );
    }
    assert_eq!(netbox.state.post_count.load(Ordering::SeqCst), 0);
    assert_eq!(netbox.state.patch_count.load(Ordering::SeqCst), 0);
    assert_eq!(netbox.state.delete_count.load(Ordering::SeqCst), 0);
    assert_eq!(netbox.state.sites.lock().await[0]["name"], "remote victim");
    assert_eq!(site_binding_count(&app.state.db_pool, provider).await?, 0);
    Ok(())
}

#[tokio::test]
#[ignore] // Requires isolated PostgreSQL and Redis.
async fn concurrent_workers_and_duplicate_create_do_not_repeat_post()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider = create_provider(
        &app.router,
        &app.cookie,
        &netbox.base_url,
        "bidirectional",
        &Uuid::now_v7().to_string(),
    )
    .await?;
    let site = create_site(
        &app.router,
        &app.cookie,
        &format!("one-post-{}", unique_suffix()),
    )
    .await?;
    let (first, second) = tokio::join!(process_outbox(&app, 10), process_outbox(&app, 10));
    assert_eq!(
        first? + second?,
        1,
        "only a successfully claimed pending event counts as processed"
    );
    assert_eq!(netbox.state.post_count.load(Ordering::SeqCst), 1);
    queue_site_event(
        &app,
        provider,
        "create",
        site,
        json!({"name":"duplicate-producer","slug":"duplicate-producer"}),
    )
    .await?;
    assert_eq!(process_outbox(&app, 10).await?, 1);
    assert_eq!(netbox.state.post_count.load(Ordering::SeqCst), 1);
    assert_eq!(netbox.state.sites.lock().await.len(), 1);
    assert_eq!(site_binding_count(&app.state.db_pool, provider).await?, 1);
    assert_eq!(
        latest_outbox_status(&app.state.db_pool, provider, "create")
            .await?
            .as_deref(),
        Some("succeeded")
    );
    Ok(())
}

#[tokio::test]
#[ignore] // Requires isolated PostgreSQL and Redis.
async fn provider_lease_contention_keeps_outbound_pending_without_http()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider = create_provider(
        &app.router,
        &app.cookie,
        &netbox.base_url,
        "bidirectional",
        &Uuid::now_v7().to_string(),
    )
    .await?;
    create_site(
        &app.router,
        &app.cookie,
        &format!("held-outbound-{}", unique_suffix()),
    )
    .await?;
    let owner = hold_provider_lease(&app, provider).await?;
    assert_eq!(process_outbox(&app, 10).await?, 0);
    assert_eq!(netbox.state.post_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        latest_outbox_status(&app.state.db_pool, provider, "create")
            .await?
            .as_deref(),
        Some("pending")
    );
    let attempts: i32 = sqlx::query_scalar(
        "SELECT attempts FROM sync_outbound_event WHERE source_id=$1 AND operation='create'",
    )
    .bind(provider)
    .fetch_one(&app.state.db_pool)
    .await?;
    assert_eq!(attempts, 0);
    release_provider_lease(&app, provider, &owner).await?;
    assert_eq!(process_outbox(&app, 10).await?, 1);
    assert_eq!(netbox.state.post_count.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
#[ignore] // Requires isolated PostgreSQL and Redis.
async fn uncertain_remote_create_cannot_repeat_post_after_replay_or_duplicate_producer()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider = create_provider(
        &app.router,
        &app.cookie,
        &netbox.base_url,
        "bidirectional",
        &Uuid::now_v7().to_string(),
    )
    .await?;
    let site = create_site(
        &app.router,
        &app.cookie,
        &format!("uncertain-create-{}", unique_suffix()),
    )
    .await?;
    netbox
        .state
        .fail_after_create_remaining
        .store(1, Ordering::SeqCst);
    assert_eq!(process_outbox(&app, 10).await?, 1);
    assert_eq!(netbox.state.post_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        netbox.state.sites.lock().await.len(),
        1,
        "the remote write happened before its error response"
    );
    assert_eq!(site_binding_count(&app.state.db_pool, provider).await?, 0);
    assert_eq!(
        latest_outbox_status(&app.state.db_pool, provider, "create")
            .await?
            .as_deref(),
        Some("dead_letter")
    );
    let attempts: i32 = sqlx::query_scalar(
        "SELECT attempts FROM sync_outbound_event WHERE source_id=$1 AND operation='create'",
    )
    .bind(provider)
    .fetch_one(&app.state.db_pool)
    .await?;
    assert!(attempts > 0, "uncertainty must be durable before replay");
    let (status, _) = request(
        &app.router,
        "POST",
        &format!("/api/v1/providers/{provider}/outbox/replay"),
        Some(&json!({"limit":10}).to_string()),
        Some(&app.cookie),
    )
    .await?;
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    let _ = process_outbox(&app, 10).await?;
    queue_site_event(
        &app,
        provider,
        "create",
        site,
        json!({"name":"must-not-create-twice","slug":"must-not-create-twice"}),
    )
    .await?;
    assert!(process_outbox(&app, 10).await? >= 1);
    assert_eq!(netbox.state.post_count.load(Ordering::SeqCst), 1);
    assert_eq!(netbox.state.sites.lock().await.len(), 1);
    assert_eq!(site_binding_count(&app.state.db_pool, provider).await?, 0);
    assert_eq!(
        latest_outbox_status(&app.state.db_pool, provider, "create")
            .await?
            .as_deref(),
        Some("dead_letter")
    );
    Ok(())
}

#[tokio::test]
#[ignore] // Requires isolated PostgreSQL and Redis.
async fn lost_provider_lease_prevents_outbound_binding_finalization()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider = create_provider(
        &app.router,
        &app.cookie,
        &netbox.base_url,
        "bidirectional",
        &Uuid::now_v7().to_string(),
    )
    .await?;
    create_site(
        &app.router,
        &app.cookie,
        &format!("lost-lease-{}", unique_suffix()),
    )
    .await?;
    netbox
        .state
        .pause_create_response
        .store(true, Ordering::SeqCst);
    let replacement_owner = Uuid::now_v7().to_string();
    let replace_lease = async {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            netbox.state.create_started.notified(),
        )
        .await?;
        let mut redis = app.state.redis.clone();
        let replaced: String = redis::cmd("SET")
            .arg(format!("sync:provider:{provider}"))
            .arg(&replacement_owner)
            .arg("EX")
            .arg(120)
            .query_async(&mut redis)
            .await?;
        assert_eq!(replaced, "OK");
        netbox.state.allow_create_response.notify_one();
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    };
    let (processed, replaced) = tokio::join!(process_outbox(&app, 10), replace_lease);
    replaced?;
    processed?;
    assert_eq!(netbox.state.post_count.load(Ordering::SeqCst), 1);
    assert_eq!(site_binding_count(&app.state.db_pool, provider).await?, 0);
    assert_ne!(
        latest_outbox_status(&app.state.db_pool, provider, "create")
            .await?
            .as_deref(),
        Some("succeeded")
    );
    let mut redis = app.state.redis.clone();
    let retained: String = redis::cmd("GET")
        .arg(format!("sync:provider:{provider}"))
        .query_async(&mut redis)
        .await?;
    assert_eq!(
        retained, replacement_owner,
        "the stale worker cannot release its successor's lease"
    );
    release_provider_lease(&app, provider, &replacement_owner).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn outbound_delete_transient_failure_is_retried_then_held()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &netbox.base_url,
        "bidirectional",
        "netbox-secret",
    )
    .await?;
    isolate_provider(&app.state.db_pool, provider_id).await?;
    seed_bidirectional_site_mapping(&app, provider_id).await?;
    let site_id = bound_remote_site(&app, &netbox, provider_id).await?;

    // The first detail read of the delete preflight fails transiently.
    netbox
        .state
        .fail_detail_get_remaining
        .store(1, Ordering::SeqCst);

    let (status, _) = request(
        &app.router,
        "DELETE",
        &format!("/api/v1/inventory/sites/{site_id}"),
        None,
        Some(&app.cookie),
    )
    .await
    .expect("delete site");
    assert_eq!(status, axum::http::StatusCode::NO_CONTENT);
    dispatch_captured(&app, 10).await?;
    assert!(
        outbox_count(&app.state.db_pool, provider_id, "delete", "pending").await? >= 1,
        "the deletion must capture one outbound delete"
    );

    let _ = process_outbox(&app, 10).await?;
    let retried = outbox_retry_state(&app.state.db_pool, provider_id, "delete").await?;
    assert_eq!(
        retried.status.as_deref(),
        Some("failed"),
        "a transient remote failure must schedule a retry, got {retried:?}"
    );
    assert!(
        retried.attempts >= 1,
        "the failed attempt must be counted, got {retried:?}"
    );
    assert!(
        !retried.terminal,
        "a scheduled retry keeps a next attempt, got {retried:?}"
    );

    force_next_attempt_now(&app.state.db_pool, provider_id, "delete").await?;
    let _ = process_outbox(&app, 10).await?;

    let held = outbox_retry_state(&app.state.db_pool, provider_id, "delete").await?;
    assert_eq!(
        held.status.as_deref(),
        Some("dead_letter"),
        "the retried delete must end in its guarded decision, got {held:?}"
    );
    assert!(held.terminal, "the guarded decision is terminal");
    assert!(
        held.last_error
            .as_deref()
            .is_some_and(|error| error.starts_with("LIVE_CONFLICT_REQUIRES_RESOLUTION:")),
        "the terminal reason belongs to the live-conflict owner, got {:?}",
        held.last_error
    );
    Ok(())
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_netbox_source_flow -- --ignored
async fn outbound_max_retry_exhaustion_transitions_to_dead_letter()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &netbox.base_url,
        "bidirectional",
        "netbox-secret",
    )
    .await?;
    isolate_provider(&app.state.db_pool, provider_id).await?;
    seed_bidirectional_site_mapping(&app, provider_id).await?;
    let max_attempts = app.state.settings.sync_runtime.outbox_retry_max_attempts as i32;

    let site_id = bound_remote_site(&app, &netbox, provider_id).await?;
    netbox
        .state
        .fail_detail_get_remaining
        .store(max_attempts + 2, Ordering::SeqCst);

    let (status, _) = request(
        &app.router,
        "DELETE",
        &format!("/api/v1/inventory/sites/{site_id}"),
        None,
        Some(&app.cookie),
    )
    .await
    .expect("delete site");
    assert_eq!(status, axum::http::StatusCode::NO_CONTENT);
    dispatch_captured(&app, 10).await?;

    for attempt in 0..max_attempts {
        let _ = process_outbox(&app, 10).await?;
        if attempt + 1 < max_attempts {
            force_next_attempt_now(&app.state.db_pool, provider_id, "delete").await?;
        }
    }

    let dead_letter = latest_outbox_status(&app.state.db_pool, provider_id, "delete").await?;
    assert_eq!(dead_letter.as_deref(), Some("dead_letter"));

    let row = sqlx::query(
        r#"
        SELECT last_error_code
        FROM sync_source_runtime
        WHERE source_id = $1
        "#,
    )
    .bind(provider_id)
    .fetch_one(&app.state.db_pool)
    .await
    .expect("runtime row");
    let error_code: Option<String> = row.try_get("last_error_code").expect("last_error_code");
    assert_eq!(error_code.as_deref(), Some("outbound_retry_exhausted"));
    Ok(())
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_netbox_source_flow -- --ignored
async fn replay_endpoint_requeues_dead_letter_events()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let app = build_authed_app().await?;
    let netbox = spawn_mock_netbox().await?;
    let provider_id = create_provider(
        &app.router,
        &app.cookie,
        &netbox.base_url,
        "bidirectional",
        "netbox-secret",
    )
    .await?;
    isolate_provider(&app.state.db_pool, provider_id).await?;
    seed_bidirectional_site_mapping(&app, provider_id).await?;
    let max_attempts = app.state.settings.sync_runtime.outbox_retry_max_attempts as i32;

    let site_id = bound_remote_site(&app, &netbox, provider_id).await?;
    netbox
        .state
        .fail_detail_get_remaining
        .store(max_attempts + 2, Ordering::SeqCst);

    let (status, _) = request(
        &app.router,
        "DELETE",
        &format!("/api/v1/inventory/sites/{site_id}"),
        None,
        Some(&app.cookie),
    )
    .await
    .expect("delete site");
    assert_eq!(status, axum::http::StatusCode::NO_CONTENT);
    dispatch_captured(&app, 10).await?;

    for attempt in 0..max_attempts {
        let _ = process_outbox(&app, 10).await?;
        if attempt + 1 < max_attempts {
            force_next_attempt_now(&app.state.db_pool, provider_id, "delete").await?;
        }
    }
    let dead_letter = latest_outbox_status(&app.state.db_pool, provider_id, "delete").await?;
    assert_eq!(dead_letter.as_deref(), Some("dead_letter"));

    let (status, body) = request(
        &app.router,
        "POST",
        &format!("/api/v1/providers/{provider_id}/outbox/replay"),
        Some(&json!({"limit": 10}).to_string()),
        Some(&app.cookie),
    )
    .await
    .expect("replay");
    assert_eq!(status, axum::http::StatusCode::ACCEPTED);
    let replay: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(replay.get("accepted").and_then(Value::as_bool), Some(true));
    assert!(
        replay
            .get("replayed_events")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            >= 1
    );

    // The queue proof stops here: with the unguarded update arm gone there is no
    // outbound mutation left that retries and then succeeds, so the replayed
    // event is asserted to be attempted again and to reach its own terminal
    // decision instead of an invented success.
    netbox
        .state
        .fail_detail_get_remaining
        .store(0, Ordering::SeqCst);
    force_next_attempt_now(&app.state.db_pool, provider_id, "delete").await?;
    let _ = process_outbox(&app, 10).await?;

    let replayed = outbox_retry_state(&app.state.db_pool, provider_id, "delete").await?;
    assert_eq!(
        replayed.status.as_deref(),
        Some("dead_letter"),
        "the replayed delete must reach its guarded decision, got {replayed:?}"
    );
    assert!(
        replayed
            .last_error
            .as_deref()
            .is_some_and(|error| error.starts_with("LIVE_CONFLICT_REQUIRES_RESOLUTION:")),
        "the replayed delete stops at the live-conflict owner, got {:?}",
        replayed.last_error
    );
    Ok(())
}

struct AuthedApp {
    router: Router,
    state: piping_backend::app::AppState,
    cookie: String,
    inbound_mock: MockNetboxHandle,
    _suite_guard: tokio::sync::OwnedMutexGuard<()>,
}

async fn build_authed_app() -> Result<AuthedApp, Box<dyn std::error::Error + Send + Sync>> {
    let suite_guard = netbox_flow_test_lock().clone().lock_owned().await;
    let state = build_test_app_state().await?;
    // This serialized flow fixture owns its disposable queue, including claim counts.
    sqlx::query("DELETE FROM sync_outbound_event")
        .execute(&state.db_pool)
        .await?;
    sqlx::query("UPDATE sync_provider SET is_enabled=false WHERE provider_type='netbox'")
        .execute(&state.db_pool)
        .await?;
    let router = piping_backend::app::build_router(state.clone());
    let cookie = login_and_get_cookie(&router, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| "login failed".to_string())?;
    let inbound_mock = spawn_mock_netbox().await?;
    Ok(AuthedApp {
        router,
        state,
        cookie,
        inbound_mock,
        _suite_guard: suite_guard,
    })
}

fn netbox_flow_test_lock() -> &'static Arc<tokio::sync::Mutex<()>> {
    static LOCK: OnceLock<Arc<tokio::sync::Mutex<()>>> = OnceLock::new();
    LOCK.get_or_init(|| Arc::new(tokio::sync::Mutex::new(())))
}

async fn create_provider_with_secret(
    app: &AuthedApp,
    secret: &str,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let provider = create_provider(
        &app.router,
        &app.cookie,
        &app.inbound_mock.base_url,
        "bidirectional",
        secret,
    )
    .await?;
    seed_bidirectional_site_mapping(app, provider).await?;
    Ok(provider)
}

/// Seed the active bidirectional Site mapping that the capture path resolves a
/// destination through and that every outbound guard pins its event to.
async fn seed_bidirectional_site_mapping(
    app: &AuthedApp,
    provider: Uuid,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    seed_site_mapping(app, provider, None).await
}

async fn seed_site_mapping(
    app: &AuthedApp,
    provider: Uuid,
    optional_reverse_field: Option<&str>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let logical_id = Uuid::now_v7();
    let mapping_id = Uuid::now_v7();
    let entity = InventoryEntity::Site;
    let config = MappingConfiguration {
        absence_policy: Default::default(),
        selection: None,
        logical_id,
        version_id: 1,
        name: format!("live-site-{}", unique_suffix()),
        description: None,
        source_provider_id: provider,
        target: MappingTarget::LocalInventory,
        status: MappingConfigurationStatus::Active,
        direction: MappingDirection::Bidirectional,
        conflict_mode: ConflictMode::SourceWins,
        created_by: None,
        created_at: chrono::Utc::now(),
        retired_at: None,
    };
    let mappings = [EntityMapping {
        id: mapping_id,
        mapping_config_logical_id: logical_id,
        mapping_config_version_id: 1,
        source_entity: entity.source_key().to_string(),
        target_entity: entity.target_key(),
        enabled: true,
        created_at: chrono::Utc::now(),
    }];
    // Only scalar Site fields are remote-writable here. Making a reference
    // field remote-writable makes the inbound apply ask for reference access
    // that the live source principal does not need to exercise in this slice.
    const WRITABLE: [&str; 6] = [
        "name",
        "slug",
        "status",
        "description",
        "comments",
        "facility",
    ];
    let fields: Vec<_> = entity
        .field_iter()
        .map(|field| {
            let name = field.name();
            FieldMapping {
                id: Uuid::now_v7(),
                entity_mapping_id: mapping_id,
                source_field: name.to_string(),
                target_field: name.to_string(),
                forward_transform_json: json!({"op": "identity", "args": [{"field": name}]}),
                // A bidirectional mapping needs the reverse direction for the
                // guarded outbound update; without it the local row has no
                // remote representation and no field is writable.
                reverse_transform_json: (WRITABLE.contains(&name)
                    || optional_reverse_field == Some(name))
                .then(|| json!({"op": "identity", "args": [{"field": name}]})),
                round_trip_critical: false,
                created_at: chrono::Utc::now(),
            }
        })
        .collect();
    app.state
        .repositories
        .sync_mapping_configurations
        .insert_new_version(&config, &mappings, &fields)
        .await?;
    Ok(())
}

async fn create_provider(
    app: &Router,
    cookie: &str,
    base_url: &str,
    sync_mode: &str,
    secret: &str,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/providers",
        Some(
            &json!({
                "name": format!("provider-{}", unique_suffix()),
                "provider_type": "netbox",
                "config": {
                    "base_url": base_url,
                    "api_token": "test-token",
                    "page_size": 100,
                    "sync_mode": sync_mode,
                    "webhook_secret": secret,
                    "webhook_object_types": [1]
                },
                "bootstrap": false
            })
            .to_string(),
        ),
        Some(cookie),
    )
    .await?;
    assert_eq!(status, axum::http::StatusCode::CREATED);
    let json: Value = serde_json::from_slice(&body)?;
    let id = json
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "provider id missing from response".to_string())?;
    Ok(Uuid::parse_str(id)?)
}

async fn process_outbox(
    app: &AuthedApp,
    limit: usize,
) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
    app.state
        .services
        .outbound_service
        .process_batch(limit)
        .await
        .map_err(|e| format!("process outbox: {e}").into())
}

/// Dispatch freshly captured changes into the queue. The worker loop in
/// `app/workers.rs` runs this call before draining, so a suite that only drains
/// the queue never sees a newly captured change.
async fn dispatch_captured(
    app: &AuthedApp,
    limit: usize,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    app.state
        .services
        .outbound_service
        .dispatch_capture_batch(limit)
        .await
        .map_err(|e| format!("dispatch capture batch: {e}"))?;
    Ok(())
}

async fn isolate_provider(
    pool: &sqlx::PgPool,
    provider_id: Uuid,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    sqlx::query(
        r#"
        UPDATE sync_provider
        SET is_enabled = (id = $1)
        WHERE provider_type = 'netbox'
        "#,
    )
    .bind(provider_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// The durable inventory domain of one transport. The shared writer lease is
/// keyed by it, not by the provider row id.
async fn provider_domain(
    pool: &sqlx::PgPool,
    provider: Uuid,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    Ok(
        sqlx::query_scalar("SELECT domain_id FROM sync_provider WHERE id=$1")
            .bind(provider)
            .fetch_one(pool)
            .await?,
    )
}

/// Hold the same `sync:domain:` lease the worker acquires, without changing the
/// legacy provider-keyed fixtures other tests still use.
async fn hold_domain_lease(
    app: &AuthedApp,
    provider: Uuid,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let domain = provider_domain(&app.state.db_pool, provider).await?;
    let owner = Uuid::now_v7().to_string();
    let mut redis = app.state.redis.clone();
    let acquired: Option<String> = redis::cmd("SET")
        .arg(format!("sync:domain:{domain}"))
        .arg(&owner)
        .arg("NX")
        .arg("EX")
        .arg(120)
        .query_async(&mut redis)
        .await?;
    assert_eq!(acquired.as_deref(), Some("OK"));
    Ok(owner)
}

async fn release_domain_lease(
    app: &AuthedApp,
    provider: Uuid,
    owner: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let domain = provider_domain(&app.state.db_pool, provider).await?;
    let mut redis = app.state.redis.clone();
    let released: i32 = redis::Script::new("if redis.call('GET',KEYS[1]) == ARGV[1] then return redis.call('DEL',KEYS[1]) else return 0 end")
        .key(format!("sync:domain:{domain}")).arg(owner).invoke_async(&mut redis).await?;
    assert_eq!(released, 1, "release only the lease this fixture owns");
    Ok(())
}

async fn hold_provider_lease(
    app: &AuthedApp,
    provider: Uuid,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let owner = Uuid::now_v7().to_string();
    let mut redis = app.state.redis.clone();
    let acquired: Option<String> = redis::cmd("SET")
        .arg(format!("sync:provider:{provider}"))
        .arg(&owner)
        .arg("NX")
        .arg("EX")
        .arg(120)
        .query_async(&mut redis)
        .await?;
    assert_eq!(acquired.as_deref(), Some("OK"));
    Ok(owner)
}

async fn release_provider_lease(
    app: &AuthedApp,
    provider: Uuid,
    owner: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut redis = app.state.redis.clone();
    let released: i32 = redis::Script::new("if redis.call('GET',KEYS[1]) == ARGV[1] then return redis.call('DEL',KEYS[1]) else return 0 end")
        .key(format!("sync:provider:{provider}")).arg(owner).invoke_async(&mut redis).await?;
    assert_eq!(released, 1, "release only the lease this fixture owns");
    Ok(())
}

async fn queue_site_event(
    app: &AuthedApp,
    provider: Uuid,
    operation: &str,
    local: Uuid,
    mut payload: Value,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    payload["local_id"] = json!(local);
    let event = OutboundEvent {
        id: Uuid::now_v7(),
        source_id: provider,
        resource_type: "dcim.sites".to_string(),
        operation: operation.to_string(),
        payload,
        status: OutboundEventStatus::Pending,
        attempts: 0,
        claim_id: None,
        claim_generation: 0,
        recovered: false,
        next_attempt_at: None,
        processed_at: None,
        correlation_id: None,
        last_error: None,
        created_at: chrono::Utc::now(),
    };
    app.state.services.outbound_service.enqueue(&event).await?;
    Ok(event.id)
}

async fn seed_site_binding(
    pool: &sqlx::PgPool,
    provider: Uuid,
    external: &str,
    local: Uuid,
    last_seen: Option<Uuid>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    sqlx::query("INSERT INTO sync_inventory_binding(domain_id,source_entity,external_id,target_entity,local_id,last_seen_job_id) VALUES ($1,'dcim.sites',$2,'piping.inventory.site',$3,$4)")
        .bind(provider).bind(external).bind(local).bind(last_seen).execute(pool).await?;
    Ok(())
}

async fn site_binding_count(
    pool: &sqlx::PgPool,
    provider: Uuid,
) -> Result<i64, Box<dyn std::error::Error + Send + Sync>> {
    Ok(sqlx::query_scalar("SELECT count(*) FROM sync_inventory_binding WHERE domain_id=$1 AND source_entity='dcim.sites' AND target_entity='piping.inventory.site'")
        .bind(provider).fetch_one(pool).await?)
}

async fn seed_tenant(
    pool: &sqlx::PgPool,
    name: &str,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    use piping_inventory_domain::inventory::application::mutation_context::{
        InternalMutationOrigin, InventoryMutationContext,
    };
    use piping_inventory_domain::inventory::infrastructure::persistence::repositories::write_transaction;

    let mut tx = pool.begin().await?;
    InventoryMutationContext::internal(InternalMutationOrigin::RestoreRun(Uuid::now_v7()))?
        .scope(write_transaction::initialize(&mut tx))
        .await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO tenancy_tenant (id,custom_field_data,name,slug,description,comments) \
         VALUES ($1,'{}',$2,$2,'','') RETURNING id",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

async fn seed_tenant_binding(
    pool: &sqlx::PgPool,
    domain_id: Uuid,
    external: &str,
    local: Uuid,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let entity = InventoryEntity::Tenant;
    sqlx::query("INSERT INTO sync_inventory_binding(domain_id,source_entity,external_id,target_entity,local_id) VALUES ($1,$2,$3,$4,$5)")
        .bind(domain_id).bind(entity.source_key()).bind(external).bind(entity.target_key())
        .bind(local).execute(pool).await?;
    Ok(())
}

async fn point_mock_site_at_tenant(
    app: &AuthedApp,
    site_id: i64,
    tenant_id: i64,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut sites = app.inbound_mock.state.sites.lock().await;
    let record = sites
        .iter_mut()
        .find(|record| record["id"] == site_id)
        .ok_or("mock site missing")?;
    record["tenant"] = json!({"id": tenant_id});
    Ok(())
}

/// A Site already synchronized with remote id 1: the local row, the exact
/// binding and the remote record. The ordinary edit below runs through the real
/// outbound path so the live state is initialized the way the capture owner
/// does it; a refused update acknowledges no field, so the state carries no
/// baseline. The delete arm therefore reaches the `state.fields.is_empty()` →
/// `baseline_unknown` hold, never the matched-baseline branch.
async fn bound_remote_site(
    app: &AuthedApp,
    netbox: &MockNetboxHandle,
    provider: Uuid,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let site = create_site(
        &app.router,
        &app.cookie,
        &format!("site-{}", unique_suffix()),
    )
    .await?;
    seed_site_binding(&app.state.db_pool, provider, "1", site, None).await?;
    netbox
        .put_site(1, &format!("remote-{}", unique_suffix()))
        .await;

    let (status, _) = request(
        &app.router,
        "PUT",
        &format!("/api/v1/inventory/sites/{site}"),
        Some(
            &json!({
                "name": format!("site-updated-{}", unique_suffix()),
                "status": "active"
            })
            .to_string(),
        ),
        Some(&app.cookie),
    )
    .await
    .expect("update site");
    assert_eq!(status, axum::http::StatusCode::OK);
    dispatch_captured(app, 10).await?;
    let _ = process_outbox(app, 10).await?;
    Ok(site)
}

/// The webhook secret of the provider these update fixtures create.
const UPDATE_FLOW_WEBHOOK_SECRET: &str = "netbox-secret";

/// A bidirectional Site provider whose remote is the local mock, with its
/// mapping seeded and every other NetBox provider disabled.
async fn update_flow_provider(
    app: &AuthedApp,
    netbox: &MockNetboxHandle,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    update_flow_provider_with_optional_mapping(app, netbox, None).await
}

async fn update_flow_provider_with_optional_mapping(
    app: &AuthedApp,
    netbox: &MockNetboxHandle,
    optional_reverse_field: Option<&str>,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let provider = create_provider(
        &app.router,
        &app.cookie,
        &netbox.base_url,
        "bidirectional",
        UPDATE_FLOW_WEBHOOK_SECRET,
    )
    .await?;
    isolate_provider(&app.state.db_pool, provider).await?;
    seed_site_mapping(app, provider, optional_reverse_field).await?;
    Ok(provider)
}

/// A Site synchronized through the inbound owner: the local row, its exact
/// binding and the acknowledged field baseline the outbound guard compares
/// against. The webhook payload's own field values are never the row's source;
/// the local row is created from the provider record.
async fn synchronized_remote_site(
    app: &AuthedApp,
    netbox: &MockNetboxHandle,
    provider: Uuid,
    remote_id: i64,
    name: &str,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    synchronized_remote_record(app, netbox, provider, site_record(remote_id, name)).await
}

/// Apply one exact remote representation through the inbound owner and return
/// the local row it bound.
async fn synchronized_remote_record(
    app: &AuthedApp,
    netbox: &MockNetboxHandle,
    provider: Uuid,
    record: Value,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let remote_id = record
        .get("id")
        .and_then(Value::as_i64)
        .ok_or("remote fixture identity")?;
    let name = record
        .get("name")
        .and_then(Value::as_str)
        .ok_or("remote fixture name")?
        .to_owned();
    netbox.put_site_record(remote_id, record).await;
    let payload = webhook_payload(
        "created",
        "dcim.site",
        Some(remote_id.to_string()),
        &format!("outbound-update-{}", unique_suffix()),
        Some(&name),
    );
    let (status, body) =
        send_signed_webhook(&app.router, provider, &payload, UPDATE_FLOW_WEBHOOK_SECRET).await?;
    assert_eq!(
        status,
        axum::http::StatusCode::ACCEPTED,
        "the inbound create must be accepted: {body}"
    );
    assert_eq!(body.get("status").and_then(Value::as_str), Some("applied"));
    Ok(sqlx::query_scalar(
        "SELECT local_id FROM sync_inventory_binding WHERE domain_id=$1 AND source_entity='dcim.sites' AND external_id=$2 AND target_entity='piping.inventory.site'",
    )
    .bind(provider)
    .bind(remote_id.to_string())
    .fetch_one(&app.state.db_pool)
    .await?)
}

/// The name the mock currently holds for one remote record.
async fn remote_name(netbox: &MockNetboxHandle, id: i64) -> Option<String> {
    netbox
        .site(id)
        .await
        .and_then(|site| site.get("name").and_then(Value::as_str).map(str::to_owned))
}

async fn live_generations(
    pool: &sqlx::PgPool,
    domain_id: Uuid,
    local_id: Uuid,
) -> Result<(i64, i64), Box<dyn std::error::Error + Send + Sync>> {
    let row = sqlx::query(
        "SELECT local_generation, acknowledged_generation FROM sync_live_state WHERE domain_id=$1 AND source_entity='dcim.sites' AND local_id=$2",
    )
    .bind(domain_id)
    .bind(local_id)
    .fetch_one(pool)
    .await?;
    Ok((
        row.try_get("local_generation")?,
        row.try_get("acknowledged_generation")?,
    ))
}

async fn live_conflict_reason(
    pool: &sqlx::PgPool,
    domain_id: Uuid,
    local_id: Uuid,
) -> Result<Option<String>, Box<dyn std::error::Error + Send + Sync>> {
    Ok(sqlx::query_scalar(
        "SELECT reason FROM sync_live_conflict WHERE domain_id=$1 AND source_entity='dcim.sites' AND local_id=$2 AND resolved_at IS NULL ORDER BY observation_revision DESC LIMIT 1",
    )
    .bind(domain_id)
    .bind(local_id)
    .fetch_optional(pool)
    .await?)
}

async fn outbox_event_state(
    pool: &sqlx::PgPool,
    event: Uuid,
) -> Result<(String, Option<String>), Box<dyn std::error::Error + Send + Sync>> {
    let row = sqlx::query("SELECT status, last_error FROM sync_outbound_event WHERE id=$1")
        .bind(event)
        .fetch_one(pool)
        .await?;
    Ok((row.try_get("status")?, row.try_get("last_error")?))
}

/// The durable attempt marker the worker persists on the exact claim, before it
/// sends the guarded request. Read-only: the fixture never writes it.
async fn site_update_attempt(
    pool: &sqlx::PgPool,
    source_id: Uuid,
) -> Result<Option<Value>, Box<dyn std::error::Error + Send + Sync>> {
    Ok(sqlx::query_scalar::<_, Option<Value>>(
        "SELECT payload->'site_update_attempt' FROM sync_outbound_event WHERE source_id=$1 AND resource_type='dcim.sites' AND lower(operation)='update' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(source_id)
    .fetch_one(pool)
    .await?)
}

/// One produced outbound update signal. The payload carries identity only: the
/// mapped body always comes from the local row.
fn outbound_update_event(
    provider: Uuid,
    local: Uuid,
    correlation_id: Option<&str>,
) -> OutboundEvent {
    OutboundEvent {
        id: Uuid::now_v7(),
        source_id: provider,
        resource_type: "dcim.sites".to_string(),
        operation: "update".to_string(),
        payload: json!({"local_id": local}),
        status: OutboundEventStatus::Pending,
        attempts: 0,
        claim_id: None,
        claim_generation: 0,
        recovered: false,
        next_attempt_at: None,
        processed_at: None,
        correlation_id: correlation_id.map(str::to_owned),
        last_error: None,
        created_at: chrono::Utc::now(),
    }
}

#[derive(Debug)]
struct OutboxRetryState {
    status: Option<String>,
    attempts: i32,
    terminal: bool,
    last_error: Option<String>,
}

/// Retry accounting of the latest event for one operation.
async fn outbox_retry_state(
    pool: &sqlx::PgPool,
    source_id: Uuid,
    operation: &str,
) -> Result<OutboxRetryState, Box<dyn std::error::Error + Send + Sync>> {
    let row = sqlx::query(
        r#"
        SELECT status, attempts, next_attempt_at IS NULL AS terminal, last_error
        FROM sync_outbound_event
        WHERE source_id = $1
          AND operation = $2
        ORDER BY created_at DESC
        LIMIT 1
        "#,
    )
    .bind(source_id)
    .bind(operation)
    .fetch_one(pool)
    .await?;
    Ok(OutboxRetryState {
        status: row.try_get("status")?,
        attempts: row.try_get("attempts")?,
        terminal: row.try_get("terminal")?,
        last_error: row.try_get("last_error")?,
    })
}

async fn create_site(
    app: &Router,
    cookie: &str,
    name: &str,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/inventory/sites",
        Some(
            &json!({
                "name": name,
                "status": "active"
            })
            .to_string(),
        ),
        Some(cookie),
    )
    .await?;
    assert_eq!(status, axum::http::StatusCode::CREATED);
    let json: Value = serde_json::from_slice(&body)?;
    let id = json
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "site id missing from response".to_string())?;
    Ok(Uuid::parse_str(id)?)
}

async fn send_signed_webhook(
    app: &Router,
    provider_id: Uuid,
    payload: &Value,
    secret: &str,
) -> Result<(axum::http::StatusCode, Value), Box<dyn std::error::Error + Send + Sync>> {
    let body = payload.to_string();
    let signature = sign_payload(body.as_bytes(), secret)?;
    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/v1/webhooks/netbox/{provider_id}"))
        .header("content-type", "application/json")
        .header("x-hook-signature", signature)
        .body(Body::from(body))?;
    let response = app.clone().oneshot(request).await?;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let body_json = serde_json::from_slice(&bytes)?;
    Ok((status, body_json))
}

fn webhook_payload(
    event: &str,
    model: &str,
    site_id: Option<String>,
    request_id: &str,
    name: Option<&str>,
) -> Value {
    let mut data = json!({
        "name": name.unwrap_or("site-from-webhook")
    });
    if let Some(site_id) = site_id {
        data["id"] = Value::String(site_id);
    }
    json!({
        "event": event,
        "timestamp": "2026-02-11T12:00:00Z",
        "object_type": model,
        "request": { "id": request_id },
        "data": data,
        "snapshots": {}
    })
}

async fn inventory_site_count(
    pool: &sqlx::PgPool,
) -> Result<i64, Box<dyn std::error::Error + Send + Sync>> {
    let row = sqlx::query("SELECT COUNT(*) AS count FROM dcim_site")
        .fetch_one(pool)
        .await?;
    Ok(row.try_get("count")?)
}

async fn outbox_count(
    pool: &sqlx::PgPool,
    source_id: Uuid,
    operation: &str,
    status: &str,
) -> Result<i64, Box<dyn std::error::Error + Send + Sync>> {
    let row = sqlx::query(
        r#"
        SELECT COUNT(*) AS count
        FROM sync_outbound_event
        WHERE source_id = $1
          AND operation = $2
          AND status = $3
        "#,
    )
    .bind(source_id)
    .bind(operation)
    .bind(status)
    .fetch_one(pool)
    .await?;
    Ok(row.try_get("count")?)
}

async fn outbox_count_any_status(
    pool: &sqlx::PgPool,
    source_id: Uuid,
) -> Result<i64, Box<dyn std::error::Error + Send + Sync>> {
    let row = sqlx::query(
        r#"
        SELECT COUNT(*) AS count
        FROM sync_outbound_event
        WHERE source_id = $1
        "#,
    )
    .bind(source_id)
    .fetch_one(pool)
    .await?;
    Ok(row.try_get("count")?)
}

async fn latest_outbox_status(
    pool: &sqlx::PgPool,
    source_id: Uuid,
    operation: &str,
) -> Result<Option<String>, Box<dyn std::error::Error + Send + Sync>> {
    let row = sqlx::query(
        r#"
        SELECT status
        FROM sync_outbound_event
        WHERE source_id = $1
          AND operation = $2
        ORDER BY created_at DESC
        LIMIT 1
        "#,
    )
    .bind(source_id)
    .bind(operation)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|row| row.try_get("status").ok()))
}

async fn force_next_attempt_now(
    pool: &sqlx::PgPool,
    source_id: Uuid,
    operation: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    sqlx::query(
        r#"
        UPDATE sync_outbound_event
        SET next_attempt_at = NOW()
        WHERE source_id = $1
          AND operation = $2
          AND status = 'failed'
        "#,
    )
    .bind(source_id)
    .bind(operation)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug)]
struct MockPatchAttempt {
    id: i64,
    if_match: Option<Vec<u8>>,
    body: Value,
}

#[derive(Clone, Default)]
struct MockNetboxState {
    sites: Arc<tokio::sync::Mutex<Vec<Value>>>,
    hardware: Arc<tokio::sync::Mutex<HashMap<(String, i64), Value>>>,
    /// Monotonic per-record validator version. The served `ETag` is
    /// `W/"<version>"`, matching NetBox's weak tag over `last_updated`.
    versions: Arc<tokio::sync::Mutex<HashMap<i64, u64>>>,
    last_patch: Arc<tokio::sync::Mutex<Option<MockPatchAttempt>>>,
    next_id: Arc<AtomicUsize>,
    post_count: Arc<AtomicUsize>,
    request_count: Arc<AtomicUsize>,
    patch_count: Arc<AtomicUsize>,
    delete_count: Arc<AtomicUsize>,
    fail_post_remaining: Arc<AtomicI32>,
    fail_after_create_remaining: Arc<AtomicI32>,
    pause_create_response: Arc<AtomicBool>,
    create_started: Arc<tokio::sync::Notify>,
    allow_create_response: Arc<tokio::sync::Notify>,
    fail_patch_remaining: Arc<AtomicI32>,
    precondition_failure_remaining: Arc<AtomicI32>,
    description_before_patch: Arc<tokio::sync::Mutex<Option<String>>>,
    /// The PATCH commits and then answers with a gateway error, as when a proxy
    /// loses the upstream response after the write reached NetBox.
    fail_patch_after_commit_remaining: Arc<AtomicI32>,
    /// The PATCH commits and then answers with a representation lacking comments.
    partial_patch_response_remaining: Arc<AtomicI32>,
    /// The PATCH commits and its answer is withheld until the test releases it,
    /// so a worker can be cancelled between the write and the response.
    pause_patch_response: Arc<AtomicBool>,
    patch_started: Arc<tokio::sync::Notify>,
    allow_patch_response: Arc<tokio::sync::Notify>,
    fail_delete_remaining: Arc<AtomicI32>,
    fail_detail_get_remaining: Arc<AtomicI32>,
}

/// The exact validator bytes NetBox serves for one record version.
fn site_validator(version: u64) -> String {
    format!("W/\"{version}\"")
}

struct MockNetboxHandle {
    base_url: String,
    state: MockNetboxState,
}

impl MockNetboxHandle {
    async fn put_hardware(&self, collection: &str, id: i64, record: Value) {
        self.state
            .hardware
            .lock()
            .await
            .insert((collection.to_string(), id), record);
    }

    async fn put_site(&self, id: i64, name: &str) {
        self.put_site_record(id, site_record(id, name)).await;
    }

    /// Replace the served representation with an exact record, as an external
    /// writer or a source that omits an optional field would.
    async fn put_site_record(&self, id: i64, record: Value) {
        {
            let mut sites = self.state.sites.lock().await;
            sites.retain(|site| site.get("id").and_then(Value::as_i64) != Some(id));
            sites.push(record);
        }
        // An out-of-band replacement is a new representation, so it gets a new
        // validator exactly like NetBox derives one from `last_updated`.
        self.bump_version(id).await;
    }

    async fn bump_version(&self, id: i64) -> u64 {
        let mut versions = self.state.versions.lock().await;
        let version = versions.entry(id).or_insert(0);
        *version += 1;
        *version
    }

    async fn version(&self, id: i64) -> u64 {
        *self.state.versions.lock().await.get(&id).unwrap_or(&0)
    }

    async fn site(&self, id: i64) -> Option<Value> {
        self.state
            .sites
            .lock()
            .await
            .iter()
            .find(|site| site["id"] == id)
            .cloned()
    }

    async fn last_patch(&self) -> Option<MockPatchAttempt> {
        self.state.last_patch.lock().await.take()
    }
}

/// One complete Site representation. NetBox returns every field, so the mapped
/// observation covers the whole record instead of a hand-picked subset.
fn site_record(id: i64, name: &str) -> Value {
    json!({
        "id": id, "name": name, "slug": name,
        "status": {"value": "active", "label": "Active"},
        "facility": "", "description": "", "physical_address": "",
        "shipping_address": "", "comments": "", "tenant": null,
        "owner": null, "group": null, "region": null,
        "latitude": null, "longitude": null, "time_zone": null, "tags": []
    })
}

async fn spawn_mock_netbox() -> Result<MockNetboxHandle, Box<dyn std::error::Error + Send + Sync>> {
    let state = MockNetboxState::default();
    let requests = state.request_count.clone();
    let app = Router::new()
        .route("/api/schema/", get(mock_schema))
        .route("/dcim/{collection}/{id}/", get(mock_get_hardware))
        .route("/api/dcim/{collection}/{id}/", get(mock_get_hardware))
        .route("/dcim/sites/", get(mock_list_sites).post(mock_create_site))
        .route(
            "/dcim/sites/{id}/",
            get(mock_get_site)
                .patch(mock_update_site)
                .delete(mock_delete_site),
        )
        .route(
            "/api/dcim/sites/",
            get(mock_list_sites).post(mock_create_site),
        )
        .route(
            "/api/dcim/sites/{id}/",
            get(mock_get_site)
                .patch(mock_update_site)
                .delete(mock_delete_site),
        )
        .with_state(state.clone())
        .layer(middleware::from_fn(move |req, next: middleware::Next| {
            requests.fetch_add(1, Ordering::SeqCst);
            next.run(req)
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        #[allow(
            clippy::expect_used,
            reason = "detached background task backing a test-only mock server; a serve failure has no caller left to propagate to, so panicking the task is the correct failure mode"
        )]
        axum::serve(listener, app).await.expect("serve mock netbox");
    });

    Ok(MockNetboxHandle {
        base_url: format!("http://{}", addr),
        state,
    })
}

async fn mock_schema() -> impl IntoResponse {
    let mut schema = json!({
        "openapi": "3.0.0",
        "paths": {
            "/api/dcim/sites/": {
                "get": {
                    "parameters": [
                        { "name": "limit", "in": "query", "schema": { "type": "integer" } },
                        { "name": "offset", "in": "query", "schema": { "type": "integer" } },
                        { "name": "ordering", "in": "query", "schema": { "type": "string" } },
                        { "name": "name", "in": "query", "schema": { "type": "string" } },
                        { "name": "slug", "in": "query", "schema": { "type": "string" } }
                    ],
                    "responses": {
                        "200": { "content": { "application/json": { "schema": { "$ref": "#/components/schemas/PaginatedSiteList" } } } }
                    }
                },
                "post": {
                    "requestBody": {
                        "content": {
                            "application/json": {
                                "schema": { "$ref": "#/components/schemas/SiteRequest" }
                            }
                        }
                    },
                    "responses": {
                        "201": { "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Site" } } } }
                    }
                }
            },
            "/api/dcim/sites/{id}/": {
                "get": {
                    "responses": { "200": { "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Site" } } } } }
                },
                "patch": {
                    "requestBody": {
                        "content": {
                            "application/json": {
                                "schema": { "$ref": "#/components/schemas/SiteRequest" }
                            }
                        }
                    },
                    "responses": {
                        "200": { "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Site" } } } }
                    }
                },
                "delete": {
                    "responses": { "204": { "description": "No content" } }
                }
            }
        },
        "components": {
            "schemas": {
                "Site": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "integer" },
                        "name": { "type": "string" },
                        "slug": { "type": "string" }
                    }
                },
                "SiteRequest": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "slug": { "type": "string" },
                        "status": { "type": "string" },
                        "description": { "type": "string" },
                        "comments": { "type": "string" },
                        "facility": { "type": "string" },
                        "time_zone": { "type": "string", "nullable": true }
                    }
                },
                "PaginatedSiteList": {
                    "type": "object",
                    "properties": {
                        "count": { "type": "integer" },
                        "results": {
                            "type": "array",
                            "items": { "$ref": "#/components/schemas/Site" }
                        }
                    }
                }
            }
        }
    });
    let paths = schema["paths"].as_object_mut().expect("fixture paths");
    for collection in ["manufacturers", "device-types", "interface-templates"] {
        for path in [
            format!("/api/dcim/{collection}/"),
            format!("/api/dcim/{collection}/{{id}}/"),
        ] {
            paths.insert(path, json!({"get":{"responses":{"200":{}}}}));
        }
    }
    Json(schema)
}

async fn mock_get_hardware(
    State(state): State<MockNetboxState>,
    Path(identity): Path<(String, i64)>,
) -> impl IntoResponse {
    let record = state.hardware.lock().await.get(&identity).cloned();
    match record {
        Some(record) => (axum::http::StatusCode::OK, Json(record)),
        None => (axum::http::StatusCode::NOT_FOUND, Json(Value::Null)),
    }
}

async fn mock_list_sites(
    State(state): State<MockNetboxState>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let sites = state.sites.lock().await;
    let mut results = sites.clone();
    if let Some(slug) = params.get("slug") {
        results.retain(|site| site.get("slug").and_then(Value::as_str) == Some(slug.as_str()));
    }
    if let Some(name) = params.get("name") {
        results.retain(|site| site.get("name").and_then(Value::as_str) == Some(name.as_str()));
    }
    Json(json!({
        "count": results.len(),
        "results": results,
        "next": null,
        "previous": null
    }))
}

async fn mock_get_site(
    State(state): State<MockNetboxState>,
    Path(id): Path<i64>,
) -> impl IntoResponse {
    if consume_failure(&state.fail_detail_get_remaining) {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "temporary detail read failure"})),
        )
            .into_response();
    }
    let sites = state.sites.lock().await;
    let version = *state.versions.lock().await.get(&id).unwrap_or(&0);
    match sites
        .iter()
        .find(|site| site.get("id").and_then(Value::as_i64) == Some(id))
    {
        Some(site) => ([(ETAG, site_validator(version))], Json(site.clone())).into_response(),
        None => (
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({"detail": "site not found"})),
        )
            .into_response(),
    }
}

async fn mock_create_site(
    State(state): State<MockNetboxState>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    if consume_failure(&state.fail_post_remaining) {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "temporary create failure"})),
        )
            .into_response();
    }
    state.post_count.fetch_add(1, Ordering::SeqCst);

    let mut site = payload.as_object().cloned().unwrap_or_default();
    let id = state.next_id.fetch_add(1, Ordering::SeqCst) as i64 + 1;
    site.insert("id".to_string(), json!(id));
    if !site.contains_key("slug") {
        let slug = site
            .get("name")
            .and_then(Value::as_str)
            .map(|name| name.to_ascii_lowercase().replace(' ', "-"))
            .unwrap_or_else(|| format!("site-{id}"));
        site.insert("slug".to_string(), json!(slug));
    }
    let value = Value::Object(site);
    state.sites.lock().await.push(value.clone());
    state.versions.lock().await.insert(id, 1);
    state.create_started.notify_one();
    if state.pause_create_response.load(Ordering::SeqCst) {
        state.allow_create_response.notified().await;
    }
    if consume_failure(&state.fail_after_create_remaining) {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"remote create committed before this response failure"})),
        )
            .into_response();
    }
    (axum::http::StatusCode::CREATED, Json(value)).into_response()
}

async fn mock_update_site(
    State(state): State<MockNetboxState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    state.patch_count.fetch_add(1, Ordering::SeqCst);
    let target_id: i64 = id.parse().unwrap_or_default();
    // The exact header bytes are kept: NetBox compares `If-Match` literally, so
    // a stripped weak prefix or missing quotes must not be normalized here.
    let if_match = headers.get(IF_MATCH).map(|value| value.as_bytes().to_vec());
    *state.last_patch.lock().await = Some(MockPatchAttempt {
        id: target_id,
        if_match: if_match.clone(),
        body: payload.clone(),
    });
    if consume_failure(&state.fail_patch_remaining) {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "temporary update failure"})),
        )
            .into_response();
    }
    if consume_failure(&state.precondition_failure_remaining) {
        // An independent writer replaced the record between the client's read
        // and this request.
        let version = {
            let mut versions = state.versions.lock().await;
            let version = versions.entry(target_id).or_insert(0);
            *version += 1;
            *version
        };
        return (
            axum::http::StatusCode::PRECONDITION_FAILED,
            [(ETAG, site_validator(version))],
            Json(json!({"detail": "precondition failed"})),
        )
            .into_response();
    }

    let mut sites = state.sites.lock().await;
    let Some(index) = sites
        .iter()
        .position(|site| site.get("id").and_then(Value::as_i64) == Some(target_id))
    else {
        return (
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({"error": "site not found"})),
        )
            .into_response();
    };
    let current_version = {
        let mut versions = state.versions.lock().await;
        let version = versions.entry(target_id).or_default();
        if let Some(description) = state.description_before_patch.lock().await.take() {
            sites[index]["description"] = json!(description);
            *version += 1;
        }
        *version
    };
    // A mismatched tag changes nothing and answers with the current validator.
    // A request without the header is the server's unguarded last-write-wins.
    if if_match
        .as_deref()
        .is_some_and(|value| value != site_validator(current_version).as_bytes())
    {
        return (
            axum::http::StatusCode::PRECONDITION_FAILED,
            [(ETAG, site_validator(current_version))],
            Json(json!({"detail": "precondition failed"})),
        )
            .into_response();
    }
    if state.pause_patch_response.load(Ordering::SeqCst) {
        drop(sites);
        state.patch_started.notify_one();
        state.allow_patch_response.notified().await;
        return axum::http::StatusCode::GATEWAY_TIMEOUT.into_response();
    }

    let mut merged = sites[index].clone();
    if let (Some(base), Some(incoming)) = (merged.as_object_mut(), payload.as_object()) {
        for (key, value) in incoming {
            base.insert(key.clone(), value.clone());
        }
    }
    sites[index] = merged.clone();
    drop(sites);
    let version = {
        let mut versions = state.versions.lock().await;
        let version = versions.entry(target_id).or_insert(0);
        *version += 1;
        *version
    };
    if consume_failure(&state.partial_patch_response_remaining) {
        if let Some(object) = merged.as_object_mut() {
            object.remove("comments");
        }
        return ([(ETAG, site_validator(version))], Json(merged)).into_response();
    }
    if consume_failure(&state.fail_patch_after_commit_remaining) {
        // The write is durable, but the caller cannot learn its outcome.
        return (
            axum::http::StatusCode::GATEWAY_TIMEOUT,
            Json(json!({"detail": "upstream response lost after write"})),
        )
            .into_response();
    }
    ([(ETAG, site_validator(version))], Json(merged)).into_response()
}

async fn mock_delete_site(
    State(state): State<MockNetboxState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if consume_failure(&state.fail_delete_remaining) {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "temporary delete failure"})),
        )
            .into_response();
    }
    state.delete_count.fetch_add(1, Ordering::SeqCst);
    let target_id: i64 = id.parse().unwrap_or_default();
    let mut sites = state.sites.lock().await;
    let before = sites.len();
    sites.retain(|site| site.get("id").and_then(Value::as_i64) != Some(target_id));
    if sites.len() == before {
        return (
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({"error": "site not found"})),
        )
            .into_response();
    }
    axum::http::StatusCode::NO_CONTENT.into_response()
}

fn consume_failure(counter: &Arc<AtomicI32>) -> bool {
    loop {
        let current = counter.load(Ordering::SeqCst);
        if current <= 0 {
            return false;
        }
        if counter
            .compare_exchange(current, current - 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return true;
        }
    }
}

fn sign_payload(
    payload: &[u8],
    secret: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let key = PKey::hmac(secret.as_bytes())?;
    let mut signer = Signer::new(MessageDigest::sha512(), &key)?;
    signer.update(payload)?;
    let signature = signer.sign_to_vec()?;
    Ok(signature
        .iter()
        .map(|byte| format!("{:02x}", byte))
        .collect())
}
