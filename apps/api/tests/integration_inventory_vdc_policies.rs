//! PIP-368: VDC reads are filtered by the caller's typed Inventory row predicate
//! before the page, total, search and detail; IP labels are scoped separately.
//!
//! Typed fixtures are seeded directly and labelled: `dcim.virtualdevicecontext`
//! is coarse in the current matrix, so that shape is not publicly authorable.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const VDCS: &str = "/api/v1/inventory/virtual-device-contexts";
const VDC_TOKEN: &str = "dcim.virtualdevicecontext";

async fn seed_restricted_user(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let user = Uuid::now_v7();
    let username = format!("{prefix}-user-{}", unique_suffix());
    sqlx::query("INSERT INTO identity_user (id,username,email,status,auth_source) VALUES ($1,$2,$3,\'active\',\'local\')")
        .bind(user).bind(&username).bind(format!("{username}@test.local")).execute(pool).await?;
    sqlx::query("INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2")
        .bind(user).bind(TEST_ADMIN_USERNAME).execute(pool).await?;
    Ok((user, username))
}

async fn login(app: &Router, username: &str) -> TestResult<String> {
    common::login_and_get_cookie(app, username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| format!("login failed for {username}").into())
}

async fn create_policy(app: &Router, admin: &str, body: Value) -> TestResult<()> {
    let payload = body.to_string();
    let (status, _) = common::request_with_auth(
        app,
        "POST",
        "/api/v1/admin/access-control/policies",
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if !status.is_success() {
        return Err(format!("policy create answered {status}").into());
    }
    Ok(())
}

fn read_allow(user: Uuid, name: &str) -> Value {
    json!({"name": name, "effect": "allow", "actions": ["READ"], "resource_types": ["inventory"],
           "resources": ["*"], "subjects": [format!("user:{user}")], "enabled": true})
}

fn read_deny(user: Uuid, name: &str, resource: Uuid) -> Value {
    json!({"name": name, "effect": "deny", "actions": ["READ"], "resource_types": ["inventory"],
           "resources": [format!("inventory:{resource}")], "subjects": [format!("user:{user}")], "enabled": true})
}

async fn bump_policy_cache() -> TestResult {
    let client = redis::Client::open(common::redis_url(Some(8))?)?;
    let mut connection = redis::aio::ConnectionManager::new(client).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut connection)
        .await?;
    Ok(())
}

async fn typed_read_deny(pool: &sqlx::PgPool, user: Uuid, name: &str, token: &str) -> TestResult {
    sqlx::query("INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, subjects, resources, enabled) VALUES ($1, $2, \'deny\', \'[\"READ\"]\'::jsonb, \'[\"INVENTORY\"]\'::jsonb, $3, $4, \'[]\'::jsonb, true)")
        .bind(Uuid::now_v7()).bind(name)
        .bind(json!({"attributes": {"object_type": token}}))
        .bind(json!([format!("user:{user}")]))
        .execute(pool).await?;
    bump_policy_cache().await
}

async fn seed_vdc(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query("INSERT INTO dcim_virtualdevicecontext (id, custom_field_data, description, name, status, comments) VALUES ($1, \'{}\'::jsonb, \'\', $2, \'active\', \'\')")
        .bind(id).bind(&name).execute(pool).await?;
    Ok(id)
}

async fn get_json(app: &Router, cookie: &str, path: &str) -> TestResult<Value> {
    let (status, bytes) =
        common::request_with_auth(app, "GET", path, None, Some(cookie), None).await?;
    if !status.is_success() {
        return Err(format!("{path} answered {status}").into());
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
                .filter_map(|i| i["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vdc_read_deny_scopes_page_count_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_vdc", 8).await?;
    let pool = harness.state.db_pool.clone();
    let allowed = seed_vdc(&pool, "vdc-visible").await?;
    let hidden = seed_vdc(&pool, "vdc-hidden").await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-vdc-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 vdc read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_deny(user, "pip368 vdc row deny", hidden),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_virtualdevicecontext")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{VDCS}?limit=100")).await?;
    assert_eq!(total(&page), expected_visible);
    assert!(item_ids(&page).contains(&allowed.to_string()));
    assert!(!item_ids(&page).contains(&hidden.to_string()));
    let searched = get_json(
        &harness.app,
        &cookie,
        &format!("{VDCS}?search=vdc-hidden&limit=100"),
    )
    .await?;
    assert_eq!(total(&searched), 0);
    let empty_offset =
        get_json(&harness.app, &cookie, &format!("{VDCS}?limit=1&offset=50")).await?;
    assert_eq!(total(&empty_offset), expected_visible);
    assert!(item_ids(&empty_offset).is_empty());
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{VDCS}/{hidden}")).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{VDCS}/{allowed}")).await?,
        StatusCode::OK
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vdc_read_object_type_deny_scopes_and_foreign_class_deny_is_inert() -> TestResult {
    let harness = isolated_app::harness("pip368_vdc", 8).await?;
    let pool = harness.state.db_pool.clone();
    let first = seed_vdc(&pool, "vdc-typed").await?;
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-vdc-typed").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(denied_user, "pip368 vdc typed read"),
    )
    .await?;
    typed_read_deny(&pool, denied_user, "pip368 vdc class deny", VDC_TOKEN).await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let page = get_json(&harness.app, &denied_cookie, &format!("{VDCS}?limit=100")).await?;
    assert_eq!(total(&page), 0, "a VDC class deny empties the collection");
    assert!(item_ids(&page).is_empty());
    assert_eq!(
        get_status(&harness.app, &denied_cookie, &format!("{VDCS}/{first}")).await?,
        StatusCode::NOT_FOUND
    );

    let (control_user, control_username) =
        seed_restricted_user(&pool, "pip368-vdc-control").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(control_user, "pip368 vdc control read"),
    )
    .await?;
    typed_read_deny(
        &pool,
        control_user,
        "pip368 vdc foreign class deny",
        "virtualization.clustergroup",
    )
    .await?;
    let control_cookie = login(&harness.app, &control_username).await?;
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_virtualdevicecontext")
        .fetch_one(&pool)
        .await?;
    let control_page =
        get_json(&harness.app, &control_cookie, &format!("{VDCS}?limit=100")).await?;
    assert_eq!(
        total(&control_page),
        db_total as u64,
        "a foreign class deny must not narrow VDCs"
    );
    assert!(item_ids(&control_page).contains(&first.to_string()));
    assert_eq!(
        get_status(&harness.app, &control_cookie, &format!("{VDCS}/{first}")).await?,
        StatusCode::OK
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

const VDCS_WRITE: &str = "/api/v1/inventory/virtual-device-contexts";

/// A typed VDC policy seeded directly (matrix coarse ⇒ not publicly authorable).
async fn typed_vdc_policy(
    pool: &sqlx::PgPool,
    user: Uuid,
    name: &str,
    effect: &str,
    action: &str,
) -> TestResult {
    sqlx::query("INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, subjects, resources, enabled) VALUES ($1, $2, $3, $4, '[\"INVENTORY\"]'::jsonb, $5, $6, '[]'::jsonb, true)")
        .bind(Uuid::now_v7()).bind(name).bind(effect).bind(json!([action]))
        .bind(json!({"attributes": {"object_type": VDC_TOKEN}}))
        .bind(json!([format!("user:{user}")]))
        .execute(pool).await?;
    bump_policy_cache().await
}

async fn seed_device(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let (device, _name) = common::seed_device(pool, prefix).await?;
    Ok(device)
}

async fn seed_ip(pool: &sqlx::PgPool, prefix: &str, address: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let dns = format!("{prefix}-{}", unique_suffix());
    sqlx::query("INSERT INTO ipam_ipaddress (id, custom_field_data, address, status, dns_name, description, comments) VALUES ($1, '{}'::jsonb, $2::inet, 'active', $3, '', '')")
        .bind(id).bind(address).bind(&dns).execute(pool).await?;
    Ok(id)
}

async fn post_json(
    app: &Router,
    cookie: &str,
    path: &str,
    body: Value,
) -> TestResult<(StatusCode, Value)> {
    let payload = body.to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        path,
        Some(payload.as_str()),
        Some(cookie),
        None,
    )
    .await?;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok((status, value))
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vdc_write_create_is_conditional_and_bulk_reports_validation() -> TestResult {
    let harness = isolated_app::harness("pip368_vdc_write", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (user, username) = seed_restricted_user(&pool, "pip368-vdc-write-create").await?;
    typed_vdc_policy(
        &pool,
        user,
        "pip368 vdc conditional create",
        "allow",
        "CREATE",
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let (status, body) = post_json(
        &harness.app,
        &cookie,
        VDCS_WRITE,
        json!({"name": format!("vdc-conditional-{}", unique_suffix()), "status": "active"}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");
    assert!(body["id"].is_string());

    let valid = format!("vdc-bulk-{}", unique_suffix());
    let (status, body) = post_json(
        &harness.app,
        &cookie,
        &format!("{VDCS_WRITE}/bulk"),
        json!({"items": [
            {"name": valid, "status": "active"},
            {"name": "", "status": "active"},
        ]}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk status");
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(1),
        "one created item"
    );
    assert_eq!(
        body["errors"].as_array().map(Vec::len),
        Some(1),
        "one payload validation error"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_virtualdevicecontext WHERE name = $1")
            .bind(&valid)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 1, "the valid item persisted");
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vdc_write_changed_ref_read_denial_leaves_db_unchanged() -> TestResult {
    let harness = isolated_app::harness("pip368_vdc_write", 8).await?;
    let pool = harness.state.db_pool.clone();
    let device = seed_device(&pool, "pip368-vdc-write-ref").await?;
    let ip = seed_ip(&pool, "pip368-vdc-write-ref", "198.51.100.7").await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-vdc-write-ref").await?;
    typed_vdc_policy(&pool, user, "pip368 vdc ref create", "allow", "CREATE").await?;
    typed_vdc_policy(&pool, user, "pip368 vdc ref update", "allow", "UPDATE").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 vdc ref read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_deny(user, "pip368 vdc device deny", device),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_deny(user, "pip368 vdc ip deny", ip),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let (status, _) = post_json(
        &harness.app,
        &cookie,
        VDCS_WRITE,
        json!({"name": format!("vdc-ref-denied-{}", unique_suffix()), "status": "active", "device_id": device.to_string()}),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "unreadable device reference denial"
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_virtualdevicecontext WHERE device_id = $1")
            .bind(device)
            .fetch_one(&pool)
            .await?;
    assert_eq!(rows, 0, "denied create persists no row");

    let name = format!("vdc-ref-ok-{}", unique_suffix());
    let (status, created) = post_json(
        &harness.app,
        &cookie,
        VDCS_WRITE,
        json!({"name": name, "status": "active"}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "reference-free create status");
    let id = created["id"].as_str().ok_or("vdc id")?;

    let payload =
        json!({"name": name, "status": "active", "primary_ip4_id": ip.to_string()}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{VDCS_WRITE}/{id}"),
        Some(payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "unreadable IP reference denial"
    );
    let stored_ip: Option<Uuid> =
        sqlx::query_scalar("SELECT primary_ip4_id FROM dcim_virtualdevicecontext WHERE id = $1")
            .bind(Uuid::parse_str(id)?)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_ip, None,
        "denied update keeps the stored pointer unchanged"
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vdc_write_update_and_delete_are_mutation_only_and_hide_ip_label() -> TestResult {
    let harness = isolated_app::harness("pip368_vdc_write", 8).await?;
    let pool = harness.state.db_pool.clone();
    let ip = seed_ip(&pool, "pip368-vdc-label", "198.51.100.9").await?;
    let id = Uuid::now_v7();
    let name = format!("vdc-mutation-{}", unique_suffix());
    sqlx::query("INSERT INTO dcim_virtualdevicecontext (id, custom_field_data, description, name, status, comments, primary_ip4_id) VALUES ($1, $2, '', $3, 'active', '', $4)")
        .bind(id).bind(json!({"vdc_note": "kept"})).bind(&name).bind(ip)
        .execute(&pool).await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-vdc-mutate").await?;
    typed_vdc_policy(&pool, user, "pip368 vdc update allow", "allow", "UPDATE").await?;
    let (deny_user, deny_username) = seed_restricted_user(&pool, "pip368-vdc-denydel").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": "pip368 vdc delete deny",
            "effect": "deny",
            "actions": ["DELETE"],
            "resource_types": ["inventory"],
            "resources": [format!("inventory:{id}")],
            "subjects": [format!("user:{deny_user}")],
            "enabled": true
        }),
    )
    .await?;
    typed_vdc_policy(
        &pool,
        deny_user,
        "pip368 vdc deny-del read",
        "allow",
        "READ",
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // Update with UPDATE authority only: no standalone Read, unchanged IP ref.
    let payload = json!({
        "name": format!("vdc-mutation-renamed-{}", unique_suffix()),
        "status": "active",
        "primary_ip4_id": ip.to_string(),
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{VDCS_WRITE}/{id}"),
        Some(payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert!(body["id"].is_string());
    let stored_cf: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_virtualdevicecontext WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_cf["vdc_note"],
        json!("kept"),
        "custom fields preserved"
    );

    // Observation authority granted after the mutation: the IP label is hidden
    // while the structural pointer id stays.
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 vdc observe"),
    )
    .await?;
    // The broad Inventory allow also covers ipam rows, so the IP LABEL scope is
    // narrowed with a class deny (direct fixture, not publicly authorable until
    // adoption); the VDC class itself stays readable.
    typed_read_deny(&pool, user, "pip368 vdc ip label deny", "ipam.ipaddress").await?;
    let page = get_json(&harness.app, &cookie, &format!("{VDCS}?limit=100")).await?;
    let listed = page["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"] == json!(id.to_string()))
        })
        .cloned()
        .unwrap_or(Value::Null);
    assert_eq!(
        listed["primary_ip4_id"],
        json!(ip.to_string()),
        "structural IP id retained"
    );
    assert!(
        listed["primary_ip4"].is_null(),
        "unreadable IP label withheld"
    );

    let deny_cookie = login(&harness.app, &deny_username).await?;
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{VDCS_WRITE}/{id}"),
        None,
        Some(&deny_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let still_there: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_virtualdevicecontext WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(still_there, 1, "denied delete keeps the row");
    isolated_app::shutdown(harness).await?;
    Ok(())
}
