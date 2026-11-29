//! PIP-368: FHRP group (`ipam.fhrpgroup`) and FHRP group assignment
//! (`ipam.fhrpgroupassignment`) object-policy enforcement.
//!
//! The group is an adopted typed class whose only declared attribute key is
//! `protocol`; the assignment is its own registered coarse class and row
//! identity, and the group/interface attachments are reference reads. Every case
//! uses the real router and the real policy evaluator. Every case is `#[ignore]`
//! and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const GROUPS: &str = "/api/v1/inventory/fhrp-groups";
const ASSIGNMENTS: &str = "/api/v1/inventory/fhrp-group-assignments";
const OWNERS: &str = "/api/v1/inventory/owners";
const INTERFACES: &str = "/api/v1/inventory/interfaces";
const FHRP_GROUP_TOKEN: &str = "ipam.fhrpgroup";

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

async fn publish_policy(app: &Router, admin: &str, body: &Value) -> TestResult<()> {
    let payload = body.to_string();
    let (status, response) = common::request_with_auth(
        app,
        "POST",
        "/api/v1/admin/access-control/policies",
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if !status.is_success() {
        return Err(format!("policy create answered {status}: {response:?}").into());
    }
    Ok(())
}

fn inventory_allow(user: Uuid, name: &str, actions: &[&str]) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": actions,
        "resource_types": ["inventory"],
        "resources": ["*"],
        "subjects": [format!("user:{user}")],
        "enabled": true
    })
}

fn inventory_scoped_actions(
    user: Uuid,
    name: &str,
    effect: &str,
    actions: &[&str],
    ids: &[Uuid],
) -> Value {
    let resources: Vec<String> = ids.iter().map(|id| format!("inventory:{id}")).collect();
    json!({
        "name": name,
        "effect": effect,
        "actions": actions,
        "resource_types": ["inventory"],
        "resources": resources,
        "subjects": [format!("user:{user}")],
        "enabled": true
    })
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

/// A typed `object_type`-discriminated allow seeded directly and labelled for
/// that reason; the cache is bumped. `ipam.fhrpgroup` is adopted, so its declared
/// `protocol` key reaches the evaluator through this fixture.
async fn typed_policy(
    pool: &sqlx::PgPool,
    user: Uuid,
    name: &str,
    action: &str,
    attributes: Value,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) \
         VALUES ($1, $2, 'allow', $3, '[\"INVENTORY\"]'::jsonb, $4, $5, '[]'::jsonb, true)",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(json!([action]))
    .bind(json!({"attributes": attributes}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await
}

async fn request(
    app: &Router,
    cookie: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> TestResult<(StatusCode, Value)> {
    let payload = body.map(|value| value.to_string());
    let (status, bytes) =
        common::request_with_auth(app, method, path, payload.as_deref(), Some(cookie), None)
            .await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, value))
}

fn item_ids(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

async fn create_owner(app: &Router, cookie: &str, name: &str) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        OWNERS,
        Some(json!({"name": name, "description": ""})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("owner create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("owner id")?)?)
}

async fn create_group(
    app: &Router,
    cookie: &str,
    name: &str,
    group_id: i16,
    protocol: &str,
    owner: Option<Uuid>,
) -> TestResult<Uuid> {
    let mut body = json!({
        "group_id": group_id,
        "name": name,
        "protocol": protocol,
        "description": format!("{name} description"),
        "comments": "",
    });
    if let Some(owner) = owner {
        body["owner_id"] = json!(owner.to_string());
    }
    let (status, created) = request(app, cookie, "POST", GROUPS, Some(body)).await?;
    if status != StatusCode::CREATED {
        return Err(format!("fhrp group create answered {status}: {created}").into());
    }
    Ok(Uuid::parse_str(created["id"].as_str().ok_or("group id")?)?)
}

async fn create_interface(
    app: &Router,
    cookie: &str,
    device_id: Uuid,
    name: &str,
) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        INTERFACES,
        Some(json!({"device_id": device_id, "name": name})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("interface create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("interface id")?)?)
}

async fn create_assignment(
    app: &Router,
    cookie: &str,
    group_id: Uuid,
    interface_type: &str,
    interface_id: Uuid,
    priority: i16,
) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        ASSIGNMENTS,
        Some(assignment_body(
            group_id,
            interface_type,
            interface_id,
            priority,
        )),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("assignment create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(
        body["id"].as_str().ok_or("assignment id")?,
    )?)
}

fn assignment_body(
    group_id: Uuid,
    interface_type: &str,
    interface_id: Uuid,
    priority: i16,
) -> Value {
    json!({
        "group_id": group_id.to_string(),
        "interface_type": interface_type,
        "interface_id": interface_id.to_string(),
        "priority": priority,
    })
}

async fn assignment_count(
    pool: &sqlx::PgPool,
    group_id: Uuid,
    interface_id: Uuid,
) -> TestResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM ipam_fhrpgroupassignment WHERE group_id=$1 AND interface_id=$2",
    )
    .bind(group_id)
    .bind(interface_id)
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn fhrp_group_read_scope_counts_search_filters_and_protocol_grant() -> TestResult {
    let harness = isolated_app::harness("pip368_fhrp", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let owner = create_owner(
        &harness.app,
        &harness.cookie,
        &format!("pip368_fhrp-own-{suffix}"),
    )
    .await?;
    let alpha_name = format!("pip368_fhrp-alpha-{suffix}");
    let alpha = create_group(
        &harness.app,
        &harness.cookie,
        &alpha_name,
        10,
        "vrrp3",
        Some(owner),
    )
    .await?;
    let beta = create_group(
        &harness.app,
        &harness.cookie,
        &format!("pip368_fhrp-beta-{suffix}"),
        20,
        "vrrp3",
        None,
    )
    .await?;
    let gamma = create_group(
        &harness.app,
        &harness.cookie,
        &format!("pip368_fhrp-gamma-{suffix}"),
        30,
        "hsrp",
        None,
    )
    .await?;

    // The admin read is the full visible set with its filtered total.
    let (status, all) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{GROUPS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "admin list: {all}");
    assert_eq!(total(&all), 3);
    assert_eq!(
        item_ids(&all),
        vec![alpha.to_string(), beta.to_string(), gamma.to_string()],
        "default ordering is group_id ascending"
    );

    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{GROUPS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "admin detail: {detail}");
    assert_eq!(detail["id"], json!(alpha.to_string()));
    assert_eq!(detail["protocol"], json!("vrrp3"));
    assert_eq!(detail["owner_id"], json!(owner.to_string()));

    // Search, declared filters and ordering keep their exact semantics.
    let (status, searched) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{GROUPS}?search={alpha_name}&limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "search: {searched}");
    assert_eq!(total(&searched), 1);
    assert_eq!(item_ids(&searched), vec![alpha.to_string()]);

    let (status, by_owner) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{GROUPS}?owner_id={owner}&limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "owner filter: {by_owner}");
    assert_eq!(total(&by_owner), 1);
    assert_eq!(item_ids(&by_owner), vec![alpha.to_string()]);

    let (status, by_protocol) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{GROUPS}?protocol=vrrp3&limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "protocol filter: {by_protocol}");
    assert_eq!(total(&by_protocol), 2);

    let (status, sorted) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{GROUPS}?sort=group_id&order=desc&limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "descending sort: {sorted}");
    assert_eq!(
        item_ids(&sorted),
        vec![gamma.to_string(), beta.to_string(), alpha.to_string()]
    );

    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{GROUPS}?protocol=invalid"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // An object-scoped Read grant renders exactly its own row; every other row
    // reads as missing.
    let (reader, reader_username) = seed_restricted_user(&pool, "pip368-fhrp-reader").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            reader,
            &format!("pip368 fhrp read {reader}"),
            "allow",
            &["READ"],
            &[alpha],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, scoped) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "scoped list: {scoped}");
    assert_eq!(total(&scoped), 1);
    assert_eq!(item_ids(&scoped), vec![alpha.to_string()]);
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let (status, hidden) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}/{beta}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "hidden detail: {hidden}");

    // A protocol-keyed grant actually filters stored rows: only the `vrrp3`
    // groups are visible, and an `hsrp` detail is hidden.
    let (proto_reader, proto_username) = seed_restricted_user(&pool, "pip368-fhrp-proto").await?;
    typed_policy(
        &pool,
        proto_reader,
        &format!("pip368 fhrp proto {proto_reader}"),
        "READ",
        json!({"object_type": FHRP_GROUP_TOKEN, "protocol": "vrrp3"}),
    )
    .await?;
    let proto_cookie = login(&harness.app, &proto_username).await?;
    let (status, proto_list) = request(
        &harness.app,
        &proto_cookie,
        "GET",
        &format!("{GROUPS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "protocol grant list: {proto_list}");
    assert_eq!(total(&proto_list), 2, "only vrrp3 rows are visible");
    assert_eq!(
        item_ids(&proto_list),
        vec![alpha.to_string(), beta.to_string()]
    );
    let (status, _) = request(
        &harness.app,
        &proto_cookie,
        "GET",
        &format!("{GROUPS}/{gamma}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // No Read grant at all is a 403, not an empty page.
    let (_nobody, nobody_username) = seed_restricted_user(&pool, "pip368-fhrp-nobody").await?;
    let nobody_cookie = login(&harness.app, &nobody_username).await?;
    let (status, denial) = request(
        &harness.app,
        &nobody_cookie,
        "GET",
        &format!("{GROUPS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no grant: {denial}");
    let (status, _) = request(
        &harness.app,
        &nobody_cookie,
        "GET",
        &format!("{GROUPS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A granted but empty match is a 200 with the filtered total.
    let (empty_reader, empty_username) = seed_restricted_user(&pool, "pip368-fhrp-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            empty_reader,
            &format!("pip368 fhrp empty {empty_reader}"),
            "allow",
            &["READ"],
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_username).await?;
    let (status, empty) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{GROUPS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "empty page: {empty}");
    assert_eq!(total(&empty), 0);
    assert!(item_ids(&empty).is_empty());

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn fhrp_group_update_only_and_delete_only_use_stored_identity() -> TestResult {
    let harness = isolated_app::harness("pip368_fhrp", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let group = create_group(
        &harness.app,
        &harness.cookie,
        &format!("pip368_fhrp-store-{suffix}"),
        10,
        "vrrp3",
        None,
    )
    .await?;

    let (writer, writer_username) = seed_restricted_user(&pool, "pip368-fhrp-writer").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            writer,
            &format!("pip368 fhrp update {writer}"),
            "allow",
            &["UPDATE"],
            &[group],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_username).await?;

    // Update-only is enough: the stored preimage decides the object.
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{GROUPS}/{group}"),
        Some(json!({
            "group_id": 11,
            "name": format!("pip368_fhrp-store-{suffix}-updated"),
            "protocol": "hsrp",
            "description": "stored echo",
            "comments": "",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "update-only write: {updated}");
    assert_eq!(updated["id"], json!(group.to_string()));
    let stored: (i16, String, String) =
        sqlx::query_as("SELECT group_id, protocol, name FROM ipam_fhrpgroup WHERE id=$1")
            .bind(group)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored.0, 11);
    assert_eq!(stored.1, "hsrp");
    assert_eq!(updated["group_id"], json!(stored.0));
    assert_eq!(updated["protocol"], json!(stored.1));
    assert_eq!(updated["name"], json!(stored.2));

    let (deleter, deleter_username) = seed_restricted_user(&pool, "pip368-fhrp-deleter").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            deleter,
            &format!("pip368 fhrp delete {deleter}"),
            "allow",
            &["DELETE"],
            &[group],
        ),
    )
    .await?;
    let deleter_cookie = login(&harness.app, &deleter_username).await?;
    let (status, body) = request(
        &harness.app,
        &deleter_cookie,
        "DELETE",
        &format!("{GROUPS}/{group}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "delete-only write: {body}");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_fhrpgroup WHERE id=$1")
        .bind(group)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn fhrp_assignment_read_scope_counts_and_hidden_rows() -> TestResult {
    let harness = isolated_app::harness("pip368_fhrp", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_id, _) = common::seed_device(&pool, "pip368_fhrp").await?;
    let interface = create_interface(
        &harness.app,
        &harness.cookie,
        device_id,
        &format!("pip368_fhrp-iface-{suffix}"),
    )
    .await?;
    let group_a = create_group(
        &harness.app,
        &harness.cookie,
        &format!("pip368_fhrp-asg-a-{suffix}"),
        10,
        "vrrp3",
        None,
    )
    .await?;
    let group_b = create_group(
        &harness.app,
        &harness.cookie,
        &format!("pip368_fhrp-asg-b-{suffix}"),
        20,
        "hsrp",
        None,
    )
    .await?;
    let first = create_assignment(
        &harness.app,
        &harness.cookie,
        group_a,
        "dcim.interface",
        interface,
        10,
    )
    .await?;
    let second = create_assignment(
        &harness.app,
        &harness.cookie,
        group_b,
        "dcim.interface",
        interface,
        20,
    )
    .await?;

    let (status, all) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "admin list: {all}");
    assert_eq!(total(&all), 2);

    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{first}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "admin detail: {detail}");
    assert_eq!(detail["id"], json!(first.to_string()));
    assert_eq!(detail["group_id"], json!(group_a.to_string()));
    assert_eq!(detail["interface_id"], json!(interface.to_string()));
    assert_eq!(detail["interface_type"], json!("dcim.interface"));

    let (reader, reader_username) = seed_restricted_user(&pool, "pip368-fhrp-asg").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            reader,
            &format!("pip368 fhrp asg read {reader}"),
            "allow",
            &["READ"],
            &[first],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, scoped) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "scoped list: {scoped}");
    assert_eq!(total(&scoped), 1);
    assert_eq!(item_ids(&scoped), vec![first.to_string()]);
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{first}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let (status, hidden) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{second}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "hidden detail: {hidden}");

    let (_nobody, nobody_username) = seed_restricted_user(&pool, "pip368-fhrp-asg-no").await?;
    let nobody_cookie = login(&harness.app, &nobody_username).await?;
    let (status, denial) = request(
        &harness.app,
        &nobody_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no grant: {denial}");

    let (empty_reader, empty_username) =
        seed_restricted_user(&pool, "pip368-fhrp-asg-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            empty_reader,
            &format!("pip368 fhrp asg empty {empty_reader}"),
            "allow",
            &["READ"],
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_username).await?;
    let (status, empty) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "empty page: {empty}");
    assert_eq!(total(&empty), 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn fhrp_assignment_reference_reads_and_stored_echo() -> TestResult {
    let harness = isolated_app::harness("pip368_fhrp", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_id, _) = common::seed_device(&pool, "pip368_fhrp").await?;
    let interface = create_interface(
        &harness.app,
        &harness.cookie,
        device_id,
        &format!("pip368_fhrp-ref0-{suffix}"),
    )
    .await?;
    let unreadable_interface = create_interface(
        &harness.app,
        &harness.cookie,
        device_id,
        &format!("pip368_fhrp-ref1-{suffix}"),
    )
    .await?;
    let second_interface = create_interface(
        &harness.app,
        &harness.cookie,
        device_id,
        &format!("pip368_fhrp-ref2-{suffix}"),
    )
    .await?;
    let group_a = create_group(
        &harness.app,
        &harness.cookie,
        &format!("pip368_fhrp-ref-a-{suffix}"),
        10,
        "vrrp3",
        None,
    )
    .await?;
    let group_b = create_group(
        &harness.app,
        &harness.cookie,
        &format!("pip368_fhrp-ref-b-{suffix}"),
        20,
        "hsrp",
        None,
    )
    .await?;

    let (creator, creator_username) = seed_restricted_user(&pool, "pip368-fhrp-ref-c").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            creator,
            &format!("pip368 fhrp asg create {creator}"),
            &["CREATE"],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            creator,
            &format!("pip368 fhrp asg create refs {creator}"),
            "allow",
            &["READ"],
            &[group_a, interface],
        ),
    )
    .await?;
    let creator_cookie = login(&harness.app, &creator_username).await?;

    // The readable pair creates with only assignment Create, group Read and
    // interface Read. The interface's Device is neither read nor a connection
    // target here: a structural interface reference needs no host authority.

    // An unreadable new group is refused before the insert.
    let (status, body) = request(
        &harness.app,
        &creator_cookie,
        "POST",
        ASSIGNMENTS,
        Some(assignment_body(group_b, "dcim.interface", interface, 1)),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "unreadable group: {body}");
    assert_eq!(assignment_count(&pool, group_b, interface).await?, 0);

    // An unreadable new interface is refused before the insert.
    let (status, body) = request(
        &harness.app,
        &creator_cookie,
        "POST",
        ASSIGNMENTS,
        Some(assignment_body(
            group_a,
            "dcim.interface",
            unreadable_interface,
            2,
        )),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "unreadable interface: {body}"
    );
    assert_eq!(
        assignment_count(&pool, group_a, unreadable_interface).await?,
        0
    );

    // The readable pair persists and its response is the stored row.
    let (status, created) = request(
        &harness.app,
        &creator_cookie,
        "POST",
        ASSIGNMENTS,
        Some(assignment_body(group_a, "dcim.interface", interface, 3)),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "readable pair: {created}");
    let assignment = Uuid::parse_str(created["id"].as_str().ok_or("assignment id")?)?;
    let (status, fetched) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{assignment}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "stored echo: {fetched}");
    assert_eq!(fetched, created);

    // Update-only, no reference Read: an unchanged pair needs no Read.
    let (updater, updater_username) = seed_restricted_user(&pool, "pip368-fhrp-ref-u").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            updater,
            &format!("pip368 fhrp asg update {updater}"),
            "allow",
            &["UPDATE"],
            &[assignment],
        ),
    )
    .await?;
    let updater_cookie = login(&harness.app, &updater_username).await?;
    let (status, updated) = request(
        &harness.app,
        &updater_cookie,
        "PUT",
        &format!("{ASSIGNMENTS}/{assignment}"),
        Some(assignment_body(group_a, "dcim.interface", interface, 200)),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "unchanged pair update: {updated}");
    assert_eq!(updated["priority"], json!(200));

    // A changed group needs its own Read and is refused with no write.
    let (status, body) = request(
        &harness.app,
        &updater_cookie,
        "PUT",
        &format!("{ASSIGNMENTS}/{assignment}"),
        Some(assignment_body(group_b, "dcim.interface", interface, 250)),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "changed group: {body}");
    let stored: (Uuid, i16) =
        sqlx::query_as("SELECT group_id, priority FROM ipam_fhrpgroupassignment WHERE id=$1")
            .bind(assignment)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored.0, group_a);
    assert_eq!(stored.1, 200);

    // The same changed pair succeeds once the group is readable.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            updater,
            &format!("pip368 fhrp asg update refs {updater}"),
            "allow",
            &["READ"],
            &[group_b],
        ),
    )
    .await?;
    let (status, updated) = request(
        &harness.app,
        &updater_cookie,
        "PUT",
        &format!("{ASSIGNMENTS}/{assignment}"),
        Some(assignment_body(group_b, "dcim.interface", interface, 250)),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "granted changed group: {updated}");
    assert_eq!(updated["group_id"], json!(group_b.to_string()));
    assert_eq!(updated["priority"], json!(250));

    // A changed interface needs its own interface Read, and only that: no
    // Device Inventory Read and no connection-target grant are required.
    let (status, body) = request(
        &harness.app,
        &updater_cookie,
        "PUT",
        &format!("{ASSIGNMENTS}/{assignment}"),
        Some(assignment_body(
            group_b,
            "dcim.interface",
            second_interface,
            251,
        )),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "unreadable changed interface: {body}"
    );
    let stored_interface: Uuid =
        sqlx::query_scalar("SELECT interface_id FROM ipam_fhrpgroupassignment WHERE id=$1")
            .bind(assignment)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_interface, interface);

    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            updater,
            &format!("pip368 fhrp asg update interface {updater}"),
            "allow",
            &["READ"],
            &[second_interface],
        ),
    )
    .await?;
    let (status, updated) = request(
        &harness.app,
        &updater_cookie,
        "PUT",
        &format!("{ASSIGNMENTS}/{assignment}"),
        Some(assignment_body(
            group_b,
            "dcim.interface",
            second_interface,
            251,
        )),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "granted changed interface without host or CT authority: {updated}"
    );
    assert_eq!(updated["interface_id"], json!(second_interface.to_string()));
    assert_eq!(updated["priority"], json!(251));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn fhrp_assignment_bulk_partial_success_and_no_create_no_write() -> TestResult {
    let harness = isolated_app::harness("pip368_fhrp", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_id, _) = common::seed_device(&pool, "pip368_fhrp").await?;
    let readable_a = create_interface(
        &harness.app,
        &harness.cookie,
        device_id,
        &format!("pip368_fhrp-bulk0-{suffix}"),
    )
    .await?;
    let readable_b = create_interface(
        &harness.app,
        &harness.cookie,
        device_id,
        &format!("pip368_fhrp-bulk1-{suffix}"),
    )
    .await?;
    let unreadable = create_interface(
        &harness.app,
        &harness.cookie,
        device_id,
        &format!("pip368_fhrp-bulk2-{suffix}"),
    )
    .await?;
    let group = create_group(
        &harness.app,
        &harness.cookie,
        &format!("pip368_fhrp-bulk-g-{suffix}"),
        10,
        "vrrp3",
        None,
    )
    .await?;

    let (writer, writer_username) = seed_restricted_user(&pool, "pip368-fhrp-bulk").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            writer,
            &format!("pip368 fhrp bulk create {writer}"),
            &["CREATE"],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            writer,
            &format!("pip368 fhrp bulk refs {writer}"),
            "allow",
            &["READ"],
            &[group, readable_a, readable_b],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_username).await?;

    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{ASSIGNMENTS}/bulk"),
        Some(json!({
            "items": [
                assignment_body(group, "dcim.interface", readable_a, 1),
                assignment_body(group, "dcim.interface", unreadable, 2),
                assignment_body(group, "dcim.interface", readable_b, 3),
            ]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk response: {bulk}");
    let created = bulk["created"].as_array().ok_or("created")?;
    let errors = bulk["errors"].as_array().ok_or("errors")?;
    assert_eq!(created.len(), 2, "two readable items persisted: {bulk}");
    assert_eq!(errors.len(), 1, "one readable refusal: {bulk}");
    assert_eq!(
        errors[0]["index"],
        json!(2),
        "the unreadable second item is reported at its one-based index: {bulk}"
    );
    assert_eq!(assignment_count(&pool, group, readable_a).await?, 1);
    assert_eq!(assignment_count(&pool, group, readable_b).await?, 1);
    assert_eq!(assignment_count(&pool, group, unreadable).await?, 0);

    // A caller with no Create grant writes nothing.
    let (nobody_user, nobody_username) = seed_restricted_user(&pool, "pip368-fhrp-bulk-no").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            nobody_user,
            &format!("pip368 fhrp bulk no-create refs {nobody_user}"),
            "allow",
            &["READ"],
            &[group, readable_a, device_id],
        ),
    )
    .await?;
    let nobody_cookie = login(&harness.app, &nobody_username).await?;
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_fhrpgroupassignment")
        .fetch_one(&pool)
        .await?;
    let (status, refusal) = request(
        &harness.app,
        &nobody_cookie,
        "POST",
        &format!("{ASSIGNMENTS}/bulk"),
        Some(json!({"items": [assignment_body(group, "dcim.interface", readable_a, 9)]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "no Create is a per-item error: {refusal}"
    );
    assert!(
        refusal["created"]
            .as_array()
            .is_some_and(|created| created.is_empty()),
        "a refused bulk creates nothing: {refusal}"
    );
    assert_eq!(
        refusal["errors"].as_array().map(|errors| errors.len()),
        Some(1),
        "the Create refusal is one per-item error: {refusal}"
    );
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_fhrpgroupassignment")
        .fetch_one(&pool)
        .await?;
    assert_eq!(before, after, "a refused bulk must write nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Take the `dcim` hardware-graph advisory lock in `holder` and return the
/// holder's backend pid, so a concurrent writer can be observed waiting on it.
async fn hold_hardware_graph(
    holder: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> TestResult<i32> {
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut **holder)
        .await?;
    Ok(sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut **holder)
        .await?)
}

/// Deterministic lock-wait predicate: true once a backend blocked by `holder_pid`
/// is waiting for an advisory lock.
async fn await_waiting_on(pool: &sqlx::PgPool, holder_pid: i32) -> TestResult {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                 WHERE l.locktype = 'advisory' AND NOT l.granted \
                   AND $1 = ANY(pg_blocking_pids(l.pid)))",
            )
            .bind(holder_pid)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn fhrp_assignment_token_scope_revalidated_while_waiting() -> TestResult {
    let harness = isolated_app::harness("pip368_fhrp", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_id, _) = common::seed_device(&pool, "pip368_fhrp").await?;
    let interface = create_interface(
        &harness.app,
        &harness.cookie,
        device_id,
        &format!("pip368_fhrp-pat-{suffix}"),
    )
    .await?;
    let group = create_group(
        &harness.app,
        &harness.cookie,
        &format!("pip368_fhrp-pat-g-{suffix}"),
        10,
        "vrrp3",
        None,
    )
    .await?;
    let assignment = create_assignment(
        &harness.app,
        &harness.cookie,
        group,
        "dcim.interface",
        interface,
        10,
    )
    .await?;

    let (status, token_body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 fhrp pat {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{assignment}")},
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{assignment}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "token create: {token_body}");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let token_id = Uuid::parse_str(bearer.split('_').nth(1).ok_or("token id")?)?;

    let mut holder = pool.begin().await?;
    let holder_pid = hold_hardware_graph(&mut holder).await?;
    let body = assignment_body(group, "dcim.interface", interface, 99).to_string();
    let pending = Request::builder()
        .method("PUT")
        .uri(format!("{ASSIGNMENTS}/{assignment}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::from(body))?;
    let app: Router = harness.app.clone();
    let waiting_writer = tokio::spawn(async move { app.oneshot(pending).await });
    await_waiting_on(&pool, holder_pid).await?;

    // Scope actions are stored in the canonical SCREAMING_SNAKE_CASE wire form.
    let narrowed = sqlx::query(
        "DELETE FROM auth_user_api_token_scope WHERE token_id = $1 AND action = 'UPDATE'",
    )
    .bind(token_id)
    .execute(&mut *holder)
    .await?
    .rows_affected();
    assert_eq!(
        narrowed, 1,
        "the update scope is removed while the token waits"
    );
    holder.commit().await?;

    let response = match tokio::time::timeout(Duration::from_secs(20), waiting_writer).await?? {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let denial: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an active token that lost Update is denied by the adapter: {denial}"
    );
    assert_eq!(
        denial["code"],
        json!("TOKEN_SCOPE_DENIED"),
        "the canonical scope denial, not a token lifecycle error: {denial}"
    );
    let stored_priority: i16 =
        sqlx::query_scalar("SELECT priority FROM ipam_fhrpgroupassignment WHERE id=$1")
            .bind(assignment)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_priority, 10, "the refused write changed nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
