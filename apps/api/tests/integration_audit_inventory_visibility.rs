//! PIP-368: a public audit read must not disclose the identity of an inventory
//! or connection-target row the caller may not read — not through the page, its
//! total, its search matches, the target lookup or a direct read.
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
use piping_inventory_domain::secrets::application::consumer_type::{
    FHRP_AUTH_KEY_FIELD, INVENTORY_FHRP_GROUP_CONSUMER_TYPE,
};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// An active local user sharing the fixture admin's credential hash, so the
/// production login path issues its session cookie.
async fn seed_restricted_user(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let user = Uuid::now_v7();
    let username = format!("{prefix}-user-{}", unique_suffix());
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

async fn create_policy(app: &Router, admin: &str, body: Value) -> TestResult<Uuid> {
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
    let value: Value = serde_json::from_slice(&bytes)?;
    let id = value["id"].as_str().ok_or("created policy id")?;
    Ok(Uuid::parse_str(id)?)
}

async fn update_policy(app: &Router, admin: &str, id: Uuid, body: Value) -> TestResult {
    let payload = serde_json::to_string(&body)?;
    let (status, bytes) = common::request_with_auth(
        app,
        "PUT",
        &format!("/api/v1/admin/access-control/policies/{id}"),
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if !status.is_success() {
        return Err(format!(
            "policy update answered {status}: {}",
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

fn connection_target_read(user: Uuid, name: &str, role_id: Uuid) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": ["READ"],
        "resource_types": ["connection_target"],
        "resources": ["*"],
        "constraints": {"attributes": {"role_id": role_id.to_string()}},
        "subjects": [format!("user:{user}")],
        "enabled": true
    })
}

async fn seed_site(pool: &sqlx::PgPool, prefix: &str, status: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_site (id, custom_field_data, name, slug, status, facility, \
         description, physical_address, shipping_address, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, $4, '', '', '', '', '')",
    )
    .bind(id)
    .bind(&name)
    .bind(&name)
    .bind(status)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_device_role(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let role_id = Uuid::now_v7();
    let name = format!("{prefix}-role-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_devicerole (id, custom_field_data, name, slug, color, vm_role, \
         description, level, lft, rght, tree_id, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, '9e9e9e', false, '', 0, 0, 0, 0, '')",
    )
    .bind(role_id)
    .bind(&name)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(role_id)
}

/// The FHRP group the auth-key reveal event targets. The reveal route itself
/// requires Inventory read and secret access, so a denied reader can only ever
/// observe the recorded event, never produce it.
async fn seed_fhrp_group(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO ipam_fhrpgroup (id, custom_field_data, group_id, name, protocol, \
         description, comments) VALUES ($1, '{}'::jsonb, $2, $3, 'vrrp', '', '')",
    )
    .bind(id)
    .bind(368_i16)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A transport whose persisted domain is not its provider ID.
async fn seed_sync_source(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, Uuid)> {
    let provider = Uuid::now_v7();
    let domain = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        r#"
        WITH domain AS (
            INSERT INTO sync_domain (id, name) VALUES ($1, $2) RETURNING id
        ), source_identity AS (
            INSERT INTO service_principal (name, slug, description, kind, owner_domain_id)
            SELECT left($2, 150) || ' [' || replace($1::uuid::text, '-', '') || ']',
                   'sync-' || replace($1::uuid::text, '-', ''),
                   'Inventory source principal for sync domain ' || $1::uuid::text,
                   'inventory_source', domain.id
              FROM domain
            RETURNING id
        )
        INSERT INTO sync_provider
            (id, domain_id, name, provider_type, config, is_enabled, service_principal_id)
        SELECT $3, $1, $2, 'netbox', '{}'::jsonb, true, source_identity.id
          FROM source_identity
        "#,
    )
    .bind(domain)
    .bind(&name)
    .bind(provider)
    .execute(pool)
    .await?;
    Ok((provider, domain))
}

/// One completed run of a seeded transport, persisted in `sync_job`.
async fn seed_sync_job(pool: &sqlx::PgPool, provider: Uuid) -> TestResult<Uuid> {
    let job = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO sync_job(id,provider_id,mapping_version,status,started_at,finished_at,stats) \
         VALUES ($1,$2,$3,'completed',now(),now(),$4)",
    )
    .bind(job)
    .bind(provider)
    .bind("00000000-0000-0000-0000-000000000001:1")
    .bind(json!({
        "extracted": 4,
        "committed": 4,
        "origin": {"kind": "offline_transfer"},
    }))
    .execute(pool)
    .await?;
    Ok(job)
}

/// One synthetic schedule and completed occurrence of a seeded transport, so
/// the schedule detail can name the job the worker would have recorded.
async fn seed_pull_schedule(
    pool: &sqlx::PgPool,
    provider: Uuid,
    job: Uuid,
    principal_user: Uuid,
) -> TestResult<Uuid> {
    let schedule = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO sync_pull_schedule (id, provider_id, mapping_logical_id, mapping_version_id, \
         principal_method, principal_user_id, cron_expression, timezone, next_run_at) \
         VALUES ($1,$2,$3,1,'session',$4,'* * * * *','UTC',now())",
    )
    .bind(schedule)
    .bind(provider)
    .bind(Uuid::now_v7())
    .bind(principal_user)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO sync_pull_schedule_occurrence \
         (schedule_id, scheduled_for, status, job_id, result_code) \
         VALUES ($1,$2,'completed',$3,'ok')",
    )
    .bind(schedule)
    .bind(chrono::Utc::now())
    .bind(job)
    .execute(pool)
    .await?;
    Ok(schedule)
}

/// Record one event through the production recording path, so the persisted
/// context and the label snapshot are the ones the product writes.
async fn record_event(
    state: &piping_backend::app::AppState,
    event_type: &str,
    target_type: Option<&str>,
    target_id: Option<Uuid>,
) -> TestResult<Uuid> {
    let event = AuditEvent {
        id: Uuid::now_v7(),
        event_type: event_type.to_owned(),
        actor_id: None,
        actor_kind: "system".to_owned(),
        target_type: target_type.map(str::to_owned),
        target_id,
        metadata: json!({"summary": "pip368-audit-visibility"}),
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

/// Assert a read is refused without naming the run or carrying any job payload.
async fn assert_refused_get(
    app: &Router,
    cookie: &str,
    path: &str,
    forbidden_id: Uuid,
) -> TestResult {
    let (status, bytes) =
        common::request_with_auth(app, "GET", path, None, Some(cookie), None).await?;
    let body = String::from_utf8_lossy(&bytes);
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "{path} must be refused: {body}"
    );
    assert!(
        !body.contains(&forbidden_id.to_string()),
        "{path} leaked the job ID: {body}"
    );
    for field in [
        "\"total\"",
        "\"items\"",
        "\"latest_job\"",
        "\"provider_enabled\"",
        "\"resources\"",
        "\"stats\"",
        "\"extracted\"",
        "\"committed\"",
        "\"coverage\"",
        "\"census\"",
        "\"occurrences\"",
        "\"job_id\"",
    ] {
        assert!(!body.contains(field), "{path} leaked field {field}: {body}");
    }
    Ok(())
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

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn pull_audit_receipt_requires_sync_job_read() -> TestResult {
    let harness = isolated_app::harness("pip756_pull_audit", 15).await?;
    let (user, name) = seed_restricted_user(&harness.state.db_pool, "pip756-pull-audit").await?;
    let (provider, _) = seed_sync_source(&harness.state.db_pool, "pip756-pull-audit").await?;
    let job = seed_sync_job(&harness.state.db_pool, provider).await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        audit_grant(user, "PIP-756 audit read"),
    )
    .await?;
    let mut source_read = inventory_read(user, "PIP-756 exact source read");
    source_read["resources"] = json!([format!("inventory:source:{provider}")]);
    create_policy(&harness.app, &harness.cookie, source_read).await?;
    let cookie = login(&harness.app, &name).await?;
    let event = record_event(
        &harness.state,
        "sync.pull.completed",
        Some("sync_job"),
        Some(job),
    )
    .await?;

    let list = format!("/api/v1/audit/events?q={job}&event_type=sync.pull.completed&limit=1");
    let lookup = format!("/api/v1/audit/targets?search={job}&limit=1");
    let detail = format!("/api/v1/audit/events/{event}");
    assert_eq!(total(&get_json(&harness.app, &cookie, &list).await?), 0);
    assert_eq!(
        get_json(&harness.app, &cookie, &lookup).await?["items"],
        json!([])
    );
    assert_eq!(
        get_status(&harness.app, &cookie, &detail).await?,
        StatusCode::NOT_FOUND
    );

    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_read(user, "PIP-756 sync job read"),
    )
    .await?;
    let page = get_json(&harness.app, &cookie, &list).await?;
    assert_eq!(total(&page), 1);
    assert_eq!(item_ids(&page), vec![event.to_string()]);
    assert_eq!(
        get_json(&harness.app, &cookie, &lookup).await?["items"][0]["id"],
        json!(job)
    );
    let result = get_json(&harness.app, &cookie, &detail).await?;
    assert_eq!(result["target"]["id"], json!(job));
    isolated_app::shutdown(harness).await
}

/// A broad Inventory read narrowed by a typed deny on one object class and
/// status: the hidden site's events leave the page, its total, the search
/// matches, the target lookup and the direct read, while the allowed site and a
/// non-inventory event stay.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn typed_inventory_deny_scopes_page_totals_search_lookup_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_audit_visibility", 15).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let allowed_site =
        seed_site(&pool, &format!("pip368-audit-allowed-{suffix}"), "active").await?;
    let denied_site = seed_site(&pool, &format!("pip368-audit-denied-{suffix}"), "planned").await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-audit").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        audit_grant(user, "pip368 audit read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_read(user, "pip368 inventory read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": "pip368 typed inventory deny",
            "effect": "deny",
            "actions": ["READ"],
            "resource_types": ["inventory"],
            "constraints": {"attributes": {"object_type": "dcim.site", "status": "planned"}},
            "subjects": [format!("user:{user}")],
            "resources": [],
            "enabled": true
        }),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let site_type = format!("pip368.{suffix}.inventory.site");
    let user_type = format!("pip368.{suffix}.identity.user");
    let allowed_event = record_event(
        &harness.state,
        &site_type,
        Some("inventory:dcim.site"),
        Some(allowed_site),
    )
    .await?;
    let denied_event = record_event(
        &harness.state,
        &site_type,
        Some("inventory:dcim.site"),
        Some(denied_site),
    )
    .await?;
    let other_event = record_event(&harness.state, &user_type, Some("user"), Some(user)).await?;

    let filtered = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?event_type={site_type}&limit=100"),
    )
    .await?;
    assert_eq!(total(&filtered), 1, "one allowed site event of two");
    assert!(item_ids(&filtered).contains(&allowed_event.to_string()));
    assert!(!item_ids(&filtered).contains(&denied_event.to_string()));

    // Pagination divides the same visible candidate set; the hidden row is not
    // skipped or counted between the pages.
    let first_page = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?event_type={site_type}&limit=1&offset=0"),
    )
    .await?;
    let second_page = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?event_type={site_type}&limit=1&offset=1"),
    )
    .await?;
    assert_eq!(total(&first_page), 1);
    assert_eq!(total(&second_page), 1);
    assert_eq!(item_ids(&first_page), vec![allowed_event.to_string()]);
    assert!(item_ids(&second_page).is_empty());

    for hidden in [denied_event.to_string(), denied_site.to_string()] {
        let searched = get_json(
            &harness.app,
            &cookie,
            &format!("/api/v1/audit/events?q={hidden}&limit=100"),
        )
        .await?;
        assert_eq!(total(&searched), 0, "hidden target must not match search");
        assert!(item_ids(&searched).is_empty());
    }
    let visible_search = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?q={allowed_site}&limit=100"),
    )
    .await?;
    assert_eq!(total(&visible_search), 1);

    let lookup = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/targets?target_type=inventory:dcim.site&limit=50"),
    )
    .await?;
    let lookup_ids: Vec<String> = lookup["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    assert!(lookup_ids.contains(&allowed_site.to_string()));
    assert!(!lookup_ids.contains(&denied_site.to_string()));
    let searched_lookup = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/targets?search={denied_site}&limit=50"),
    )
    .await?;
    assert!(
        searched_lookup["items"]
            .as_array()
            .is_some_and(|items| items.is_empty())
    );

    assert_eq!(
        get_status(
            &harness.app,
            &cookie,
            &format!("/api/v1/audit/events/{denied_event}")
        )
        .await?,
        StatusCode::NOT_FOUND
    );
    let allowed_detail = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events/{allowed_event}"),
    )
    .await?;
    assert_eq!(
        allowed_detail["target"]["id"],
        json!(allowed_site.to_string())
    );
    let other_detail = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events/{other_event}"),
    )
    .await?;
    assert_eq!(other_detail["target"]["id"], json!(user.to_string()));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Without any Inventory read grant an audit-only reader keeps the
/// non-inventory compliance events and loses every inventory-derived event,
/// without the collection being refused outright.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn audit_only_reader_keeps_noninventory_events_only() -> TestResult {
    let harness = isolated_app::harness("pip368_audit_visibility", 15).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let site = seed_site(&pool, &format!("pip368-audit-scoped-{suffix}"), "active").await?;
    let (device, device_name) = common::seed_device(&pool, "pip368-audit-host").await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-audit-only").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        audit_grant(user, "pip368 audit only"),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let site_type = format!("pip368.{suffix}.inventory.site");
    let device_type = format!("pip368.{suffix}.inventory.device");
    let other_type = format!("pip368.{suffix}.identity.user");
    let system_type = format!("pip368.{suffix}.system");
    let site_event = record_event(
        &harness.state,
        &site_type,
        Some("inventory:dcim.site"),
        Some(site),
    )
    .await?;
    let device_event =
        record_event(&harness.state, &device_type, Some("device"), Some(device)).await?;
    let deleted_event = record_event(
        &harness.state,
        &site_type,
        Some("inventory:dcim.site"),
        Some(Uuid::now_v7()),
    )
    .await?;
    let other_event = record_event(&harness.state, &other_type, Some("user"), Some(user)).await?;
    // A target-less system event has no inventory identity to hide; the scope
    // must not swallow it through SQL three-valued logic.
    let system_event = record_event(&harness.state, &system_type, None, None).await?;

    for (event_type, expected) in [
        (site_type.as_str(), 0_u64),
        (device_type.as_str(), 0),
        (other_type.as_str(), 1),
        (system_type.as_str(), 1),
    ] {
        let body = get_json(
            &harness.app,
            &cookie,
            &format!("/api/v1/audit/events?event_type={event_type}&limit=100"),
        )
        .await?;
        assert_eq!(total(&body), expected, "event_type={event_type}");
    }
    let other_page = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?event_type={other_type}&limit=100"),
    )
    .await?;
    assert_eq!(item_ids(&other_page), vec![other_event.to_string()]);

    for event in [site_event, device_event, deleted_event] {
        assert_eq!(
            get_status(
                &harness.app,
                &cookie,
                &format!("/api/v1/audit/events/{event}")
            )
            .await?,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        get_status(
            &harness.app,
            &cookie,
            &format!("/api/v1/audit/events/{other_event}")
        )
        .await?,
        StatusCode::OK
    );
    assert_eq!(
        get_status(
            &harness.app,
            &cookie,
            &format!("/api/v1/audit/events/{system_event}")
        )
        .await?,
        StatusCode::OK
    );

    let device_search = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?q={device_name}&limit=100"),
    )
    .await?;
    assert_eq!(total(&device_search), 0);
    let device_lookup = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/targets?search={device_name}&limit=50"),
    )
    .await?;
    assert!(
        device_lookup["items"]
            .as_array()
            .is_some_and(|items| items.is_empty())
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// An unrestricted audit reader keeps the historical event of a target row that
/// no longer exists: nothing about its authority depends on the row surviving.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn unrestricted_reader_retains_deleted_target_history() -> TestResult {
    let harness = isolated_app::harness("pip368_audit_visibility", 15).await?;
    let suffix = unique_suffix();
    let deleted_site = Uuid::now_v7();
    let event_type = format!("pip368.{suffix}.inventory.site.deleted");
    let event = record_event(
        &harness.state,
        &event_type,
        Some("inventory:dcim.site"),
        Some(deleted_site),
    )
    .await?;

    let page = get_json(
        &harness.app,
        &harness.cookie,
        &format!("/api/v1/audit/events?event_type={event_type}&limit=100"),
    )
    .await?;
    assert_eq!(total(&page), 1);
    assert_eq!(item_ids(&page), vec![event.to_string()]);
    let detail = get_json(
        &harness.app,
        &harness.cookie,
        &format!("/api/v1/audit/events/{event}"),
    )
    .await?;
    assert_eq!(detail["target"]["id"], json!(deleted_site.to_string()));
    let lookup = get_json(
        &harness.app,
        &harness.cookie,
        &format!("/api/v1/audit/targets?search={deleted_site}&limit=50"),
    )
    .await?;
    assert_eq!(lookup["items"].as_array().map(Vec::len), Some(1));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A connected host event follows the connection-target boundary as well: the
/// device and its session event are hidden while the caller's connection-target
/// read names another role, and appear once it names the host's role.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn connection_target_and_session_events_follow_connection_target_scope() -> TestResult {
    let harness = isolated_app::harness("pip368_audit_visibility", 15).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let (device, device_name) = common::seed_device(&pool, "pip368-audit-ct").await?;
    let device_role: Uuid = sqlx::query_scalar("SELECT role_id FROM dcim_device WHERE id=$1")
        .bind(device)
        .fetch_one(&pool)
        .await?;
    let other_role = seed_device_role(&pool, "pip368-audit-ct").await?;
    let admin_id: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username=$1")
        .bind(TEST_ADMIN_USERNAME)
        .fetch_one(&pool)
        .await?;
    let session = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO connections_session (id, target_id, user_id, protocol) \
         VALUES ($1,$2,$3,'ssh')",
    )
    .bind(session)
    .bind(device)
    .bind(admin_id)
    .execute(&pool)
    .await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-audit-ct").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        audit_grant(user, "pip368 audit read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_read(user, "pip368 inventory read"),
    )
    .await?;
    let policy = create_policy(
        &harness.app,
        &harness.cookie,
        connection_target_read(user, "pip368 host read", other_role),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let device_type = format!("pip368.{suffix}.inventory.device");
    let session_type = format!("pip368.{suffix}.connection.session");
    let device_event = record_event(
        &harness.state,
        &device_type,
        Some("inventory:dcim.device"),
        Some(device),
    )
    .await?;
    let session_event = record_event(
        &harness.state,
        &session_type,
        Some("connection_session"),
        Some(session),
    )
    .await?;

    // The host's role is outside the connection-target constraint: the device
    // and its session are not visible even though Inventory read allows them.
    for event_type in [device_type.as_str(), session_type.as_str()] {
        let page = get_json(
            &harness.app,
            &cookie,
            &format!("/api/v1/audit/events?event_type={event_type}&limit=100"),
        )
        .await?;
        assert_eq!(total(&page), 0, "event_type={event_type}");
    }
    for event in [device_event, session_event] {
        assert_eq!(
            get_status(
                &harness.app,
                &cookie,
                &format!("/api/v1/audit/events/{event}")
            )
            .await?,
            StatusCode::NOT_FOUND
        );
    }
    let hidden_search = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?q={device_name}&limit=100"),
    )
    .await?;
    assert_eq!(total(&hidden_search), 0);

    // Name the host's own role: both projections become visible.
    update_policy(
        &harness.app,
        &harness.cookie,
        policy,
        connection_target_read(user, "pip368 host read", device_role),
    )
    .await?;
    let device_page = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?event_type={device_type}&limit=100"),
    )
    .await?;
    assert_eq!(total(&device_page), 1);
    assert_eq!(item_ids(&device_page), vec![device_event.to_string()]);
    let session_page = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?event_type={session_type}&limit=100"),
    )
    .await?;
    assert_eq!(total(&session_page), 1);
    assert_eq!(item_ids(&session_page), vec![session_event.to_string()]);
    let device_detail = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events/{device_event}"),
    )
    .await?;
    assert_eq!(device_detail["target"]["label"], json!(device_name));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The FHRP auth-key reveal records the secret-field consumer type of an
/// `ipam_fhrpgroup` row as its target. A reader denied that row must not learn
/// the target id from the page, the search, the target lookup or a direct read;
/// an unrestricted reader keeps the historical event, and a typed deny on the
/// group class hides it again.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn fhrp_auth_key_reveal_target_is_scoped_by_inventory() -> TestResult {
    let harness = isolated_app::harness("pip368_audit_visibility", 15).await?;
    let pool = harness.state.db_pool.clone();
    let group = seed_fhrp_group(&pool, "pip368-audit-fhrp").await?;
    let (audit_only, audit_only_name) = seed_restricted_user(&pool, "pip368-audit-fhrp").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        audit_grant(audit_only, "pip368 fhrp audit"),
    )
    .await?;

    // The exact shape the reveal emitter writes, recorded through the
    // production recording path.
    let event = AuditEvent {
        id: Uuid::now_v7(),
        event_type: "inventory.fhrp_group.auth_key.reveal".to_owned(),
        actor_id: Some(audit_only),
        actor_kind: "user".to_owned(),
        target_type: Some(INVENTORY_FHRP_GROUP_CONSUMER_TYPE.to_owned()),
        target_id: Some(group),
        metadata: json!({ "field_key": FHRP_AUTH_KEY_FIELD }),
        created_at: chrono::Utc::now(),
    }
    .with_context(AuditContext::api(AuditOutcome::Succeeded, None))?;
    let event_id = event.id;
    harness.state.services.audit.record_event(event).await?;

    // Denied Inventory: no page, search, lookup or direct read names the group.
    let audit_only_cookie = login(&harness.app, &audit_only_name).await?;
    let hidden_page = get_json(
        &harness.app,
        &audit_only_cookie,
        &format!("/api/v1/audit/events?q={group}&limit=100"),
    )
    .await?;
    assert_eq!(total(&hidden_page), 0);
    assert!(item_ids(&hidden_page).is_empty());
    let hidden_type = get_json(
        &harness.app,
        &audit_only_cookie,
        "/api/v1/audit/events?event_type=inventory.fhrp_group.auth_key.reveal&limit=100",
    )
    .await?;
    assert_eq!(total(&hidden_type), 0);
    let hidden_lookup = get_json(
        &harness.app,
        &audit_only_cookie,
        &format!("/api/v1/audit/targets?search={group}&limit=50"),
    )
    .await?;
    assert!(
        hidden_lookup["items"]
            .as_array()
            .is_some_and(|items| items.is_empty())
    );
    assert_eq!(
        get_status(
            &harness.app,
            &audit_only_cookie,
            &format!("/api/v1/audit/events/{event_id}")
        )
        .await?,
        StatusCode::NOT_FOUND
    );

    // Unrestricted reader keeps the recorded event and its recorded spelling.
    let visible = get_json(
        &harness.app,
        &harness.cookie,
        &format!("/api/v1/audit/events/{event_id}"),
    )
    .await?;
    assert_eq!(visible["target"]["id"], json!(group.to_string()));
    assert_eq!(
        visible["target"]["kind"],
        json!(INVENTORY_FHRP_GROUP_CONSUMER_TYPE)
    );
    let visible_search = get_json(
        &harness.app,
        &harness.cookie,
        &format!("/api/v1/audit/events?q={group}&limit=100"),
    )
    .await?;
    assert_eq!(total(&visible_search), 1);
    assert_eq!(item_ids(&visible_search), vec![event_id.to_string()]);
    let visible_lookup = get_json(
        &harness.app,
        &harness.cookie,
        &format!("/api/v1/audit/targets?search={group}&limit=50"),
    )
    .await?;
    assert_eq!(visible_lookup["items"].as_array().map(Vec::len), Some(1));

    // A broad Inventory read narrowed by a typed deny on the group class hides
    // it again: the canonical mapping, not the absence of any grant, decides.
    let (denied_reader, denied_reader_name) =
        seed_restricted_user(&pool, "pip368-audit-fhrp-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        audit_grant(denied_reader, "pip368 fhrp deny audit"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_read(denied_reader, "pip368 fhrp deny inventory"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": "pip368 fhrp typed deny",
            "effect": "deny",
            "actions": ["READ"],
            "resource_types": ["inventory"],
            "constraints": {"attributes": {"object_type": "ipam.fhrpgroup", "protocol": "vrrp"}},
            "subjects": [format!("user:{denied_reader}")],
            "resources": [],
            "enabled": true
        }),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_reader_name).await?;
    let denied_page = get_json(
        &harness.app,
        &denied_cookie,
        &format!("/api/v1/audit/events?q={group}&limit=100"),
    )
    .await?;
    assert_eq!(total(&denied_page), 0);
    assert_eq!(
        get_status(
            &harness.app,
            &denied_cookie,
            &format!("/api/v1/audit/events/{event_id}")
        )
        .await?,
        StatusCode::NOT_FOUND
    );
    let denied_lookup = get_json(
        &harness.app,
        &denied_cookie,
        &format!("/api/v1/audit/targets?search={group}&limit=50"),
    )
    .await?;
    assert!(
        denied_lookup["items"]
            .as_array()
            .is_some_and(|items| items.is_empty())
    );
    // The other subject's deny does not narrow the unrestricted reader.
    assert_eq!(
        get_status(
            &harness.app,
            &harness.cookie,
            &format!("/api/v1/audit/events/{event_id}")
        )
        .await?,
        StatusCode::OK
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// PIP-474: a source-scoped Inventory deny narrows that source's run history,
/// not only its detail page. The caller keeps a user-wide Inventory read and the
/// deny names the persisted sync domain of one source; the denied source's
/// history, its empty tail, latest run, job, report, the local-inventory latest
/// copy and its scheduled run's detail are refused, while a second source in its
/// own persisted domain stays readable.
///
/// Typed audit resolves each job to its persisted source before pagination,
/// search, lookup and detail; missing jobs remain hidden even from broad readers.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn source_domain_deny_hides_job_history_and_typed_sync_audit() -> TestResult {
    let harness = isolated_app::harness("pip474_source_audit", 15).await?;
    let pool = harness.state.db_pool.clone();
    let (denied_provider, denied_domain) = seed_sync_source(&pool, "pip474-denied").await?;
    let (allowed_provider, allowed_domain) = seed_sync_source(&pool, "pip474-allowed").await?;
    let denied_job = seed_sync_job(&pool, denied_provider).await?;
    let allowed_job = seed_sync_job(&pool, allowed_provider).await?;

    // The constraint names the persisted domain, which migration 0048 keeps
    // distinct from the transport id, and the two sources never share one.
    assert_ne!(denied_domain, denied_provider);
    assert_ne!(allowed_domain, allowed_provider);
    assert_ne!(denied_domain, allowed_domain);

    let (user, username) = seed_restricted_user(&pool, "pip474-source-audit").await?;
    let denied_schedule = seed_pull_schedule(&pool, denied_provider, denied_job, user).await?;
    let allowed_schedule = seed_pull_schedule(&pool, allowed_provider, allowed_job, user).await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        audit_grant(user, "pip474 audit read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_read(user, "pip474 user-wide inventory read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": "pip474 denied source domain",
            "effect": "deny",
            "actions": ["READ"],
            "resource_types": ["inventory"],
            "resources": [format!("inventory:source:{denied_provider}")],
            "constraints": {"sync_domain_id": denied_domain.to_string()},
            "subjects": [format!("user:{user}")],
            "enabled": true
        }),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    for path in [
        format!("/api/v1/sync/jobs?provider_id={denied_provider}"),
        // A valid empty tail must be refused before it can prove the total.
        format!("/api/v1/sync/jobs?provider_id={denied_provider}&limit=1&offset=1"),
        format!("/api/v1/sync/jobs/latest?provider_id={denied_provider}"),
        format!("/api/v1/sync/jobs/{denied_job}"),
        format!("/api/v1/sync/jobs/{denied_job}/report"),
        format!("/api/v1/sync/targets/local-inventory/resources?provider_id={denied_provider}"),
        format!("/api/v1/sync/pull-schedules/{denied_schedule}"),
    ] {
        assert_refused_get(&harness.app, &cookie, &path, denied_job).await?;
    }

    let allowed_list = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/sync/jobs?provider_id={allowed_provider}"),
    )
    .await?;
    assert_eq!(total(&allowed_list), 1);
    assert_eq!(item_ids(&allowed_list), vec![allowed_job.to_string()]);

    // The selected source keeps the existing page contract, including an empty
    // tail that still reports the full total.
    let allowed_tail = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/sync/jobs?provider_id={allowed_provider}&limit=1&offset=1"),
    )
    .await?;
    assert_eq!(total(&allowed_tail), 1, "an empty tail preserves the total");
    assert!(item_ids(&allowed_tail).is_empty());

    let missing = Uuid::now_v7();
    for path in [
        format!("/api/v1/sync/jobs?provider_id={missing}"),
        format!("/api/v1/sync/jobs/latest?provider_id={missing}"),
        format!("/api/v1/sync/jobs/{missing}"),
        format!("/api/v1/sync/jobs/{missing}/report"),
    ] {
        assert_eq!(
            get_status(&harness.app, &cookie, &path).await?,
            StatusCode::NOT_FOUND
        );
    }

    for path in [
        format!("/api/v1/sync/jobs/latest?provider_id={allowed_provider}"),
        format!("/api/v1/sync/jobs/{allowed_job}"),
        format!("/api/v1/sync/jobs/{allowed_job}/report"),
    ] {
        let body = get_json(&harness.app, &cookie, &path).await?;
        assert_eq!(body["id"], json!(allowed_job.to_string()), "{path}");
        assert_eq!(body["coverage"]["state"], "unknown", "{path}");
        assert_eq!(body["census"]["state"], "none", "{path}");
    }
    let local = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/sync/targets/local-inventory/resources?provider_id={allowed_provider}"),
    )
    .await?;
    assert_eq!(local["latest_job"]["id"], json!(allowed_job.to_string()));
    assert_eq!(local["provider_enabled"], json!(true));

    let schedule = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/sync/pull-schedules/{allowed_schedule}"),
    )
    .await?;
    assert_eq!(
        schedule["schedule"]["id"],
        json!(allowed_schedule.to_string())
    );
    assert_eq!(
        schedule["occurrences"][0]["job_id"],
        json!(allowed_job.to_string())
    );

    let denied_event = record_event(
        &harness.state,
        "sync.pull.completed",
        Some("sync_job"),
        Some(denied_job),
    )
    .await?;
    let allowed_event = record_event(
        &harness.state,
        "sync.pull.completed",
        Some("sync_job"),
        Some(allowed_job),
    )
    .await?;
    let orphan_job = Uuid::now_v7();
    let orphan_event = record_event(
        &harness.state,
        "sync.pull.completed",
        Some("sync_job"),
        Some(orphan_job),
    )
    .await?;
    let other_type = format!("pip474.{}.identity.user", unique_suffix());
    let other_event = record_event(&harness.state, &other_type, Some("user"), Some(user)).await?;

    let typed_path = "/api/v1/audit/events?event_type=sync.pull.completed&limit=100";
    let unrestricted = get_json(&harness.app, &harness.cookie, typed_path).await?;
    assert_eq!(total(&unrestricted), 2);
    assert!(item_ids(&unrestricted).contains(&denied_event.to_string()));
    assert!(item_ids(&unrestricted).contains(&allowed_event.to_string()));
    assert!(!item_ids(&unrestricted).contains(&orphan_event.to_string()));
    let orphan_search = get_json(
        &harness.app,
        &harness.cookie,
        &format!("/api/v1/audit/events?q={orphan_job}&limit=100"),
    )
    .await?;
    assert_eq!(total(&orphan_search), 0);
    let orphan_lookup = get_json(
        &harness.app,
        &harness.cookie,
        &format!("/api/v1/audit/targets?search={orphan_job}&limit=50"),
    )
    .await?;
    assert_eq!(orphan_lookup["items"], json!([]));
    let typed = get_json(
        &harness.app,
        &cookie,
        "/api/v1/audit/events?event_type=sync.pull.completed&limit=1",
    )
    .await?;
    assert_eq!(total(&typed), 1);
    assert_eq!(item_ids(&typed), vec![allowed_event.to_string()]);
    let tail = get_json(
        &harness.app,
        &cookie,
        "/api/v1/audit/events?event_type=sync.pull.completed&limit=1&offset=1",
    )
    .await?;
    assert_eq!(total(&tail), 1);
    assert!(item_ids(&tail).is_empty());
    let allowed_search = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?q={allowed_job}&limit=100"),
    )
    .await?;
    assert_eq!(total(&allowed_search), 1);
    assert_eq!(item_ids(&allowed_search), vec![allowed_event.to_string()]);
    for path in [
        format!("/api/v1/audit/targets?search={allowed_job}&limit=50"),
        "/api/v1/audit/targets?target_type=sync_job&limit=50".to_string(),
    ] {
        let lookup = get_json(&harness.app, &cookie, &path).await?;
        assert_eq!(lookup["items"].as_array().map(Vec::len), Some(1), "{path}");
        assert_eq!(lookup["items"][0]["id"], json!(allowed_job), "{path}");
    }
    let allowed_detail = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events/{allowed_event}"),
    )
    .await?;
    assert_eq!(allowed_detail["target"]["id"], json!(allowed_job));

    for (job, event) in [(denied_job, denied_event), (orphan_job, orphan_event)] {
        let searched = get_json(
            &harness.app,
            &cookie,
            &format!("/api/v1/audit/events?q={job}&limit=100"),
        )
        .await?;
        assert_eq!(total(&searched), 0);
        assert!(item_ids(&searched).is_empty());
        let lookup = get_json(
            &harness.app,
            &cookie,
            &format!("/api/v1/audit/targets?search={job}&limit=50"),
        )
        .await?;
        assert_eq!(lookup["items"], json!([]));
        assert_eq!(
            get_status(
                &harness.app,
                &cookie,
                &format!("/api/v1/audit/events/{event}")
            )
            .await?,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        get_status(
            &harness.app,
            &harness.cookie,
            &format!("/api/v1/audit/events/{orphan_event}")
        )
        .await?,
        StatusCode::NOT_FOUND
    );

    let other_page = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events?event_type={other_type}&limit=100"),
    )
    .await?;
    assert_eq!(total(&other_page), 1);
    assert_eq!(item_ids(&other_page), vec![other_event.to_string()]);
    let other_detail = get_json(
        &harness.app,
        &cookie,
        &format!("/api/v1/audit/events/{other_event}"),
    )
    .await?;
    assert_eq!(other_detail["target"]["id"], json!(user.to_string()));

    let token_request = json!({
        "name": "pip474 exact source audit ceiling",
        "scopes": [
            {"action": "view_audit", "resource_type": "audit_event",
             "resource_pattern": "audit_event:*"},
            {"action": "read", "resource_type": "inventory",
             "resource_pattern": format!("inventory:source:{allowed_provider}")},
        ]
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&token_request),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let token_response: Value = serde_json::from_slice(&bytes)?;
    let token = token_response["token_value"]
        .as_str()
        .ok_or("token value")?;
    for (path, expected) in [
        (
            format!("/api/v1/audit/events/{allowed_event}"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("/api/v1/audit/events/{other_event}"),
            StatusCode::OK,
        ),
    ] {
        let (status, _) =
            common::request_with_auth(&harness.app, "GET", &path, None, None, Some(token)).await?;
        assert_eq!(status, expected, "{path}");
    }
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("/api/v1/audit/events?q={allowed_job}&limit=1"),
        None,
        None,
        Some(token),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let token_page: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(total(&token_page), 0);
    assert!(item_ids(&token_page).is_empty());

    isolated_app::shutdown(harness).await
}
