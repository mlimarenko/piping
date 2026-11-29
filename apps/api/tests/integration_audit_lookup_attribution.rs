//! PIP-667: the audit read must name the actor it already recorded, offer the
//! recorded actions as a filter, and keep every target name it shows behind the
//! authorization of that target's own read surface.
//!
//! Every case is `#[ignore]`, needs an owned PostgreSQL and Redis fixture, and
//! assumes the documented backend suite command (`--test-threads=1`). Policies
//! are authored through the public access-control API, so the request goes
//! through the same write-path validation as a human author.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::audit::domain::{AuditContext, AuditEvent, AuditOutcome};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// An active local user sharing the fixture admin's credential hash, so the
/// production login path issues its session cookie.
async fn seed_user(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let user = Uuid::now_v7();
    let username = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id,username,email,status,auth_source) \
         VALUES ($1,$2,$3,'active','local')",
    )
    .bind(user)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) \
         SELECT $1,c.password_hash,now() FROM auth_user_credential c \
         JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2",
    )
    .bind(user)
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    Ok((user, username))
}

async fn login(app: &Router, username: &str) -> TestResult<String> {
    common::login_and_get_cookie(app, username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| format!("login failed for {username}").into())
}

async fn create_policy(app: &Router, admin: &str, body: Value) -> TestResult<()> {
    let payload = serde_json::to_string(&body)?;
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        "/api/v1/admin/access-control/policies",
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if !status.is_success() {
        return Err(format!(
            "policy create answered {status}: {}",
            String::from_utf8_lossy(&bytes)
        )
        .into());
    }
    Ok(())
}

/// The audit read grant the collection gate requires: a global
/// `VIEW_AUDIT × AUDIT_EVENT` allow for this subject.
fn audit_grant(user: Uuid, name: &str) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": ["VIEW_AUDIT"],
        "resource_types": ["audit_event"],
        "resources": ["audit_event:*"],
        "subjects": [format!("user:{user}")],
        "enabled": true
    })
}

fn inventory_read(user: Uuid, name: &str) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": ["READ"],
        "resource_types": ["inventory"],
        "resources": ["*"],
        "subjects": [format!("user:{user}")],
        "enabled": true
    })
}

/// The exact decision the connection-config record routes apply.
fn config_read(user: Uuid, name: &str) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": ["READ"],
        "resource_types": ["config_context"],
        "resources": ["*"],
        "subjects": [format!("user:{user}")],
        "enabled": true
    })
}

async fn seed_site(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL piping.inventory_origin='native'")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO dcim_site (id, custom_field_data, name, slug, status, facility, \
         description, physical_address, shipping_address, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, 'active', '', '', '', '', '')",
    )
    .bind(id)
    .bind(&name)
    .bind(&name)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

async fn seed_config_record(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO connconf_record \
         (id, name, description, protocol, base_record_id, enabled, owner_user_id, params, \
          custom_field_data, created_at, updated_at) \
         VALUES ($1, $2, '', 'ssh', NULL, false, NULL, '{}'::jsonb, '{}'::jsonb, now(), now())",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok((id, name))
}

/// Record one event through the production recording path, so the persisted
/// context and the label snapshot are the ones the product writes.
async fn record_event(
    state: &piping_backend::app::AppState,
    event_type: &str,
    actor: Uuid,
    target_type: Option<&str>,
    target_id: Option<Uuid>,
) -> TestResult<Uuid> {
    let event = AuditEvent {
        id: Uuid::now_v7(),
        event_type: event_type.to_owned(),
        actor_id: Some(actor),
        actor_kind: "user".to_owned(),
        target_type: target_type.map(str::to_owned),
        target_id,
        metadata: json!({"summary": "pip667-audit-lookup"}),
        created_at: chrono::Utc::now(),
    }
    .with_context(AuditContext::api(AuditOutcome::Succeeded, None))?;
    let id = event.id;
    state.services.audit.record_event(event).await?;
    Ok(id)
}

async fn get_json(app: &Router, cookie: &str, path: &str) -> TestResult<Value> {
    let (status, bytes) =
        common::request_with_auth(app, "GET", path, None, Some(cookie), None).await?;
    if !status.is_success() {
        return Err(format!(
            "{path} answered {status}: {}",
            String::from_utf8_lossy(&bytes)
        )
        .into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

async fn get_status(app: &Router, cookie: &str, path: &str) -> TestResult<StatusCode> {
    let (status, _) = common::request_with_auth(app, "GET", path, None, Some(cookie), None).await?;
    Ok(status)
}

fn item_ids(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn strings(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

/// The actor options and action catalog are derived from the caller's visible
/// audit rows only: a principal seen only on a hidden inventory target is not
/// suggested, the recorded name is what the option shows, and the same recorded
/// `actor_id` actually filters the page and its total. The audit grant alone is
/// enough — there is no user-directory read behind either endpoint.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn actor_and_event_type_lookups_follow_visible_rows_and_actor_filter() -> TestResult {
    let harness = isolated_app::harness("pip667_audit_lookup", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let hidden_site = seed_site(&pool, &format!("pip667-hidden-{suffix}")).await?;
    let (reader, reader_name) = seed_user(&pool, "pip667-reader").await?;
    let (visible_actor, visible_actor_name) = seed_user(&pool, "pip667-visible-actor").await?;
    let (hidden_actor, hidden_actor_name) = seed_user(&pool, "pip667-hidden-actor").await?;
    let (no_audit, no_audit_name) = seed_user(&pool, "pip667-no-audit").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        audit_grant(reader, "pip667 audit read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_read(no_audit, "pip667 no-audit inventory"),
    )
    .await?;
    let cookie = login(&harness.app, &reader_name).await?;

    let hidden_type = format!("pip667.{suffix}.inventory.site");
    let visible_type = format!("pip667.{suffix}.identity.session");
    let hidden_event = record_event(
        &harness.state,
        &hidden_type,
        hidden_actor,
        Some("inventory:dcim.site"),
        Some(hidden_site),
    )
    .await?;
    let visible_event =
        record_event(&harness.state, &visible_type, visible_actor, None, None).await?;

    // The recorded principal and its channel are offered by name, and the option
    // id is the recorded actor id the page filter takes.
    let actors = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/actors?search={visible_actor_name}&limit=50"),
    )
    .await?;
    let items = actors["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(items.len(), 1, "one recorded principal for that name");
    assert_eq!(items[0]["id"], json!(visible_actor.to_string()));
    assert_eq!(items[0]["label"], json!(visible_actor_name));
    assert_eq!(items[0]["secondary"], json!("user"));

    // A principal seen only on a hidden inventory target is not suggested, even
    // by an exact name search.
    let hidden_actor_lookup = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/actors?search={hidden_actor_name}&limit=50"),
    )
    .await?;
    assert!(
        hidden_actor_lookup["items"]
            .as_array()
            .is_some_and(|items| items.is_empty())
    );
    let all_actors = get_json(&harness.app, &cookie, "/api/v1/audit/actors?limit=50").await?;
    let actor_ids = item_ids(&all_actors);
    assert!(actor_ids.contains(&visible_actor.to_string()));
    assert!(!actor_ids.contains(&hidden_actor.to_string()));

    // The recorded id actually filters the page and its total: the visible row
    // matches, the hidden-only principal matches nothing.
    let filtered = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?actor_id={visible_actor}&limit=100"),
    )
    .await?;
    assert_eq!(total(&filtered), 1);
    assert_eq!(item_ids(&filtered), vec![visible_event.to_string()]);
    let hidden_filtered = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?actor_id={hidden_actor}&limit=100"),
    )
    .await?;
    assert_eq!(total(&hidden_filtered), 0);
    assert!(item_ids(&hidden_filtered).is_empty());

    // The action catalog is the recorded set of the same visible rows, sorted.
    let types = get_json(&harness.app, &cookie, "/api/v1/audit/event-types").await?;
    let types = strings(&types);
    assert!(types.contains(&visible_type), "visible action is offered");
    assert!(!types.contains(&hidden_type), "hidden-only action is not");
    let mut sorted = types.clone();
    sorted.sort();
    assert_eq!(types, sorted, "the action catalog is sorted");
    assert!(!types.is_empty());

    // The hidden row stays invisible through its own id as well.
    assert_eq!(
        get_status(
            &harness.app,
            &cookie,
            &format!("/api/v1/audit/events/{hidden_event}")
        )
        .await?,
        StatusCode::NOT_FOUND
    );

    // No audit grant: both lookups answer 403 rather than an empty list.
    let no_audit_cookie = login(&harness.app, &no_audit_name).await?;
    for path in ["/api/v1/audit/actors", "/api/v1/audit/event-types"] {
        assert_eq!(
            get_status(&harness.app, &no_audit_cookie, path).await?,
            StatusCode::FORBIDDEN,
            "{path} requires the audit read"
        );
    }

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A recorded connection-config record target is a config-context read, not an
/// inventory row and not an audit fact: its name, its actor and its action stay
/// out of every audit answer until the caller holds the exact guard the record
/// routes apply. Stored event context is never rewritten by a read.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn config_record_targets_require_the_config_read_guard() -> TestResult {
    let harness = isolated_app::harness("pip667_audit_config", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (record, record_name) = seed_config_record(&pool, "pip667-record").await?;
    let (reader, reader_name) = seed_user(&pool, "pip667-config-reader").await?;
    let (actor, actor_name) = seed_user(&pool, "pip667-record-actor").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        audit_grant(reader, "pip667 config audit"),
    )
    .await?;
    let cookie = login(&harness.app, &reader_name).await?;

    let event_type = "secrets.resolve";
    let event = record_event(
        &harness.state,
        event_type,
        actor,
        Some("connection_config:record"),
        Some(record),
    )
    .await?;
    let stored_before: Value = sqlx::query_scalar("SELECT metadata FROM audit_event WHERE id=$1")
        .bind(event)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        stored_before["audit_context"]["display"]["target"],
        json!(record_name),
        "the recorded snapshot captured the record name"
    );

    // Without the config read the collection must not reveal the record through
    // a q match, the target lookup, the actor lookup, the action catalog or a
    // direct read — nor count it.
    let hidden_q = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?q={record_name}&limit=100"),
    )
    .await?;
    assert_eq!(total(&hidden_q), 0);
    assert!(item_ids(&hidden_q).is_empty());
    let hidden_type = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?event_type={event_type}&limit=100"),
    )
    .await?;
    assert_eq!(total(&hidden_type), 0);
    let hidden_targets = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/targets?search={record_name}&limit=50"),
    )
    .await?;
    assert!(
        hidden_targets["items"]
            .as_array()
            .is_some_and(|items| items.is_empty())
    );
    let hidden_actor = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/actors?search={actor_name}&limit=50"),
    )
    .await?;
    assert!(
        hidden_actor["items"]
            .as_array()
            .is_some_and(|items| items.is_empty())
    );
    let hidden_types = get_json(&harness.app, &cookie, "/api/v1/audit/event-types").await?;
    assert!(!strings(&hidden_types).contains(&event_type.to_string()));
    assert_eq!(
        get_status(
            &harness.app,
            &cookie,
            &format!("/api/v1/audit/events/{event}")
        )
        .await?,
        StatusCode::NOT_FOUND
    );

    // The exact guard the record routes use restores every projection, with the
    // record's own name as the target label.
    create_policy(
        &harness.app,
        &harness.cookie,
        config_read(reader, "pip667 config read"),
    )
    .await?;
    let visible_q = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?q={record_name}&limit=100"),
    )
    .await?;
    assert_eq!(total(&visible_q), 1);
    assert_eq!(item_ids(&visible_q), vec![event.to_string()]);
    let visible_targets = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/targets?search={record_name}&limit=50"),
    )
    .await?;
    let target_ids = item_ids(&visible_targets);
    assert_eq!(target_ids, vec![record.to_string()]);
    assert_eq!(
        visible_targets["items"][0]["label"],
        json!(record_name),
        "the record name is the recorded target label"
    );
    let visible_actor = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/actors?search={actor_name}&limit=50"),
    )
    .await?;
    assert_eq!(item_ids(&visible_actor), vec![actor.to_string()]);
    let visible_types = get_json(&harness.app, &cookie, "/api/v1/audit/event-types").await?;
    assert!(strings(&visible_types).contains(&event_type.to_string()));
    let detail = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events/{event}"),
    )
    .await?;
    assert_eq!(detail["target"]["id"], json!(record.to_string()));
    assert_eq!(detail["target"]["label"], json!(record_name));

    // Reads never rewrite the immutable event-time context.
    let stored_after: Value = sqlx::query_scalar("SELECT metadata FROM audit_event WHERE id=$1")
        .bind(event)
        .fetch_one(&pool)
        .await?;
    assert_eq!(stored_before, stored_after);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A session transition records the request principal the caller actually
/// supplies — including its authentication channel — and keeps a genuine system
/// cause unattributed instead of promoting the known session owner to actor.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn session_lifecycle_keeps_request_actor_and_system_causes_unattributed() -> TestResult {
    let harness = isolated_app::harness("pip667_audit_lifecycle", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (owner, _) = seed_user(&pool, "pip667-session-owner").await?;
    let (actor, _) = seed_user(&pool, "pip667-session-actor").await?;
    assert_ne!(
        owner, actor,
        "the recorded actor is the request principal, not the session owner"
    );
    let service =
        piping_backend::api::connections_helpers::build_connection_service(&harness.state)?;

    let activated = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO connections_session (id, target_id, user_id, protocol) \
         VALUES ($1,$2,$3,'ssh')",
    )
    .bind(activated)
    .bind(Uuid::now_v7())
    .bind(owner)
    .execute(&pool)
    .await?;
    let request_id = Uuid::now_v7();
    service
        .mark_session_active(
            activated,
            Some((actor, "api_token")),
            Some(&request_id.to_string()),
        )
        .await?;
    let (event_actor, event_kind, metadata): (Option<Uuid>, String, Value) = sqlx::query_as(
        "SELECT actor_id, actor_kind, metadata FROM audit_event \
         WHERE target_id=$1 AND event_type='connection.session.activated' LIMIT 1",
    )
    .bind(activated)
    .fetch_one(&pool)
    .await?;
    assert_eq!(event_actor, Some(actor));
    assert_eq!(event_kind, "api_token");
    assert_eq!(metadata["session_owner_id"], json!(owner.to_string()));
    assert_eq!(
        metadata["audit_context"]["correlation"]["request_id"],
        json!(request_id.to_string())
    );

    let failed = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO connections_session (id, target_id, user_id, protocol) \
         VALUES ($1,$2,$3,'ssh')",
    )
    .bind(failed)
    .bind(Uuid::now_v7())
    .bind(owner)
    .execute(&pool)
    .await?;
    service
        .mark_session_failed(failed, None, None, Some("proxy_connect_failed"))
        .await?;
    let (event_actor, event_kind, metadata): (Option<Uuid>, String, Value) = sqlx::query_as(
        "SELECT actor_id, actor_kind, metadata FROM audit_event \
         WHERE target_id=$1 AND event_type='connection.session.failed' LIMIT 1",
    )
    .bind(failed)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        event_actor, None,
        "a proxy failure is not the owner's action"
    );
    assert_eq!(event_kind, "system");
    assert_eq!(metadata["session_owner_id"], json!(owner.to_string()));
    assert_eq!(metadata["reason"], json!("proxy_connect_failed"));

    isolated_app::shutdown(harness).await?;
    Ok(())
}
