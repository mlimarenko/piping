//! PIP-368: the shared read projection of an inventory host row.
//!
//! Two behaviours are pinned here, both on the boundary where a host row is both
//! an Inventory record and a connection target:
//!
//! 1. A DELETE blocker sample is disclosed only when the caller could READ the
//!    blocker: a Rack through `Read × Inventory`, a Device through the same
//!    `Read × CONNECTION_TARGET` row check that hides it from
//!    `GET /devices/{id}`. A blocked delete never removes the parent.
//! 2. The one facet projection used by object-reference labels, audit targets
//!    and the VM child count resolves the host's real region/platform/cluster,
//!    so a connection-target constraint admits and denies exactly like the
//!    native host read models — including a positive allow whose named value is
//!    the row's actual facet.
//!
//! Every case is `#[ignore]`, needs the isolated PostgreSQL/Redis fixture, and
//! assumes `--test-threads=1`. Policies are authored through the public
//! access-control API, so the request passes the same write-path validation as
//! a human author, and one restricted observer per case keeps the authority
//! difference explicit.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::audit::domain::{AuditContext, AuditEvent, AuditOutcome};
use serde_json::{Map, Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const RACK_ROLES: &str = "/api/v1/inventory/rack_roles";
const DEVICE_ROLES: &str = "/api/v1/inventory/device_roles";
const DEVICES: &str = "/api/v1/inventory/devices";
const VIRTUAL_MACHINES: &str = "/api/v1/inventory/virtual_machines";
const VM_TYPES: &str = "/api/v1/inventory/virtual-machine-types";
const IP_ADDRESSES: &str = "/api/v1/inventory/ip-addresses";
const AUDIT_EVENTS: &str = "/api/v1/audit/events";
const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// An active local user sharing the fixture admin's credential hash, so the
/// production login path issues its session cookie. One observer per case.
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

fn subject(user: Uuid) -> String {
    format!("user:{user}")
}

async fn create_policy(app: &Router, admin: &str, body: Value) -> TestResult<Uuid> {
    let payload = body.to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        POLICIES,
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
    Ok(Uuid::parse_str(
        value["id"].as_str().ok_or("created policy id")?,
    )?)
}

/// Replace a stored policy. The body is always complete: the public writer owns
/// the shape and this helper never patches a single field.
async fn update_policy(app: &Router, admin: &str, id: Uuid, body: Value) -> TestResult {
    let payload = body.to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "PUT",
        &format!("{POLICIES}/{id}"),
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

fn inventory_policy(
    user: Uuid,
    name: &str,
    effect: &str,
    action: &str,
    resources: &[String],
    enabled: bool,
) -> Value {
    json!({
        "name": name,
        "effect": effect,
        "actions": [action],
        "resource_types": ["inventory"],
        "resources": resources,
        "subjects": [subject(user)],
        "enabled": enabled
    })
}

fn audit_grant(user: Uuid, name: &str) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": ["VIEW_AUDIT"],
        "resource_types": ["audit_event"],
        "resources": ["audit_event:*"],
        "subjects": [subject(user)],
        "enabled": true
    })
}

/// One connection-target condition object in the canonical `{"attributes": {…}}`
/// shape: a dynamic key is built as a map so no invented field spelling appears.
fn facet_constraint(key: &str, value: Uuid) -> Value {
    let mut attributes = Map::new();
    attributes.insert(key.to_owned(), json!(value.to_string()));
    json!({ "attributes": Value::Object(attributes) })
}

fn connection_target_policy(
    user: Uuid,
    name: &str,
    effect: &str,
    constraints: Option<Value>,
    enabled: bool,
) -> Value {
    let mut body = json!({
        "name": name,
        "effect": effect,
        "actions": ["READ"],
        "resource_types": ["connection_target"],
        "resources": ["*"],
        "subjects": [subject(user)],
        "enabled": enabled
    });
    if let Some(constraints) = constraints {
        body["constraints"] = constraints;
    }
    body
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

async fn delete_json(app: &Router, cookie: &str, path: &str) -> TestResult<(StatusCode, Value)> {
    let (status, bytes) =
        common::request_with_auth(app, "DELETE", path, None, Some(cookie), None).await?;
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok((status, body))
}

async fn post_created(app: &Router, admin: &str, path: &str, payload: Value) -> TestResult<Uuid> {
    let payload = payload.to_string();
    let (status, bytes) =
        common::request_with_auth(app, "POST", path, Some(payload.as_str()), Some(admin), None)
            .await?;
    if status != StatusCode::CREATED {
        return Err(format!(
            "{path} answered {status}: {}",
            String::from_utf8_lossy(&bytes)
        )
        .into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Uuid::parse_str(value["id"].as_str().ok_or("created id")?)?)
}

/// Record one event through the production recording path, so the persisted
/// target identity is the one the product writes.
async fn record_event(
    state: &piping_backend::app::AppState,
    event_type: &str,
    target_type: &str,
    target_id: Uuid,
) -> TestResult<Uuid> {
    let event = AuditEvent {
        id: Uuid::now_v7(),
        event_type: event_type.to_owned(),
        actor_id: None,
        actor_kind: "system".to_owned(),
        target_type: Some(target_type.to_owned()),
        target_id: Some(target_id),
        metadata: json!({"summary": "pip368-read-projection"}),
        created_at: chrono::Utc::now(),
    }
    .with_context(AuditContext::api(AuditOutcome::Succeeded, None))?;
    let id = event.id;
    state.services.audit.record_event(event).await?;
    Ok(id)
}

async fn audit_page(
    app: &Router,
    cookie: &str,
    event_type: &str,
) -> TestResult<(u64, Vec<String>)> {
    let page = get_json(
        app,
        cookie,
        &format!("{AUDIT_EVENTS}?event_type={event_type}&limit=100"),
    )
    .await?;
    let total = page["total"].as_u64().unwrap_or(u64::MAX);
    let ids = page["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Ok((total, ids))
}

async fn vm_type_child_count(app: &Router, cookie: &str, type_id: Uuid) -> TestResult<u64> {
    let page = get_json(app, cookie, &format!("{VM_TYPES}?limit=100")).await?;
    let item = page["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"] == json!(type_id.to_string()))
        })
        .cloned()
        .ok_or("vm type missing from visible page")?;
    Ok(item["virtual_machine_count"].as_u64().unwrap_or(u64::MAX))
}

/// The rendered label of one assigned interface reference. `None` means the
/// association resolved without a label (hidden or missing target).
async fn assigned_label(app: &Router, cookie: &str, ip: Uuid) -> TestResult<Option<String>> {
    let page = get_json(app, cookie, &format!("{IP_ADDRESSES}?ids={ip}&limit=10")).await?;
    let item = page["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"] == json!(ip.to_string()))
        })
        .ok_or("assigned ip missing from the visible page")?;
    Ok(item["assigned_object"]["label"].as_str().map(str::to_owned))
}

/// The private blocker projection: same 409/reason code, no identifying detail.
fn assert_private_blocker(body: &Value, hidden: &[String]) {
    assert_eq!(body["code"], json!("CONFLICT"), "{body}");
    assert_eq!(body["reason_code"], json!("DELETE_BLOCKED"), "{body}");
    assert!(
        body.get("details").is_none_or(Value::is_null),
        "a private blocker projection must not carry details: {body}"
    );
    let encoded = body.to_string();
    for value in hidden {
        assert!(
            !encoded.contains(value),
            "private blocker identity disclosed ({value}): {body}"
        );
    }
}

fn blocker_tables(body: &Value) -> Vec<String> {
    body["details"]["blockers"]
        .as_array()
        .map(|groups| {
            groups
                .iter()
                .filter_map(|group| group["table"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn blocker_example_ids(body: &Value) -> Vec<String> {
    body["details"]["blockers"]
        .as_array()
        .map(|groups| {
            groups
                .iter()
                .flat_map(|group| {
                    group["examples"]
                        .as_array()
                        .map(|examples| {
                            examples
                                .iter()
                                .filter_map(|e| e["id"].as_str().map(str::to_owned))
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn row_count(pool: &sqlx::PgPool, table: &str, id: Uuid) -> TestResult<i64> {
    // Closed set of owned fixture tables, never request input.
    let query = match table {
        "dcim_rackrole" => "SELECT count(*) FROM dcim_rackrole WHERE id=$1",
        "dcim_devicerole" => "SELECT count(*) FROM dcim_devicerole WHERE id=$1",
        other => return Err(format!("unexpected fixture table {other}").into()),
    };
    Ok(sqlx::query_scalar(query).bind(id).fetch_one(pool).await?)
}

async fn seed_site(pool: &sqlx::PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_site (id, custom_field_data, name, slug, status, facility, \
         description, physical_address, shipping_address, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, 'active', '', '', '', '', '')",
    )
    .bind(id)
    .bind(name)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_region(pool: &sqlx::PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_region (id, custom_field_data, name, slug, description, lft, rght, \
         tree_id, level, comments) VALUES ($1, '{}'::jsonb, $2, $3, '', 1, 2, 1, 0, '')",
    )
    .bind(id)
    .bind(name)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_platform(pool: &sqlx::PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_platform (id, custom_field_data, name, slug, description, level, lft, \
         rght, tree_id, comments) VALUES ($1, '{}'::jsonb, $2, $3, '', 0, 1, 2, 1, '')",
    )
    .bind(id)
    .bind(name)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_cluster(pool: &sqlx::PgPool, name: &str) -> TestResult<Uuid> {
    let type_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO virtualization_clustertype (id, custom_field_data, name, slug, description, \
         comments) VALUES ($1, '{}'::jsonb, $2, $3, '', '')",
    )
    .bind(type_id)
    .bind(format!("{name}-type"))
    .bind(format!("{name}-type"))
    .execute(pool)
    .await?;
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO virtualization_cluster (id, custom_field_data, name, comments, type_id, \
         status, description) VALUES ($1, '{}'::jsonb, $2, '', $3, 'active', '')",
    )
    .bind(id)
    .bind(name)
    .bind(type_id)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real Rack referencing the catalogue role. Rack REST/import is not migrated
/// yet, so the row is seeded directly; the inbound foreign key the delete guard
/// scans is the production one.
async fn seed_rack(pool: &sqlx::PgPool, name: &str, site: Uuid, role: Uuid) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_rack (id, custom_field_data, name, status, serial, width, u_height, \
         desc_units, comments, site_id, description, starting_unit, role_id) \
         VALUES ($1, '{}'::jsonb, $2, 'active', '', 19, 42, false, '', $3, '', 1, $4)",
    )
    .bind(id)
    .bind(name)
    .bind(site)
    .bind(role)
    .execute(pool)
    .await?;
    Ok(id)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_role_delete_blocker_requires_rack_read() -> TestResult {
    let harness = isolated_app::harness("pip368_projection_rack", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let name = format!("proj-rack-role-{suffix}");
    let role = post_created(
        &harness.app,
        &harness.cookie,
        RACK_ROLES,
        json!({"name": name, "slug": name}),
    )
    .await?;
    let site = seed_site(&pool, &format!("proj-rack-site-{suffix}")).await?;
    let rack_name = format!("proj-rack-{suffix}");
    let rack = seed_rack(&pool, &rack_name, site, role).await?;

    // RoleDelete and RoleRead, no RackRead: the role is addressable, the blocking
    // rack is not readable through `Read × Inventory`.
    let (user, username) = seed_restricted_user(&pool, "proj-rack").await?;
    let role_resource = format!("inventory:{role}");
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_policy(
            user,
            "proj rack role read",
            "allow",
            "READ",
            std::slice::from_ref(&role_resource),
            true,
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_policy(
            user,
            "proj rack role delete",
            "allow",
            "DELETE",
            std::slice::from_ref(&role_resource),
            true,
        ),
    )
    .await?;
    let rack_read = create_policy(
        &harness.app,
        &harness.cookie,
        inventory_policy(
            user,
            "proj rack read",
            "allow",
            "READ",
            &[format!("inventory:{rack}")],
            false,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let (status, body) =
        delete_json(&harness.app, &cookie, &format!("{RACK_ROLES}/{role}")).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_private_blocker(
        &body,
        &[rack.to_string(), rack_name.clone(), "dcim_rack".to_owned()],
    );
    assert_eq!(
        row_count(&pool, "dcim_rackrole", role).await?,
        1,
        "a blocked delete keeps the rack role"
    );

    // Control: the same caller with RackRead receives the detailed blocker.
    update_policy(
        &harness.app,
        &harness.cookie,
        rack_read,
        inventory_policy(
            user,
            "proj rack read",
            "allow",
            "READ",
            &[format!("inventory:{rack}")],
            true,
        ),
    )
    .await?;
    let (status, body) =
        delete_json(&harness.app, &cookie, &format!("{RACK_ROLES}/{role}")).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], json!("DELETE_BLOCKED"), "{body}");
    assert!(
        blocker_tables(&body)
            .iter()
            .any(|table| table == "dcim_rack"),
        "the readable rack blocker is named: {body}"
    );
    assert!(
        blocker_example_ids(&body).contains(&rack.to_string()),
        "the readable rack example is named: {body}"
    );
    assert_eq!(
        row_count(&pool, "dcim_rackrole", role).await?,
        1,
        "a blocked delete keeps the rack role even when the blocker is readable"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_role_delete_blocker_requires_connection_target_read() -> TestResult {
    let harness = isolated_app::harness("pip368_projection_devrole", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let (device, device_name) = common::seed_device(&pool, "proj-devrole").await?;
    let (role, site): (Uuid, Uuid) =
        sqlx::query_as("SELECT role_id, site_id FROM dcim_device WHERE id=$1")
            .bind(device)
            .fetch_one(&pool)
            .await?;
    let region = seed_region(&pool, &format!("proj-devrole-region-{suffix}")).await?;
    sqlx::query("UPDATE dcim_site SET region_id=$2 WHERE id=$1")
        .bind(site)
        .bind(region)
        .execute(&pool)
        .await?;

    let (user, username) = seed_restricted_user(&pool, "proj-devrole").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_policy(
            user,
            "proj device read",
            "allow",
            "READ",
            &["*".to_owned()],
            true,
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_policy(
            user,
            "proj device role delete",
            "allow",
            "DELETE",
            &[format!("inventory:{role}")],
            true,
        ),
    )
    .await?;
    let connection_read = create_policy(
        &harness.app,
        &harness.cookie,
        connection_target_policy(user, "proj device connection read", "allow", None, false),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // No `Read × CONNECTION_TARGET` grant: the device is not readable by direct
    // URL, so its identity stays out of the blocker list.
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{DEVICES}/{device}")).await?,
        StatusCode::NOT_FOUND,
        "a host without a connection-target read grant must not resolve"
    );
    let (status, body) =
        delete_json(&harness.app, &cookie, &format!("{DEVICE_ROLES}/{role}")).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_private_blocker(
        &body,
        &[
            device.to_string(),
            device_name.clone(),
            "dcim_device".to_owned(),
        ],
    );
    assert_eq!(
        row_count(&pool, "dcim_devicerole", role).await?,
        1,
        "a blocked delete keeps the device role"
    );

    // Control: the connection-target grant admits the device, so the same blocked
    // delete names it.
    update_policy(
        &harness.app,
        &harness.cookie,
        connection_read,
        connection_target_policy(user, "proj device connection read", "allow", None, true),
    )
    .await?;
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{DEVICES}/{device}")).await?,
        StatusCode::OK,
        "the connection-target grant admits the device by direct URL"
    );
    let (status, body) =
        delete_json(&harness.app, &cookie, &format!("{DEVICE_ROLES}/{role}")).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], json!("DELETE_BLOCKED"), "{body}");
    assert!(
        blocker_tables(&body)
            .iter()
            .any(|table| table == "dcim_device"),
        "the readable device blocker is named: {body}"
    );
    assert!(
        blocker_example_ids(&body).contains(&device.to_string()),
        "the readable device example is named: {body}"
    );

    // Facet parity: a connection-target deny on the device's own region hides the
    // direct GET, so the blocker identity is withheld again.
    let connection_deny = create_policy(
        &harness.app,
        &harness.cookie,
        connection_target_policy(
            user,
            "proj device connection deny",
            "deny",
            Some(facet_constraint("region_id", region)),
            true,
        ),
    )
    .await?;
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{DEVICES}/{device}")).await?,
        StatusCode::NOT_FOUND,
        "a facet-denied host must not resolve by direct URL"
    );
    let (status, body) =
        delete_json(&harness.app, &cookie, &format!("{DEVICE_ROLES}/{role}")).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_private_blocker(
        &body,
        &[
            device.to_string(),
            device_name.clone(),
            "dcim_device".to_owned(),
        ],
    );

    // Disabling the deny restores both the GET and the detailed blocker, so the
    // private answer above came from the facet, not from a missing grant.
    update_policy(
        &harness.app,
        &harness.cookie,
        connection_deny,
        connection_target_policy(
            user,
            "proj device connection deny",
            "deny",
            Some(facet_constraint("region_id", region)),
            false,
        ),
    )
    .await?;
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{DEVICES}/{device}")).await?,
        StatusCode::OK
    );
    let (status, body) =
        delete_json(&harness.app, &cookie, &format!("{DEVICE_ROLES}/{role}")).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], json!("DELETE_BLOCKED"), "{body}");
    assert_eq!(
        row_count(&pool, "dcim_devicerole", role).await?,
        1,
        "no blocked delete removed the device role"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A real device and virtual machine carrying a real region (through the site),
/// platform and cluster: the shared SQL facet projection must let a
/// connection-target constraint name those values and must exclude the hosts
/// from audit events, the VM child count and assigned-object labels when it does
/// not admit them.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn shared_host_projection_resolves_region_platform_and_cluster() -> TestResult {
    let harness = isolated_app::harness("pip368_projection_shared", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let region = seed_region(&pool, &format!("proj-region-{suffix}")).await?;
    let platform = seed_platform(&pool, &format!("proj-platform-{suffix}")).await?;
    let cluster = seed_cluster(&pool, &format!("proj-cluster-{suffix}")).await?;

    let (device, device_name) = common::seed_device(&pool, "proj-shared").await?;
    let site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(device)
        .fetch_one(&pool)
        .await?;
    sqlx::query("UPDATE dcim_site SET region_id=$2 WHERE id=$1")
        .bind(site)
        .bind(region)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE dcim_device SET platform_id=$2, cluster_id=$3 WHERE id=$1")
        .bind(device)
        .bind(platform)
        .bind(cluster)
        .execute(&pool)
        .await?;

    let vm_type = post_created(
        &harness.app,
        &harness.cookie,
        VM_TYPES,
        json!({"name": format!("proj-vmtype-{suffix}"), "slug": format!("proj-vmtype-{suffix}")}),
    )
    .await?;
    let vm = post_created(
        &harness.app,
        &harness.cookie,
        VIRTUAL_MACHINES,
        json!({
            "name": format!("proj-vm-{suffix}"),
            "virtual_machine_type_id": vm_type.to_string(),
        }),
    )
    .await?;
    sqlx::query(
        "UPDATE virtualization_virtualmachine SET site_id=$2, platform_id=$3, cluster_id=$4 \
         WHERE id=$1",
    )
    .bind(vm)
    .bind(site)
    .bind(platform)
    .bind(cluster)
    .execute(&pool)
    .await?;

    // Database anchors: both hosts really carry all three facets, the site really
    // carries the region, and the VM really is attached to the type.
    let device_facets: (Option<Uuid>, Option<Uuid>, Option<Uuid>) =
        sqlx::query_as("SELECT platform_id, cluster_id, site_id FROM dcim_device WHERE id=$1")
            .bind(device)
            .fetch_one(&pool)
            .await?;
    assert_eq!(device_facets, (Some(platform), Some(cluster), Some(site)));
    let vm_facets: (Option<Uuid>, Option<Uuid>, Option<Uuid>, Uuid) = sqlx::query_as(
        "SELECT platform_id, cluster_id, site_id, virtual_machine_type_id \
         FROM virtualization_virtualmachine WHERE id=$1",
    )
    .bind(vm)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        vm_facets,
        (Some(platform), Some(cluster), Some(site), vm_type)
    );
    let site_region: Option<Uuid> =
        sqlx::query_scalar("SELECT region_id FROM dcim_site WHERE id=$1")
            .bind(site)
            .fetch_one(&pool)
            .await?;
    assert_eq!(site_region, Some(region));
    let attached: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM virtualization_virtualmachine WHERE virtual_machine_type_id=$1",
    )
    .bind(vm_type)
    .fetch_one(&pool)
    .await?;
    assert_eq!(attached, 1, "the fixture VM is attached to the type");

    // Object-reference consumer: an IP assigned to an interface of the device.
    let interface_name = format!("proj-iface-{suffix}");
    let interface = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_interface (id, custom_field_data, device_id, name, _name, label, \
         description, type, enabled, mgmt_only, mark_connected) \
         VALUES ($1, '{}'::jsonb, $2, $3, $3, '', '', 'virtual', true, false, false)",
    )
    .bind(interface)
    .bind(device)
    .bind(&interface_name)
    .execute(&pool)
    .await?;
    let ip = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_ipaddress (id, custom_field_data, address, status, dns_name, \
         description, comments) VALUES ($1, '{}'::jsonb, $2::inet, 'active', '', '', '')",
    )
    .bind(ip)
    .bind(format!("10.99.0.{}", (ip.as_u128() % 200) + 1))
    .execute(&pool)
    .await?;
    sqlx::query(
        "UPDATE ipam_ipaddress SET assigned_object_id=$2, assigned_object_type_id = \
         (SELECT id FROM inventory_content_type WHERE app_label='dcim' AND model='interface') \
         WHERE id=$1",
    )
    .bind(ip)
    .bind(interface)
    .execute(&pool)
    .await?;

    let device_event_type = format!("pip368.{suffix}.device");
    let vm_event_type = format!("pip368.{suffix}.virtual_machine");
    let device_event = record_event(&harness.state, &device_event_type, "device", device).await?;
    let vm_event = record_event(&harness.state, &vm_event_type, "virtual_machine", vm).await?;

    let (user, username) = seed_restricted_user(&pool, "proj-shared").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        audit_grant(user, "proj audit read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_policy(
            user,
            "proj shared inventory read",
            "allow",
            "READ",
            &["*".to_owned()],
            true,
        ),
    )
    .await?;
    let connection_allow = create_policy(
        &harness.app,
        &harness.cookie,
        connection_target_policy(user, "proj shared connection allow", "allow", None, true),
    )
    .await?;
    let connection_deny = create_policy(
        &harness.app,
        &harness.cookie,
        connection_target_policy(
            user,
            "proj shared connection deny",
            "deny",
            Some(facet_constraint("region_id", region)),
            false,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // Positive control: an unconstrained connection-target grant admits both
    // hosts everywhere the shared projection is used, including the parent label.
    assert!(host_is_readable(&harness.app, &cookie, device, vm).await?);
    assert_eq!(
        vm_type_child_count(&harness.app, &cookie, vm_type).await?,
        1,
        "the readable child is counted"
    );
    let (total, ids) = audit_page(&harness.app, &cookie, &device_event_type).await?;
    assert_eq!(total, 1);
    assert!(ids.contains(&device_event.to_string()));
    let (total, ids) = audit_page(&harness.app, &cookie, &vm_event_type).await?;
    assert_eq!(total, 1);
    assert!(ids.contains(&vm_event.to_string()));
    let label = assigned_label(&harness.app, &cookie, ip)
        .await?
        .ok_or("an always-visible parent renders the qualified label")?;
    assert!(label.contains(&interface_name), "{label}");
    assert!(
        label.contains(&device_name),
        "the readable device is part of the qualified label: {label}"
    );

    for (dimension, value) in [
        ("region_id", region),
        ("platform_id", platform),
        ("cluster_id", cluster),
    ] {
        // Allow: the constraint names the row's ACTUAL value, so the shared SQL
        // projection must resolve it and admit the host. A NULL facet would hide
        // the host from the direct GET while its audit event and child count
        // stayed behind — the divergence this case pins.
        update_policy(
            &harness.app,
            &harness.cookie,
            connection_allow,
            connection_target_policy(
                user,
                "proj shared connection allow",
                "allow",
                Some(facet_constraint(dimension, value)),
                true,
            ),
        )
        .await?;
        assert!(
            host_is_readable(&harness.app, &cookie, device, vm).await?,
            "{dimension}: a connection-target allow naming the actual value admits the hosts"
        );
        assert_eq!(
            vm_type_child_count(&harness.app, &cookie, vm_type).await?,
            1,
            "{dimension}: the admitted child is counted"
        );
        let (total, ids) = audit_page(&harness.app, &cookie, &device_event_type).await?;
        assert_eq!(total, 1, "{dimension}: the admitted device event is listed");
        assert!(ids.contains(&device_event.to_string()));
        let (total, ids) = audit_page(&harness.app, &cookie, &vm_event_type).await?;
        assert_eq!(total, 1, "{dimension}: the admitted VM event is listed");
        assert!(ids.contains(&vm_event.to_string()));

        // Deny: the same facet value hides the host on every leg.
        update_policy(
            &harness.app,
            &harness.cookie,
            connection_deny,
            connection_target_policy(
                user,
                "proj shared connection deny",
                "deny",
                Some(facet_constraint(dimension, value)),
                true,
            ),
        )
        .await?;
        assert!(
            !host_is_readable(&harness.app, &cookie, device, vm).await?,
            "{dimension}: a connection-target deny on the actual value hides the hosts"
        );
        assert_eq!(
            vm_type_child_count(&harness.app, &cookie, vm_type).await?,
            0,
            "{dimension}: a hidden child is not counted"
        );
        let (total, ids) = audit_page(&harness.app, &cookie, &device_event_type).await?;
        assert_eq!(
            total, 0,
            "{dimension}: the hidden device event leaves the page"
        );
        assert!(!ids.contains(&device_event.to_string()));
        assert_eq!(
            get_status(
                &harness.app,
                &cookie,
                &format!("{AUDIT_EVENTS}/{device_event}"),
            )
            .await?,
            StatusCode::NOT_FOUND,
            "{dimension}: the hidden device event does not resolve by id"
        );
        let (total, ids) = audit_page(&harness.app, &cookie, &vm_event_type).await?;
        assert_eq!(total, 0, "{dimension}: the hidden VM event leaves the page");
        assert!(!ids.contains(&vm_event.to_string()));
        assert_eq!(
            get_status(&harness.app, &cookie, &format!("{AUDIT_EVENTS}/{vm_event}")).await?,
            StatusCode::NOT_FOUND,
            "{dimension}: the hidden VM event does not resolve by id"
        );

        // Back to the permissive grant before the next dimension, so each proof
        // starts from a state the caller is entitled to.
        update_policy(
            &harness.app,
            &harness.cookie,
            connection_deny,
            connection_target_policy(
                user,
                "proj shared connection deny",
                "deny",
                Some(facet_constraint(dimension, value)),
                false,
            ),
        )
        .await?;
    }

    // Object-reference leg: with the device hidden, the assigned-object label may
    // keep the readable interface but must not name the hidden parent.
    update_policy(
        &harness.app,
        &harness.cookie,
        connection_allow,
        connection_target_policy(
            user,
            "proj shared connection allow",
            "allow",
            Some(facet_constraint("region_id", region)),
            true,
        ),
    )
    .await?;
    update_policy(
        &harness.app,
        &harness.cookie,
        connection_deny,
        connection_target_policy(
            user,
            "proj shared connection deny",
            "deny",
            Some(facet_constraint("region_id", region)),
            true,
        ),
    )
    .await?;
    assert!(
        !host_is_readable(&harness.app, &cookie, device, vm).await?,
        "the region deny hides the device before the label check"
    );
    let label = assigned_label(&harness.app, &cookie, ip)
        .await?
        .ok_or("the readable interface keeps its own label")?;
    assert!(
        label.contains(&interface_name),
        "the readable interface name stays: {label}"
    );
    assert!(
        !label.contains(&device_name),
        "the hidden parent name must not appear in the assigned label: {label}"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Both concrete host GETs answer 200. A hidden or absent host answers 404 for
/// either kind, so the two kinds are asserted on the same decision.
async fn host_is_readable(app: &Router, cookie: &str, device: Uuid, vm: Uuid) -> TestResult<bool> {
    let device_status = get_status(app, cookie, &format!("{DEVICES}/{device}")).await?;
    let vm_status = get_status(app, cookie, &format!("{VIRTUAL_MACHINES}/{vm}")).await?;
    assert!(
        matches!(device_status, StatusCode::OK | StatusCode::NOT_FOUND),
        "unexpected device status {device_status}"
    );
    assert_eq!(
        device_status, vm_status,
        "both host kinds must agree on the same projection"
    );
    Ok(device_status == StatusCode::OK)
}
