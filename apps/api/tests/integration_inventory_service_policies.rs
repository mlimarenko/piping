//! PIP-368: `ipam.service` and `ipam.servicetemplate` reads are filtered by the
//! caller's typed Inventory row predicate, and every mutation is decided by the
//! canonical authorizer inside the writer transaction.
//!
//! Both classes are registered coarse public types: their closed policy
//! projection is the `object_type` discriminator and no attribute keys are
//! declared, so a typed constraint cannot narrow them below the whole class. The
//! cases below use the canonical object-scoped grants instead. A service's parent
//! is a reference: a newly attached Device or VirtualMachine additionally needs
//! the `Read × CONNECTION_TARGET` ceiling of its label projection, while an FHRP
//! group needs only its own typed `Read`.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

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

const SERVICES: &str = "/api/v1/inventory/services";
const SERVICE_TEMPLATES: &str = "/api/v1/inventory/service-templates";
const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// The exact service response row: eight keys, no invented field.
const SERVICE_KEYS: [&str; 8] = [
    "custom_fields",
    "description",
    "id",
    "ipaddresses",
    "name",
    "owner_id",
    "parent_object",
    "port_mappings",
];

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
        POLICIES,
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

/// An object/resource-level Inventory grant: no typed constraint.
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

/// A `Read x CONNECTION_TARGET` allow, used only where the label echo applies
/// that ceiling. It is never an attachment prerequisite.
fn connection_target_allow(user: Uuid, name: &str) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": ["READ"],
        "resource_types": ["connection_target"],
        "resources": ["*"],
        "subjects": [format!("user:{user}")],
        "enabled": true
    })
}

fn inventory_scoped(user: Uuid, name: &str, effect: &str, actions: &[&str], ids: &[Uuid]) -> Value {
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

async fn request_bearer(
    app: &Router,
    token: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> TestResult<(StatusCode, Value)> {
    let payload = body.map(|value| value.to_string());
    let (status, bytes) =
        common::request_with_auth(app, method, path, payload.as_deref(), None, Some(token)).await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, value))
}

fn response_keys(body: &Value) -> Vec<String> {
    let mut keys: Vec<String> = body
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys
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

fn item(body: &Value, id: Uuid) -> Value {
    body["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"] == json!(id.to_string()))
        })
        .cloned()
        .unwrap_or(Value::Null)
}

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

fn id_strings(ids: &[Uuid]) -> Vec<String> {
    ids.iter().map(Uuid::to_string).collect()
}

fn address() -> String {
    let mut bytes = *Uuid::now_v7().as_bytes();
    bytes[0] = 0xfd;
    format!("{}/128", std::net::Ipv6Addr::from(bytes))
}

fn target(object_type: &str, id: Uuid) -> Value {
    json!({"object_type": object_type, "object_id": id.to_string()})
}

async fn create_fhrp_group(app: &Router, cookie: &str, name: &str) -> TestResult<(Uuid, String)> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        "/api/v1/inventory/fhrp-groups",
        Some(json!({"name": name, "group_id": 92, "protocol": "vrrp3"})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("fhrp group create answered {status}: {body}").into());
    }
    let id = Uuid::parse_str(body["id"].as_str().ok_or("fhrp group id")?)?;
    Ok((id, name.to_string()))
}

async fn create_vm(app: &Router, cookie: &str, name: &str) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        "/api/v1/inventory/virtual_machines",
        Some(json!({"name": name})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("vm create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("vm id")?)?)
}

async fn create_ip(app: &Router, cookie: &str, assigned: Option<Value>) -> TestResult<Uuid> {
    let mut body = json!({"address": address()});
    if let Some(assigned) = assigned {
        body["assigned_object"] = assigned;
    }
    let (status, created) = request(
        app,
        cookie,
        "POST",
        "/api/v1/inventory/ip-addresses",
        Some(body),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("ip create answered {status}: {created}").into());
    }
    Ok(Uuid::parse_str(created["id"].as_str().ok_or("ip id")?)?)
}

#[allow(
    clippy::too_many_arguments,
    reason = "the fixture states the stored service row once so the roundtrip anchor stays explicit"
)]
async fn create_service(
    app: &Router,
    cookie: &str,
    name: &str,
    parent_type: &str,
    parent_id: Uuid,
    ipaddresses: &[Uuid],
    description: &str,
) -> TestResult<Uuid> {
    let (status, created) = request(
        app,
        cookie,
        "POST",
        SERVICES,
        Some(json!({
            "name": name,
            "port_mappings": ["tcp/80"],
            "parent_object": target(parent_type, parent_id),
            "description": description,
            "ipaddresses": id_strings(ipaddresses),
        })),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("service create answered {status}: {created}").into());
    }
    Ok(Uuid::parse_str(
        created["id"].as_str().ok_or("service id")?,
    )?)
}

/// The stored service row, so every response value is compared with the database
/// rather than with a restated fixture constant.
struct StoredService {
    name: String,
    port_mappings: Vec<String>,
    parent_object_type_id: Uuid,
    parent_object_id: Uuid,
    description: Option<String>,
    ipaddresses: Vec<Uuid>,
}

async fn stored_service(pool: &sqlx::PgPool, id: Uuid) -> TestResult<StoredService> {
    let row: (String, Vec<String>, Uuid, Uuid, Option<String>, Vec<Uuid>) = sqlx::query_as(
        "SELECT s.name, s.port_mappings, s.parent_object_type_id, s.parent_object_id, \
         s.description, \
         ARRAY(SELECT ipaddress_id FROM ipam_service_ipaddresses WHERE service_id=s.id \
               ORDER BY ipaddress_id) \
         FROM ipam_service s WHERE s.id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    Ok(StoredService {
        name: row.0,
        port_mappings: row.1,
        parent_object_type_id: row.2,
        parent_object_id: row.3,
        description: row.4,
        ipaddresses: row.5,
    })
}

async fn service_count_named(pool: &sqlx::PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM ipam_service WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn service_reads_apply_typed_scope_counts_filters_and_pat_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_service", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let admin = harness.cookie.clone();

    let (group_a, group_a_name) =
        create_fhrp_group(&harness.app, &admin, &format!("svc-grp-a-{suffix}")).await?;
    let (group_b, _) =
        create_fhrp_group(&harness.app, &admin, &format!("svc-grp-b-{suffix}")).await?;
    let (device, device_name) = common::seed_device(&pool, "pip368_service").await?;
    let ip_a = create_ip(
        &harness.app,
        &admin,
        Some(target("ipam.fhrpgroup", group_a)),
    )
    .await?;
    let ip_b = create_ip(
        &harness.app,
        &admin,
        Some(target("ipam.fhrpgroup", group_a)),
    )
    .await?;

    let alpha = create_service(
        &harness.app,
        &admin,
        &format!("svc-alpha-{suffix}"),
        "ipam.fhrpgroup",
        group_a,
        &[ip_b, ip_a],
        "alpha description",
    )
    .await?;
    let beta = create_service(
        &harness.app,
        &admin,
        &format!("svc-beta-{suffix}"),
        "ipam.fhrpgroup",
        group_b,
        &[],
        "beta description",
    )
    .await?;
    let gamma = create_service(
        &harness.app,
        &admin,
        &format!("svc-gamma-{suffix}"),
        "dcim.device",
        device,
        &[],
        "gamma description",
    )
    .await?;

    let stored_alpha = stored_service(&pool, alpha).await?;
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_service")
        .fetch_one(&pool)
        .await?;
    assert_eq!(db_total, 3);

    // The admin detail is the canonical projection and both bindings are the
    // ascending stored order, not the submitted order.
    let (status, detail) = request(
        &harness.app,
        &admin,
        "GET",
        &format!("{SERVICES}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "admin detail: {detail}");
    assert_eq!(response_keys(&detail), SERVICE_KEYS.to_vec());
    assert_eq!(detail["name"], json!(stored_alpha.name));
    assert_eq!(detail["port_mappings"], json!(stored_alpha.port_mappings));
    assert_eq!(detail["description"], json!(stored_alpha.description));
    assert_eq!(
        detail["ipaddresses"],
        json!(id_strings(&[
            std::cmp::min(ip_a, ip_b),
            std::cmp::max(ip_a, ip_b)
        ])),
        "bindings keep the stored ascending order"
    );
    assert_eq!(
        detail["parent_object"],
        json!({
            "object_type": "ipam.fhrpgroup",
            "object_id": group_a.to_string(),
            "label": group_a_name,
        })
    );
    let (status, device_detail) = request(
        &harness.app,
        &admin,
        "GET",
        &format!("{SERVICES}/{gamma}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "device-parent detail: {device_detail}"
    );
    assert_eq!(
        device_detail["parent_object"],
        json!({
            "object_type": "dcim.device",
            "object_id": device.to_string(),
            "label": device_name,
        })
    );

    // Declared search, parent filter and ordering keep their exact semantics.
    let all = request(
        &harness.app,
        &admin,
        "GET",
        &format!("{SERVICES}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&all), 3);
    assert_eq!(response_keys(&all["items"][0]), SERVICE_KEYS.to_vec());
    let searched = request(
        &harness.app,
        &admin,
        "GET",
        &format!("{SERVICES}?search=svc-alpha-{suffix}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&searched), 1);
    assert_eq!(item_ids(&searched), vec![alpha.to_string()]);
    let by_parent = request(
        &harness.app,
        &admin,
        "GET",
        &format!("{SERVICES}?parent_object_id={group_a}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&by_parent), 1);
    assert_eq!(item_ids(&by_parent), vec![alpha.to_string()]);
    let sorted = request(
        &harness.app,
        &admin,
        "GET",
        &format!("{SERVICES}?sort=name&order=desc&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&sorted), 3);
    assert_eq!(
        item_ids(&sorted),
        vec![gamma.to_string(), beta.to_string(), alpha.to_string()],
        "descending name order"
    );

    // A request with no Inventory read grant is refused, not answered with an
    // empty page, and does not confirm that a row exists.
    let (unanchored, unanchored_name) = seed_restricted_user(&pool, "pip368-svc-none").await?;
    let _ = unanchored;
    let unanchored_cookie = login(&harness.app, &unanchored_name).await?;
    let (status, body) = request(
        &harness.app,
        &unanchored_cookie,
        "GET",
        &format!("{SERVICES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "ungranted list: {body}");
    let (status, body) = request(
        &harness.app,
        &unanchored_cookie,
        "GET",
        &format!("{SERVICES}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "ungranted detail: {body}");

    // An object-scoped grant renders exactly its own row; the total counts the
    // visible set, and an unreadable row is missing rather than refused.
    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-svc-reader").await?;
    publish_policy(
        &harness.app,
        &admin,
        &inventory_scoped(
            reader,
            &format!("pip368 svc read {reader}"),
            "allow",
            &["READ"],
            &[alpha],
        ),
    )
    .await?;
    // The parent label is a referenced class: it resolves only with the FHRP
    // group's own typed Read. The row scope above is not a label grant.
    publish_policy(
        &harness.app,
        &admin,
        &inventory_scoped(
            reader,
            &format!("pip368 svc parent read {reader}"),
            "allow",
            &["READ"],
            &[group_a],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;
    let (status, scoped) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{SERVICES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "scoped list: {scoped}");
    assert_eq!(total(&scoped), 1);
    assert_eq!(item_ids(&scoped), vec![alpha.to_string()]);
    assert_eq!(
        item(&scoped, alpha)["parent_object"]["label"],
        json!(group_a_name)
    );
    let (status, body) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{SERVICES}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "scoped detail: {body}");
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{SERVICES}/{beta}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a hidden row is missing, never confirmed"
    );

    // A grant that matches no row is an empty page with the filtered total.
    let (empty_reader, empty_reader_name) = seed_restricted_user(&pool, "pip368-svc-empty").await?;
    publish_policy(
        &harness.app,
        &admin,
        &inventory_scoped(
            empty_reader,
            &format!("pip368 svc empty {empty_reader}"),
            "allow",
            &["READ"],
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_reader_name).await?;
    let (status, empty) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{SERVICES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "granted empty page: {empty}");
    assert_eq!(total(&empty), 0);
    assert_eq!(item_ids(&empty), Vec::<String>::new());
    let (status, _) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{SERVICES}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A Device parent's label is masked without the connection-target ceiling,
    // while the structural type and id stay.
    let (host_reader, host_reader_name) = seed_restricted_user(&pool, "pip368-svc-host").await?;
    publish_policy(
        &harness.app,
        &admin,
        &inventory_scoped(
            host_reader,
            &format!("pip368 svc host read {host_reader}"),
            "allow",
            &["READ"],
            &[gamma, device],
        ),
    )
    .await?;
    let host_cookie = login(&harness.app, &host_reader_name).await?;
    let (status, masked) = request(
        &harness.app,
        &host_cookie,
        "GET",
        &format!("{SERVICES}/{gamma}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "host-scoped detail: {masked}");
    assert_eq!(
        masked["parent_object"],
        json!({
            "object_type": "dcim.device",
            "object_id": device.to_string(),
            "label": Value::Null,
        }),
        "the connection-target ceiling withholds the Device label"
    );

    // A personal token's read scope narrows the rows of a subject that may read
    // everything: the token is a ceiling, not a second grant.
    let (status, token_body) = request(
        &harness.app,
        &admin,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 svc read token {suffix}"),
            "scopes": [{
                "action": "read",
                "resource_type": "inventory",
                "resource_pattern": format!("inventory:{alpha}"),
            }],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "token create: {token_body}");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let (status, scoped_by_token) = request_bearer(
        &harness.app,
        &bearer,
        "GET",
        &format!("{SERVICES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "token list: {scoped_by_token}");
    assert_eq!(total(&scoped_by_token), 1);
    assert_eq!(item_ids(&scoped_by_token), vec![alpha.to_string()]);
    let (status, body) = request_bearer(
        &harness.app,
        &bearer,
        "GET",
        &format!("{SERVICES}/{beta}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a row outside the token ceiling is missing: {body}"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn service_writer_decides_references_and_echoes_stored_state() -> TestResult {
    let harness = isolated_app::harness("pip368_service_w", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let admin = harness.cookie.clone();

    let (group_a, group_a_name) =
        create_fhrp_group(&harness.app, &admin, &format!("svcw-grp-a-{suffix}")).await?;
    let (group_b, _) =
        create_fhrp_group(&harness.app, &admin, &format!("svcw-grp-b-{suffix}")).await?;
    let (device, _) = common::seed_device(&pool, "pip368_service_w").await?;
    let vm = create_vm(&harness.app, &admin, &format!("svcw-vm-{suffix}")).await?;
    let ip_a = create_ip(
        &harness.app,
        &admin,
        Some(target("ipam.fhrpgroup", group_a)),
    )
    .await?;
    let ip_b = create_ip(
        &harness.app,
        &admin,
        Some(target("ipam.fhrpgroup", group_b)),
    )
    .await?;
    let ip_free = create_ip(&harness.app, &admin, None).await?;

    let service = create_service(
        &harness.app,
        &admin,
        &format!("svcw-alpha-{suffix}"),
        "ipam.fhrpgroup",
        group_a,
        &[ip_a],
        "before the writer",
    )
    .await?;
    let device_service = create_service(
        &harness.app,
        &admin,
        &format!("svcw-device-{suffix}"),
        "dcim.device",
        device,
        &[ip_free],
        "device parent before the writer",
    )
    .await?;
    let doomed = create_service(
        &harness.app,
        &admin,
        &format!("svcw-doomed-{suffix}"),
        "ipam.fhrpgroup",
        group_a,
        &[],
        "delete target",
    )
    .await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-svc-writer").await?;
    publish_policy(
        &harness.app,
        &admin,
        &inventory_scoped(
            writer,
            &format!("pip368 svc update {writer}"),
            "allow",
            &["UPDATE"],
            &[service, device_service],
        ),
    )
    .await?;
    // The Device row itself is readable; its connection-target leg is not.
    publish_policy(
        &harness.app,
        &admin,
        &inventory_scoped(
            writer,
            &format!("pip368 svc device read {writer}"),
            "allow",
            &["READ"],
            &[device],
        ),
    )
    .await?;
    // The unchanged FHRP parent keeps its label only while the caller may still
    // read it; the other group is deliberately left unreadable.
    publish_policy(
        &harness.app,
        &admin,
        &inventory_scoped(
            writer,
            &format!("pip368 svc group read {writer}"),
            "allow",
            &["READ"],
            &[group_a],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    // A new parent the caller cannot read is refused before any write.
    let (status, body) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{SERVICES}/{service}"),
        Some(json!({"parent_object": target("ipam.fhrpgroup", group_b)})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable new parent is refused: {body}"
    );
    assert_eq!(
        stored_service(&pool, service).await?.parent_object_id,
        group_a,
        "the refused update changed nothing"
    );

    // A newly attached binding the caller cannot read is refused as well.
    let (status, body) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{SERVICES}/{service}"),
        Some(json!({"ipaddresses": [ip_b.to_string()]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable new binding is refused: {body}"
    );
    assert_eq!(
        stored_service(&pool, service).await?.ipaddresses,
        vec![ip_a]
    );

    // The same reference stated again is unchanged: it needs no new Read.
    let (status, echoed) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{SERVICES}/{service}"),
        Some(json!({
            "parent_object": target("ipam.fhrpgroup", group_a),
            "ipaddresses": [ip_a.to_string()],
            "description": "written without a read right on the references",
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged reference needs no new read: {echoed}"
    );
    assert_eq!(
        echoed["parent_object"],
        json!({
            "object_type": "ipam.fhrpgroup",
            "object_id": group_a.to_string(),
            "label": group_a_name,
        })
    );

    // The echo is stored state: the port mapping is normalized by the product
    // validator and an omitted description keeps its stored value.
    let (status, echoed) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{SERVICES}/{service}"),
        Some(json!({"name": format!("svcw-renamed-{suffix}"), "port_mappings": ["TCP/443"]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "update echo: {echoed}");
    let stored = stored_service(&pool, service).await?;
    assert_eq!(stored.port_mappings, vec!["tcp/443".to_string()]);
    assert_eq!(echoed["port_mappings"], json!(stored.port_mappings));
    assert_eq!(echoed["name"], json!(stored.name));
    assert_eq!(
        echoed["description"],
        json!("written without a read right on the references"),
        "an omitted description keeps its stored value"
    );
    assert_eq!(
        stored.description.as_deref(),
        Some("written without a read right on the references")
    );
    let fhrp_group_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'ipam' AND model = 'fhrpgroup'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        (stored.parent_object_type_id, stored.parent_object_id),
        (fhrp_group_type_id, group_a),
        "the omitted parent keeps its stored content type and id"
    );

    // A Device parent whose label needs the connection-target ceiling: the
    // update is mutation-only, and the echo carries the structural parent with a
    // withheld label.
    let (status, masked) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{SERVICES}/{device_service}"),
        Some(json!({"description": "device parent written without a target read"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "device-parent update: {masked}");
    assert_eq!(
        masked["parent_object"],
        json!({
            "object_type": "dcim.device",
            "object_id": device.to_string(),
            "label": Value::Null,
        }),
        "the echo label follows the current connection-target authority"
    );
    let (status, admin_echo) = request(
        &harness.app,
        &admin,
        "GET",
        &format!("{SERVICES}/{device_service}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "admin echo: {admin_echo}");
    let device_name: String = sqlx::query_scalar("SELECT name FROM dcim_device WHERE id = $1")
        .bind(device)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        admin_echo["parent_object"]["label"],
        json!(device_name),
        "the stored parent is readable and only the label was withheld"
    );

    // A create that attaches a readable Device/VM parent needs only the target's
    // own Inventory Read. The connection-target ceiling is a label rule, not an
    // attachment prerequisite: the service is created and its parent label is
    // withheld until the caller also holds CT authority.
    let (creator, creator_name) = seed_restricted_user(&pool, "pip368-svc-creator").await?;
    publish_policy(
        &harness.app,
        &admin,
        &inventory_allow(
            creator,
            &format!("pip368 svc create {creator}"),
            &["CREATE"],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &admin,
        &inventory_scoped(
            creator,
            &format!("pip368 svc vm read {creator}"),
            "allow",
            &["READ"],
            &[vm],
        ),
    )
    .await?;
    let creator_cookie = login(&harness.app, &creator_name).await?;
    let vm_parent_name = format!("svcw-vm-parent-{suffix}");
    let (status, body) = request(
        &harness.app,
        &creator_cookie,
        "POST",
        SERVICES,
        Some(json!({
            "name": vm_parent_name,
            "port_mappings": ["tcp/80"],
            "parent_object": target("virtualization.virtualmachine", vm),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a readable VM parent without CT is an authorized attachment: {body}"
    );
    assert_eq!(
        body["parent_object"],
        json!({
            "object_type": "virtualization.virtualmachine",
            "object_id": vm.to_string(),
            "label": Value::Null,
        }),
        "the label is withheld without CT while the create stands: {body}"
    );
    assert_eq!(service_count_named(&pool, &vm_parent_name).await?, 1);

    let vm_name: String =
        sqlx::query_scalar("SELECT name FROM virtualization_virtualmachine WHERE id = $1")
            .bind(vm)
            .fetch_one(&pool)
            .await?;
    publish_policy(
        &harness.app,
        &admin,
        &connection_target_allow(creator, &format!("pip368 svc creator ct {creator}")),
    )
    .await?;
    let vm_parent_with_ct_name = format!("svcw-vm-parent-ct-{suffix}");
    let (status, body) = request(
        &harness.app,
        &creator_cookie,
        "POST",
        SERVICES,
        Some(json!({
            "name": vm_parent_with_ct_name,
            "port_mappings": ["tcp/80"],
            "parent_object": target("virtualization.virtualmachine", vm),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the same VM attachment with CT: {body}"
    );
    assert_eq!(
        body["parent_object"]["label"],
        json!(vm_name),
        "the current CT authority resolves the parent label: {body}"
    );

    // A target the caller cannot read is still refused and writes no row.
    let unreadable_vm = create_vm(
        &harness.app,
        &admin,
        &format!("svcw-vm-unreadable-{suffix}"),
    )
    .await?;
    let unreadable_vm_name = format!("svcw-vm-unreadable-parent-{suffix}");
    let (status, body) = request(
        &harness.app,
        &creator_cookie,
        "POST",
        SERVICES,
        Some(json!({
            "name": unreadable_vm_name,
            "port_mappings": ["tcp/80"],
            "parent_object": target("virtualization.virtualmachine", unreadable_vm),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable new VirtualMachine parent is refused: {body}"
    );
    assert_eq!(
        service_count_named(&pool, &unreadable_vm_name).await?,
        0,
        "a refused create writes no candidate row"
    );

    // Delete is its own decision and needs no parent Read.
    let (deleter, deleter_name) = seed_restricted_user(&pool, "pip368-svc-deleter").await?;
    publish_policy(
        &harness.app,
        &admin,
        &inventory_scoped(
            deleter,
            &format!("pip368 svc delete {deleter}"),
            "allow",
            &["DELETE"],
            &[doomed],
        ),
    )
    .await?;
    let deleter_cookie = login(&harness.app, &deleter_name).await?;
    let (status, _) = request(
        &harness.app,
        &deleter_cookie,
        "DELETE",
        &format!("{SERVICES}/{service}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");
    let (status, _) = request(
        &harness.app,
        &deleter_cookie,
        "DELETE",
        &format!("{SERVICES}/{doomed}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    let (status, _) = request(
        &harness.app,
        &admin,
        "GET",
        &format!("{SERVICES}/{doomed}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "the delete is committed");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn service_bulk_reports_partial_success_and_refuses_unauthorized_batches() -> TestResult {
    let harness = isolated_app::harness("pip368_service_b", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let admin = harness.cookie.clone();

    let (group, group_name) =
        create_fhrp_group(&harness.app, &admin, &format!("svcb-grp-{suffix}")).await?;

    let (creator, creator_name) = seed_restricted_user(&pool, "pip368-svc-bulk").await?;
    publish_policy(
        &harness.app,
        &admin,
        &inventory_allow(
            creator,
            &format!("pip368 svc bulk create {creator}"),
            &["CREATE"],
        ),
    )
    .await?;
    // Bulk Create is only the object decision; each item's FHRP parent is a
    // newly attached reference that needs its own persisted Read.
    publish_policy(
        &harness.app,
        &admin,
        &inventory_scoped(
            creator,
            &format!("pip368 svc bulk parent read {creator}"),
            "allow",
            &["READ"],
            &[group],
        ),
    )
    .await?;
    let creator_cookie = login(&harness.app, &creator_name).await?;

    let valid_a = format!("svcb-a-{suffix}");
    let invalid = format!("svcb-b-{suffix}");
    let valid_c = format!("svcb-c-{suffix}");
    let (status, body) = request(
        &harness.app,
        &creator_cookie,
        "POST",
        &format!("{SERVICES}/bulk"),
        Some(json!({"items": [
            {
                "name": valid_a,
                "port_mappings": ["udp/53"],
                "parent_object": target("ipam.fhrpgroup", group),
            },
            {
                "name": invalid,
                "port_mappings": ["not-an-endpoint"],
                "parent_object": target("ipam.fhrpgroup", group),
            },
            {
                "name": valid_c,
                "port_mappings": ["TCP/8080"],
                "parent_object": target("ipam.fhrpgroup", group),
            },
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mixed bulk: {body}");
    assert_eq!(body["created"].as_array().map(Vec::len), Some(2));
    let errors = body["errors"].as_array().ok_or("bulk errors")?;
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].as_str().unwrap_or_default().contains(&invalid),
        "the failing item is reported by name: {errors:?}"
    );
    assert_eq!(service_count_named(&pool, &valid_a).await?, 1);
    assert_eq!(service_count_named(&pool, &invalid).await?, 0);
    assert_eq!(service_count_named(&pool, &valid_c).await?, 1);
    let stored_mappings: Vec<String> =
        sqlx::query_scalar("SELECT port_mappings FROM ipam_service WHERE name = $1")
            .bind(&valid_c)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_mappings, vec!["tcp/8080".to_string()]);
    let created = body["created"].as_array().cloned().unwrap_or_default();
    for row in &created {
        assert_eq!(response_keys(row), SERVICE_KEYS.to_vec());
        assert_eq!(row["parent_object"]["object_type"], json!("ipam.fhrpgroup"));
        assert_eq!(row["parent_object"]["object_id"], json!(group.to_string()));
        assert_eq!(
            row["parent_object"]["label"],
            json!(group_name),
            "the bulk reference Read resolves the parent label: {row}"
        );
    }

    // An unauthorized batch is a request error and writes nothing.
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-svc-bulk-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let denied_name = format!("svcb-denied-{suffix}");
    let (status, body) = request(
        &harness.app,
        &outsider_cookie,
        "POST",
        &format!("{SERVICES}/bulk"),
        Some(json!({"items": [{
            "name": denied_name,
            "port_mappings": ["tcp/80"],
            "parent_object": target("ipam.fhrpgroup", group),
        }]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unauthorized batch is refused: {body}"
    );
    assert_eq!(service_count_named(&pool, &denied_name).await?, 0);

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
/// is waiting for an advisory lock. It reports the wait itself, never elapsed
/// time, so the authority change below always lands after the request has passed
/// middleware and its preflight and is parked on the owning lock.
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
async fn service_writer_uses_current_token_authority_while_waiting() -> TestResult {
    let harness = isolated_app::harness("pip368_service_t", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let admin = harness.cookie.clone();

    let (group, _) = create_fhrp_group(&harness.app, &admin, &format!("svct-grp-{suffix}")).await?;
    let service = create_service(
        &harness.app,
        &admin,
        &format!("svct-row-{suffix}"),
        "ipam.fhrpgroup",
        group,
        &[],
        "before the wait",
    )
    .await?;

    let (status, token_body) = request(
        &harness.app,
        &admin,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 svc pat token {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{service}")},
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{service}")},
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

    // Ground the token's current capability: it writes its own object.
    let (status, body) = request_bearer(
        &harness.app,
        &bearer,
        "PUT",
        &format!("{SERVICES}/{service}"),
        Some(json!({"description": "written by the token"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "token update: {body}");
    assert_eq!(
        stored_service(&pool, service).await?.description.as_deref(),
        Some("written by the token")
    );

    // Park the token's request on the owning lock, then remove only its Update
    // scope. The active token keeps Read, so the denial is the canonical scope
    // refusal, not a token lifecycle error.
    let mut holder = pool.begin().await?;
    let holder_pid = hold_hardware_graph(&mut holder).await?;
    let pending = Request::builder()
        .method("PUT")
        .uri(format!("{SERVICES}/{service}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::from(
            json!({"description": "must not persist"}).to_string(),
        ))?;
    let app: Router = harness.app.clone();
    let waiting_token = tokio::spawn(async move { app.oneshot(pending).await });
    await_waiting_on(&pool, holder_pid).await?;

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

    let response = match tokio::time::timeout(Duration::from_secs(20), waiting_token).await?? {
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
    assert_eq!(
        stored_service(&pool, service).await?.description.as_deref(),
        Some("written by the token"),
        "a refused write changes nothing"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn service_template_reads_and_writes_apply_object_authority() -> TestResult {
    let harness = isolated_app::harness("pip368_service_tpl", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let admin = harness.cookie.clone();

    let (creator, creator_name) = seed_restricted_user(&pool, "pip368-tpl-writer").await?;
    publish_policy(
        &harness.app,
        &admin,
        &inventory_allow(
            creator,
            &format!("pip368 tpl write {creator}"),
            &["READ", "CREATE", "UPDATE", "DELETE"],
        ),
    )
    .await?;
    let creator_cookie = login(&harness.app, &creator_name).await?;

    let first_name = format!("tpl-a-{suffix}");
    let (status, first) = request(
        &harness.app,
        &creator_cookie,
        "POST",
        SERVICE_TEMPLATES,
        Some(json!({"name": first_name, "port_mappings": ["tcp/22"], "description": "a"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "template create: {first}");
    let first_id = Uuid::parse_str(first["id"].as_str().ok_or("template id")?)?;
    let second_name = format!("tpl-b-{suffix}");
    let (status, second) = request(
        &harness.app,
        &creator_cookie,
        "POST",
        SERVICE_TEMPLATES,
        Some(json!({"name": second_name, "port_mappings": ["tcp/23"]})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "template create: {second}");
    let second_id = Uuid::parse_str(second["id"].as_str().ok_or("template id")?)?;

    // The unconstrained reader sees both rows and the exact stored values.
    let (status, list) = request(
        &harness.app,
        &creator_cookie,
        "GET",
        &format!("{SERVICE_TEMPLATES}?limit=100&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "template list: {list}");
    assert_eq!(total(&list), 2);
    assert_eq!(
        item_ids(&list),
        vec![first_id.to_string(), second_id.to_string()]
    );

    // No Inventory read grant is a refusal, not an empty page.
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-tpl-none").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, body) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{SERVICE_TEMPLATES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "ungranted list: {body}");
    let (status, body) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{SERVICE_TEMPLATES}/{first_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "ungranted detail: {body}");

    // An object-scoped read renders one row; a hidden row is missing.
    let (scoped_reader, scoped_reader_name) =
        seed_restricted_user(&pool, "pip368-tpl-reader").await?;
    publish_policy(
        &harness.app,
        &admin,
        &inventory_scoped(
            scoped_reader,
            &format!("pip368 tpl read {scoped_reader}"),
            "allow",
            &["READ"],
            &[first_id],
        ),
    )
    .await?;
    let scoped_cookie = login(&harness.app, &scoped_reader_name).await?;
    let (status, scoped) = request(
        &harness.app,
        &scoped_cookie,
        "GET",
        &format!("{SERVICE_TEMPLATES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "scoped list: {scoped}");
    assert_eq!(total(&scoped), 1);
    assert_eq!(item_ids(&scoped), vec![first_id.to_string()]);
    let (status, _) = request(
        &harness.app,
        &scoped_cookie,
        "GET",
        &format!("{SERVICE_TEMPLATES}/{second_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A grant that matches no row is an empty page with the filtered total.
    let (empty_reader, empty_reader_name) = seed_restricted_user(&pool, "pip368-tpl-empty").await?;
    publish_policy(
        &harness.app,
        &admin,
        &inventory_scoped(
            empty_reader,
            &format!("pip368 tpl empty {empty_reader}"),
            "allow",
            &["READ"],
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_reader_name).await?;
    let (status, empty) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{SERVICE_TEMPLATES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "empty-grant list: {empty}");
    assert_eq!(total(&empty), 0);
    assert_eq!(item_ids(&empty), Vec::<String>::new());
    let (status, hidden) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{SERVICE_TEMPLATES}/{}", Uuid::now_v7()),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "missing row: {hidden}");

    // Update writes the payload to the locked row; a missing row is a 404.
    let (status, updated) = request(
        &harness.app,
        &creator_cookie,
        "PUT",
        &format!("{SERVICE_TEMPLATES}/{first_id}"),
        Some(json!({"name": format!("{first_name}-renamed"), "port_mappings": ["TCP/2222"]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "template update: {updated}");
    let stored: (String, Vec<String>, String) = sqlx::query_as(
        "SELECT name, port_mappings, description FROM ipam_servicetemplate WHERE id = $1",
    )
    .bind(first_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored.0, format!("{first_name}-renamed"));
    assert_eq!(stored.1, vec!["tcp/2222".to_string()]);
    assert_eq!(
        stored.2, "",
        "an omitted description becomes the stored default"
    );
    let (status, _) = request(
        &harness.app,
        &creator_cookie,
        "PUT",
        &format!("{SERVICE_TEMPLATES}/{}", Uuid::now_v7()),
        Some(json!({"name": "missing", "port_mappings": ["tcp/80"]})),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A bulk batch keeps partial success for a bad item and reports the failure
    // by index; the valid sibling is stored.
    let bulk_ok = format!("tpl-bulk-ok-{suffix}");
    let bulk_bad = format!("tpl-bulk-bad-{suffix}");
    let (status, bulk) = request(
        &harness.app,
        &creator_cookie,
        "POST",
        &format!("{SERVICE_TEMPLATES}/bulk"),
        Some(json!({"items": [
            {"name": bulk_ok, "port_mappings": ["udp/123"]},
            {"name": bulk_bad, "port_mappings": ["bogus"]},
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "template bulk: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(1));
    let errors = bulk["errors"].as_array().ok_or("bulk errors")?;
    assert_eq!(errors.len(), 1);
    // The wire error is `{ index (1-based), key_hint?, error }`.
    assert_eq!(errors[0]["index"], json!(2));
    assert!(
        errors[0]["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "the failing item carries a client-safe message: {errors:?}"
    );
    let stored_bulk: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_servicetemplate WHERE name = $1")
            .bind(&bulk_ok)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_bulk, 1);
    let stored_bad: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_servicetemplate WHERE name = $1")
            .bind(&bulk_bad)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_bad, 0);

    // An unauthorized item stays a per-item outcome: the loop keeps going and
    // nothing is stored for that candidate.
    let denied_name = format!("tpl-bulk-denied-{suffix}");
    let (status, body) = request(
        &harness.app,
        &outsider_cookie,
        "POST",
        &format!("{SERVICE_TEMPLATES}/bulk"),
        Some(json!({"items": [{"name": denied_name, "port_mappings": ["tcp/80"]}]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unauthorized item is reported per item: {body}"
    );
    assert_eq!(body["created"].as_array().map(Vec::len), Some(0));
    let bulk_errors = body["errors"].as_array().ok_or("bulk errors")?;
    assert_eq!(bulk_errors.len(), 1);
    assert_eq!(bulk_errors[0]["index"], json!(1));
    assert!(
        bulk_errors[0]["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "the refusal is reported with a client-safe message: {bulk_errors:?}"
    );
    let denied_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_servicetemplate WHERE name = $1")
            .bind(&denied_name)
            .fetch_one(&pool)
            .await?;
    assert_eq!(denied_count, 0);

    // Delete is its own decision: the grant renders the row's own id.
    let (status, _) = request(
        &harness.app,
        &creator_cookie,
        "DELETE",
        &format!("{SERVICE_TEMPLATES}/{second_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized template delete");
    let (status, _) = request(
        &harness.app,
        &admin,
        "GET",
        &format!("{SERVICE_TEMPLATES}/{second_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = request(
        &harness.app,
        &creator_cookie,
        "DELETE",
        &format!("{SERVICE_TEMPLATES}/{}", Uuid::now_v7()),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    isolated_app::shutdown(harness).await?;
    Ok(())
}
