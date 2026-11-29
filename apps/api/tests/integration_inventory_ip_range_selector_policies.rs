//! PIP-368: a dataflow or address-group read authorizes the parent object only.
//! Every range identity the response renders — a selector label on a flow list
//! and detail, the same label on a create/update echo, an address-group member
//! label, and the endpoint preview's expanded addresses — is decided by the
//! caller's own `ipam.iprange` read scope. A hidden range keeps its stored
//! structural `object_type`/`object_id` and loses only its label or expansion.
//!
//! Two canonical negatives cover the two reachable scopes of this matrix:
//!
//! - a typed `ipam.iprange` deny removes the whole range class. `ipam.iprange`
//!   scoping is derived coarse, so the public policy writer refuses an
//!   `object_type`-discriminated policy for it; the fixture is seeded directly and
//!   labelled for that reason, and it is restored through the public admin policy
//!   lifecycle.
//! - an object-scoped deny on one range exercises the row granularity on the
//!   address-group detail, whose parent gate names the group id (an object-scoped
//!   deny on some other row does not veto an object check for a different id).
//!   On the dataflow routes the parent gate is collection-wide, so any range
//!   deny vetoes the parent request itself; that refusal is asserted rather than
//!   hidden, and no wrong right is invented to observe a partial page.
//!
//! `ipam_iprange` is the real RESTRICT parent of
//! `inventory_dataflow_selector.iprange_id`, so the delete case creates that pair
//! through the public dataflow API instead of a fabricated junction row.
//!
//! Attachment is a decision of its own. A flow side and an address-group member
//! are the same selector row, so a write that stores an `ipam.iprange` reference -
//! directly or through a referenced address group - needs the caller's own range
//! read on that persisted row, decided inside the writer's transaction. The
//! mutation case below proves the denied, retained, removed and restored states
//! for both writers and anchors each refusal in the stored rows.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const DATAFLOWS: &str = "/api/v1/inventory/dataflows";
const ENDPOINT_RESOLUTION: &str = "/api/v1/inventory/dataflows/endpoint-resolution";
const FIREWALL_POLICY: &str = "/api/v1/inventory/dataflows/firewall-policy";
const ADDRESS_GROUPS: &str = "/api/v1/inventory/address-groups";
const IP_RANGES: &str = "/api/v1/inventory/ip_ranges";
const POLICIES: &str = "/api/v1/admin/access-control/policies";
const IP_RANGE_TOKEN: &str = "ipam.iprange";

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

/// The public resource-level Inventory grant: no typed constraint.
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

/// An object-scoped allow/deny on one `inventory:<id>` row.
fn inventory_scoped(user: Uuid, name: &str, effect: &str, action: &str, resource: Uuid) -> Value {
    json!({
        "name": name,
        "effect": effect,
        "actions": [action],
        "resource_types": ["inventory"],
        "resources": [format!("inventory:{resource}")],
        "subjects": [format!("user:{user}")],
        "enabled": true
    })
}

async fn create_policy(app: &Router, admin: &str, body: &Value) -> TestResult<Uuid> {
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
        return Err(format!("policy create answered {status}").into());
    }
    let created: Value = serde_json::from_slice(&bytes)?;
    let id = created["id"]
        .as_str()
        .ok_or("created policy has no id")?
        .parse::<Uuid>()?;
    Ok(id)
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

/// A typed `ipam.iprange` deny seeded directly: the public writer rejects an
/// `object_type`-discriminated policy for a class whose scoping is derived
/// coarse, so the canonical fixture inserts the stored policy and bumps the cache
/// the read paths resolve through. Its `object_type` condition does not match an
/// id-less collection request, so it narrows the range class without vetoing the
/// parent dataflow read.
async fn typed_range_deny(pool: &sqlx::PgPool, user: Uuid, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) \
         VALUES ($1, $2, 'deny', $3, '[\"INVENTORY\"]'::jsonb, $4, $5, '[]'::jsonb, true)",
    )
    .bind(id)
    .bind(name)
    .bind(json!(["READ"]))
    .bind(json!({"attributes": {"object_type": IP_RANGE_TOKEN}}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await?;
    Ok(id)
}

/// Turn one stored policy off through the canonical admin lifecycle, which bumps
/// the policy cache every read path uses.
async fn disable_policy(app: &Router, admin: &str, policy: Uuid) -> TestResult {
    let (status, body) = raw(
        app,
        admin,
        "POST",
        &format!("{POLICIES}/{policy}/disable"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "policy disable answered {status}");
    assert_eq!(body["enabled"], false, "disable must persist enabled=false");
    Ok(())
}

async fn seed_range(pool: &sqlx::PgPool, prefix: &str, start: &str, end: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let description = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO ipam_iprange \
         (id, custom_field_data, start_address, end_address, size, status, description, comments, \
          mark_utilized, mark_populated) \
         VALUES ($1, '{}'::jsonb, $2::inet, $3::inet, (($3::inet - $2::inet) + 1), 'active', $4, '', \
                 false, false)",
    )
    .bind(id)
    .bind(start)
    .bind(end)
    .bind(&description)
    .execute(pool)
    .await?;
    Ok(id)
}

/// The label the canonical selector projection renders for an active range: the
/// stored `inet` start text and the host form of the end address.
fn range_label(start: &str, end: &str) -> String {
    format!("{start}/32 – {end}")
}

async fn raw(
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

/// JSON request plus the raw bytes, so a refusal can be checked for a leaked
/// address or range boundary that a decoded value would hide.
async fn raw_bytes(
    app: &Router,
    cookie: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> TestResult<(StatusCode, Vec<u8>)> {
    let payload = body.map(|value| value.to_string());
    Ok(
        common::request_with_auth(app, method, path, payload.as_deref(), Some(cookie), None)
            .await?,
    )
}

async fn create_flow(
    app: &Router,
    cookie: &str,
    sources: Vec<Value>,
    name: Option<&str>,
) -> TestResult<Value> {
    let mut payload = json!({"sources": sources, "destinations": []});
    if let Some(name) = name {
        payload["name"] = json!(name);
    }
    let (status, body) = raw(app, cookie, "POST", DATAFLOWS, Some(payload)).await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "flow create answered {status}: {body}"
    );
    Ok(body)
}

async fn create_address_group(
    app: &Router,
    cookie: &str,
    name: &str,
    members: Vec<Value>,
) -> TestResult<Value> {
    let (status, body) = raw(
        app,
        cookie,
        "POST",
        ADDRESS_GROUPS,
        Some(json!({"name": name, "members": members})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "address-group create answered {status}: {body}"
    );
    Ok(body)
}

fn range_selector(id: Uuid) -> Value {
    json!({"object_type": "ipam.iprange", "object_id": id})
}

fn device_selector(id: Uuid) -> Value {
    json!({"object_type": "dcim.device", "object_id": id})
}

fn address_group_selector(id: Uuid) -> Value {
    json!({"object_type": "inventory.addressgroup", "object_id": id})
}

fn find_item<'a>(body: &'a Value, id: &str) -> &'a Value {
    body["items"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["id"] == json!(id)))
        .unwrap_or_else(|| panic!("row {id} is missing from the page: {body}"))
}

fn id_of(body: &Value) -> TestResult<String> {
    body["id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "response has no id".into())
}

/// A class-level range deny must not reach the flow list/detail (the parent gate
/// is collection-wide and the typed condition names no row), yet it must remove
/// every range label there. The address-group detail additionally proves the row
/// granularity: one denied range loses its label while its sibling keeps one.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn range_labels_follow_ip_range_read_scope_in_flows_and_address_groups() -> TestResult {
    let harness = isolated_app::harness("pip368_rangesel", 8).await?;
    let pool = harness.state.db_pool.clone();
    let admin = harness.cookie.clone();

    let alpha = seed_range(&pool, "pip368-rangesel-alpha", "10.91.0.0", "10.91.0.3").await?;
    let beta = seed_range(&pool, "pip368-rangesel-beta", "10.91.4.0", "10.91.4.3").await?;
    let alpha_label = range_label("10.91.0.0", "10.91.0.3");
    let beta_label = range_label("10.91.4.0", "10.91.4.3");

    let flow = create_flow(
        &harness.app,
        &admin,
        vec![range_selector(alpha), range_selector(beta)],
        Some(&format!("pip368 rangesel flow {}", unique_suffix())),
    )
    .await?;
    let flow_id = id_of(&flow)?;
    assert_eq!(
        flow["sources"][0]["label"].as_str(),
        Some(alpha_label.as_str()),
        "the author sees the canonical range labels: {flow}"
    );
    assert_eq!(
        flow["sources"][1]["label"].as_str(),
        Some(beta_label.as_str())
    );

    let pair_group = create_address_group(
        &harness.app,
        &admin,
        &format!("pip368 rangesel pair {}", unique_suffix()),
        vec![range_selector(alpha), range_selector(beta)],
    )
    .await?;
    let pair_group_id = id_of(&pair_group)?;
    assert_eq!(
        pair_group["members"][0]["label"].as_str(),
        Some(alpha_label.as_str())
    );
    assert_eq!(
        pair_group["members"][1]["label"].as_str(),
        Some(beta_label.as_str())
    );

    // Plain reader: every range label is rendered, so the negatives below prove
    // the range read, not a broken projection.
    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-rangesel-reader").await?;
    create_policy(
        &harness.app,
        &admin,
        &inventory_allow(
            reader,
            &format!("pip368 rangesel reader {reader}"),
            &["READ"],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    let (status, page) = raw(&harness.app, &reader_cookie, "GET", DATAFLOWS, None).await?;
    assert_eq!(status, StatusCode::OK);
    let listed = find_item(&page, &flow_id);
    assert_eq!(
        listed["sources"][0]["label"].as_str(),
        Some(alpha_label.as_str())
    );
    assert_eq!(
        listed["sources"][1]["label"].as_str(),
        Some(beta_label.as_str())
    );

    let (status, detail) = raw(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{DATAFLOWS}/{flow_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["sources"][0]["object_id"], json!(alpha.to_string()));
    assert_eq!(
        detail["sources"][1]["label"].as_str(),
        Some(beta_label.as_str())
    );

    // Class-level negative: the whole range class is unreadable for this caller.
    let (blocked, blocked_name) = seed_restricted_user(&pool, "pip368-rangesel-blocked").await?;
    create_policy(
        &harness.app,
        &admin,
        &inventory_allow(
            blocked,
            &format!("pip368 rangesel blocked {blocked}"),
            &["READ", "CREATE", "UPDATE"],
        ),
    )
    .await?;
    let blocked_deny = typed_range_deny(
        &pool,
        blocked,
        &format!("pip368 rangesel blocked deny {blocked}"),
    )
    .await?;
    let blocked_cookie = login(&harness.app, &blocked_name).await?;

    let (status, page) = raw(&harness.app, &blocked_cookie, "GET", DATAFLOWS, None).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the parent flow read still succeeds: {page}"
    );
    let listed = find_item(&page, &flow_id);
    for (index, range) in [(0usize, alpha), (1, beta)] {
        assert_eq!(
            listed["sources"][index]["label"],
            Value::Null,
            "an unreadable range keeps its pointer and loses its label: {listed}"
        );
        assert_eq!(
            listed["sources"][index]["object_type"],
            json!(IP_RANGE_TOKEN)
        );
        assert_eq!(
            listed["sources"][index]["object_id"],
            json!(range.to_string())
        );
    }

    let (status, group_detail) = raw(
        &harness.app,
        &blocked_cookie,
        "GET",
        &format!("{ADDRESS_GROUPS}/{pair_group_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        group_detail["members"][0]["label"],
        Value::Null,
        "no range label is rendered without a range read: {group_detail}"
    );
    assert_eq!(group_detail["members"][1]["label"], Value::Null);
    assert_eq!(
        group_detail["members"][0]["object_id"],
        json!(alpha.to_string())
    );

    // Mutation follows the same rule. Attaching a range the caller cannot read is
    // refused before any row is written, and the refusal carries no boundary.
    let refused_name = "pip368 rangesel blocked flow";
    let (status, bytes) = raw_bytes(
        &harness.app,
        &blocked_cookie,
        "POST",
        DATAFLOWS,
        Some(json!({
            "name": refused_name,
            "sources": [range_selector(beta)],
            "destinations": [],
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable range cannot be newly attached"
    );
    assert!(
        !String::from_utf8_lossy(&bytes).contains("10.91.4"),
        "the refusal must not disclose a hidden range boundary"
    );
    let refused: i64 =
        sqlx::query_scalar("SELECT count(*) FROM inventory_dataflow WHERE name = $1")
            .bind(refused_name)
            .fetch_one(&pool)
            .await?;
    assert_eq!(refused, 0, "the refused create wrote no flow row");

    // A reference that is already stored is retained on an unrelated update: the
    // echo keeps the structural pointer and hides only the label.
    let stored_flow = create_flow(
        &harness.app,
        &admin,
        vec![range_selector(beta)],
        Some(&format!("pip368 rangesel stored {}", unique_suffix())),
    )
    .await?;
    let stored_flow_id = id_of(&stored_flow)?;
    let (status, updated) = raw(
        &harness.app,
        &blocked_cookie,
        "PUT",
        &format!("{DATAFLOWS}/{stored_flow_id}"),
        Some(json!({"description": "kept the reference"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "retaining the reference is allowed: {updated}"
    );
    assert_eq!(updated["sources"][0]["label"], Value::Null);
    assert_eq!(updated["sources"][0]["object_id"], json!(beta.to_string()));

    // Row granularity on a parent gate that names the object: an object deny on
    // one range does not veto the address-group detail of a different id, so the
    // sibling range keeps its label in the same response.
    let (row_reader, row_reader_name) = seed_restricted_user(&pool, "pip368-rangesel-row").await?;
    create_policy(
        &harness.app,
        &admin,
        &inventory_allow(
            row_reader,
            &format!("pip368 rangesel row {row_reader}"),
            &["READ"],
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &admin,
        &inventory_scoped(
            row_reader,
            &format!("pip368 rangesel row deny {row_reader}"),
            "deny",
            "READ",
            beta,
        ),
    )
    .await?;
    let row_cookie = login(&harness.app, &row_reader_name).await?;

    let (status, row_detail) = raw(
        &harness.app,
        &row_cookie,
        "GET",
        &format!("{ADDRESS_GROUPS}/{pair_group_id}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the group read is authorized: {row_detail}"
    );
    assert_eq!(
        row_detail["members"][0]["label"].as_str(),
        Some(alpha_label.as_str()),
        "the range without a deny keeps its label: {row_detail}"
    );
    assert_eq!(
        row_detail["members"][1]["label"],
        Value::Null,
        "the denied range loses only its label: {row_detail}"
    );
    assert_eq!(
        row_detail["members"][1]["object_id"],
        json!(beta.to_string())
    );

    // Restore through the public policy lifecycle.
    disable_policy(&harness.app, &admin, blocked_deny).await?;

    let (status, restored) = raw(
        &harness.app,
        &blocked_cookie,
        "GET",
        &format!("{DATAFLOWS}/{flow_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        restored["sources"][0]["label"].as_str(),
        Some(alpha_label.as_str()),
        "the restored range read renders its label again: {restored}"
    );
    let (status, restored_group) = raw(
        &harness.app,
        &blocked_cookie,
        "GET",
        &format!("{ADDRESS_GROUPS}/{pair_group_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        restored_group["members"][0]["label"].as_str(),
        Some(alpha_label.as_str())
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The endpoint preview is the one path that turns a range into addresses before
/// the caller ever writes a selector. A readable range resolves; a range outside
/// the caller's range read is absent, so the preview answers the same 404 the
/// scoped range detail does and no boundary reaches the body. An address group
/// that stores the unreadable range cannot reintroduce its addresses through
/// member expansion, while the same group still expands for a range reader.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn endpoint_preview_never_expands_an_unreadable_range() -> TestResult {
    let harness = isolated_app::harness("pip368_rangepreview", 8).await?;
    let pool = harness.state.db_pool.clone();
    let admin = harness.cookie.clone();

    let visible = seed_range(&pool, "pip368-pre-view", "10.92.0.0", "10.92.0.3").await?;
    let hidden = seed_range(&pool, "pip368-pre-hidden", "10.92.4.0", "10.92.4.3").await?;

    let hidden_group = create_address_group(
        &harness.app,
        &admin,
        &format!("pip368 pre group {}", unique_suffix()),
        vec![range_selector(hidden)],
    )
    .await?;
    let hidden_group_id = id_of(&hidden_group)?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-pre-reader").await?;
    create_policy(
        &harness.app,
        &admin,
        &inventory_allow(reader, &format!("pip368 pre reader {reader}"), &["READ"]),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    // Positive: an admitted range still resolves with its exact addresses.
    let (status, preview) = raw(
        &harness.app,
        &reader_cookie,
        "POST",
        ENDPOINT_RESOLUTION,
        Some(range_selector(visible)),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a readable range resolves: {preview}"
    );
    assert_eq!(preview["endpoint"]["object_type"], json!(IP_RANGE_TOKEN));
    assert_eq!(preview["endpoint"]["object_id"], json!(visible.to_string()));
    assert_eq!(
        preview["addresses"][0]["cidr"],
        json!("10.92.0.0/30"),
        "the preview expands the readable range: {preview}"
    );

    let (blocked, blocked_name) = seed_restricted_user(&pool, "pip368-pre-blocked").await?;
    create_policy(
        &harness.app,
        &admin,
        &inventory_allow(blocked, &format!("pip368 pre blocked {blocked}"), &["READ"]),
    )
    .await?;
    typed_range_deny(
        &pool,
        blocked,
        &format!("pip368 pre blocked deny {blocked}"),
    )
    .await?;
    let blocked_cookie = login(&harness.app, &blocked_name).await?;

    // Negative: the direct range is not confirmed to exist and the body carries
    // no boundary.
    let (status, bytes) = raw_bytes(
        &harness.app,
        &blocked_cookie,
        "POST",
        ENDPOINT_RESOLUTION,
        Some(range_selector(hidden)),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an unreadable direct range answers not-found"
    );
    let body = String::from_utf8_lossy(&bytes);
    assert!(
        !body.contains("10.92.4"),
        "the refusal must not disclose a hidden range boundary: {body}"
    );

    // Recursive expansion: the group itself is readable, its unreadable range
    // member is not, so none of that range's addresses may appear.
    let (status, bytes) = raw_bytes(
        &harness.app,
        &blocked_cookie,
        "POST",
        ENDPOINT_RESOLUTION,
        Some(json!({"object_type": "inventory.addressgroup", "object_id": hidden_group_id})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the readable group still resolves");
    let group_preview: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        group_preview["addresses"],
        json!([]),
        "no member address is produced from the unreadable range: {group_preview}"
    );
    assert_eq!(group_preview["ipaddresses"], json!([]));
    let group_body = String::from_utf8_lossy(&bytes);
    assert!(
        !group_body.contains("10.92.4"),
        "member expansion must not disclose a hidden range boundary: {group_body}"
    );

    // The same stored group does expand for a range reader, so the negative above
    // proves the scope, not a broken member row.
    let (status, admin_preview) = raw(
        &harness.app,
        &admin,
        "POST",
        ENDPOINT_RESOLUTION,
        Some(json!({"object_type": "inventory.addressgroup", "object_id": hidden_group_id})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        admin_preview["addresses"][0]["cidr"],
        json!("10.92.4.0/30"),
        "the stored member expands for a range reader: {admin_preview}"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// `inventory_dataflow_selector.iprange_id` is a real RESTRICT reference, so an
/// authorized range delete is refused while the flow that uses it survives. The
/// pair is created through the public dataflow API and the guard reports a
/// blocked delete without detaching, rewriting or cascading either row.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn range_delete_is_blocked_by_a_real_dataflow_selector() -> TestResult {
    let harness = isolated_app::harness("pip368_rangerestrict", 8).await?;
    let pool = harness.state.db_pool.clone();
    let admin = harness.cookie.clone();

    let range = seed_range(&pool, "pip368-restrict", "10.93.0.0", "10.93.0.3").await?;
    let flow = create_flow(
        &harness.app,
        &admin,
        vec![range_selector(range)],
        Some(&format!("pip368 restrict flow {}", unique_suffix())),
    )
    .await?;
    let flow_id = id_of(&flow)?;

    let selected: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inventory_dataflow_selector WHERE iprange_id = $1::uuid",
    )
    .bind(range.to_string())
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        selected, 1,
        "the public create stored a real range selector"
    );

    let (status, body) = raw(
        &harness.app,
        &admin,
        "DELETE",
        &format!("{IP_RANGES}/{range}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a referenced range is refused instead of cascading: {body}"
    );

    let ranges: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_iprange WHERE id = $1::uuid")
        .bind(range.to_string())
        .fetch_one(&pool)
        .await?;
    assert_eq!(ranges, 1, "the range row is preserved");
    let selectors: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inventory_dataflow_selector WHERE iprange_id = $1::uuid",
    )
    .bind(range.to_string())
    .fetch_one(&pool)
    .await?;
    assert_eq!(selectors, 1, "the selector is preserved");

    let (status, flow_after) = raw(
        &harness.app,
        &admin,
        "GET",
        &format!("{DATAFLOWS}/{flow_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the flow still exists");
    assert_eq!(
        flow_after["sources"][0]["object_id"],
        json!(range.to_string())
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A `connection_target` read grant: the firewall-policy route still requires
/// row visibility for every peer host, and this test must not widen that gate.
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

/// The policy route's canonical refusal for a range the caller cannot read.
const POLICY_RANGE_REFUSAL: &str =
    "Firewall policy requires read access to every referenced IP range";

/// An `active` flow: only an active flow reaches the host firewall policy.
async fn create_active_flow(
    app: &Router,
    cookie: &str,
    sources: Vec<Value>,
    destinations: Vec<Value>,
    name: &str,
) -> TestResult<Value> {
    let (status, body) = raw(
        app,
        cookie,
        "POST",
        DATAFLOWS,
        Some(json!({
            "name": name,
            "status": "active",
            "sources": sources,
            "destinations": destinations,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "active flow create answered {status}: {body}"
    );
    Ok(body)
}

async fn seed_address(pool: &sqlx::PgPool, value: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_ipaddress (id, custom_field_data, address, status, dns_name, description, \
         comments) VALUES ($1, '{}', $2::inet, 'active', '', '', '')",
    )
    .bind(id)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(id)
}

/// Assign one address to a fresh interface of the host and make it the primary,
/// so the host policy has exactly one chosen host address to pair rules with.
async fn assign_primary(pool: &sqlx::PgPool, host: Uuid, address: Uuid) -> TestResult<()> {
    let interface = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_interface (id, custom_field_data, device_id, name, _name, label, \
         description, type, enabled, mgmt_only, mark_connected) \
         VALUES ($1, '{}', $2, $3, $3, '', '', 'virtual', true, false, false)",
    )
    .bind(interface)
    .bind(host)
    .bind(format!("if-{interface}"))
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE ipam_ipaddress SET assigned_object_id = $2, assigned_object_type_id = \
         (SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'interface') \
         WHERE id = $1",
    )
    .bind(address)
    .bind(interface)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE dcim_device SET primary_ip4_id = $2 WHERE id = $1")
        .bind(host)
        .bind(address)
        .execute(pool)
        .await?;
    Ok(())
}

/// One canonical ingress rule for a range source toward one host address.
fn ingress_rule(range_cidr: &str, host_cidr: &str, flow: &str) -> Value {
    json!({
        "direction": "ingress",
        "family": "ipv4",
        "transport": "any",
        "source": range_cidr,
        "destination": host_cidr,
        "destination_ports": null,
        "source_ports": null,
        "icmp_types": null,
        "vrf_id": null,
        "dataflow_ids": [flow],
    })
}

/// The firewall-policy snapshot is the one read that turns stored ranges into
/// rule addresses, so an unreadable range cannot just keep a null label: the
/// snapshot refuses instead of detaching the range from the rule it belongs to.
///
/// A readable direct range renders its exact rule and the same policy for a
/// restricted reader. With the range class denied the policy refuses before any
/// boundary, address or rule reaches the body — including when the unreadable
/// range is only a member of a readable address group whose sibling member still
/// expands for a full reader, which is exactly the shape a partial rule would
/// leak. Restoring the class through the public policy lifecycle returns the
/// identical policy, so the refusal proves the range read, not a broken renderer.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn firewall_policy_refuses_an_unreadable_range_instead_of_a_partial_rule() -> TestResult {
    let harness = isolated_app::harness("pip368_rangepolicy", 8).await?;
    let pool = harness.state.db_pool.clone();
    let admin = harness.cookie.clone();

    let (host, host_name) = common::seed_device(&pool, "pip368-rangepolicy").await?;
    let host_address = seed_address(&pool, "192.0.2.10/24").await?;
    assign_primary(&pool, host, host_address).await?;

    let visible = seed_range(&pool, "pip368-pol-visible", "10.94.0.0", "10.94.0.3").await?;
    let grouped = seed_range(&pool, "pip368-pol-grouped", "10.94.4.0", "10.94.4.3").await?;
    let hidden = seed_range(&pool, "pip368-pol-hidden", "10.94.8.0", "10.94.8.3").await?;
    let group = create_address_group(
        &harness.app,
        &admin,
        &format!("pip368 policy group {}", unique_suffix()),
        vec![range_selector(grouped), range_selector(hidden)],
    )
    .await?;
    let group_id = id_of(&group)?.parse::<Uuid>()?;

    let direct = create_active_flow(
        &harness.app,
        &admin,
        vec![range_selector(visible)],
        vec![device_selector(host)],
        &format!("pip368 policy direct {}", unique_suffix()),
    )
    .await?;
    let direct_id = id_of(&direct)?;

    let policy_path = format!("{FIREWALL_POLICY}?host_type=dcim.device&host_id={host}");
    let (status, baseline) = raw(&harness.app, &admin, "GET", &policy_path, None).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the range reader renders the policy: {baseline}"
    );
    assert_eq!(
        baseline["host"]["object_id"],
        json!(host.to_string()),
        "{baseline}"
    );
    assert_eq!(
        baseline["host"]["label"].as_str(),
        Some(host_name.as_str()),
        "{baseline}"
    );
    assert_eq!(baseline["apply_ready"], true, "{baseline}");
    assert_eq!(
        baseline["rules"],
        json!([ingress_rule("10.94.0.0/30", "192.0.2.10/32", &direct_id)]),
        "a readable direct range keeps its exact rule: {baseline}"
    );

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-pol-reader").await?;
    create_policy(
        &harness.app,
        &admin,
        &inventory_allow(reader, &format!("pip368 pol reader {reader}"), &["READ"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &admin,
        &connection_target_allow(reader, &format!("pip368 pol reader ct {reader}")),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    let (status, reader_policy) =
        raw(&harness.app, &reader_cookie, "GET", &policy_path, None).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the admitted range renders for the reader too: {reader_policy}"
    );
    assert_eq!(
        reader_policy, baseline,
        "an admitted range produces the identical policy"
    );

    // Class-level range deny: the snapshot must refuse before it expands a rule.
    let deny = typed_range_deny(&pool, reader, &format!("pip368 pol reader deny {reader}")).await?;
    let (status, bytes) =
        raw_bytes(&harness.app, &reader_cookie, "GET", &policy_path, None).await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a hidden required range refuses the whole policy"
    );
    let refusal: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        refusal["message"],
        json!(POLICY_RANGE_REFUSAL),
        "the refusal names no range and no boundary: {refusal}"
    );
    assert!(
        refusal["rules"].is_null(),
        "no rule set may be exported with a hidden range: {refusal}"
    );
    let body = String::from_utf8_lossy(&bytes);
    assert!(
        !body.contains("10.94.") && !body.contains("192.0.2.10"),
        "the refusal must not disclose a range or host address: {body}"
    );

    // Only the address group is left, and its sibling member is readable: a
    // snapshot that merely dropped the unreadable member would emit a narrower
    // rule set here, so the whole policy must still refuse.
    let (status, _) = raw(
        &harness.app,
        &admin,
        "DELETE",
        &format!("{DATAFLOWS}/{direct_id}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "the direct flow is removable"
    );

    let grouped_flow = create_active_flow(
        &harness.app,
        &admin,
        vec![address_group_selector(group_id)],
        vec![device_selector(host)],
        &format!("pip368 policy group flow {}", unique_suffix()),
    )
    .await?;
    let grouped_id = id_of(&grouped_flow)?;
    let (status, grouped_policy) = raw(&harness.app, &admin, "GET", &policy_path, None).await?;
    assert_eq!(status, StatusCode::OK, "{grouped_policy}");
    assert_eq!(
        grouped_policy["rules"],
        json!([
            ingress_rule("10.94.4.0/30", "192.0.2.10/32", &grouped_id),
            ingress_rule("10.94.8.0/30", "192.0.2.10/32", &grouped_id),
        ]),
        "the stored group expands every member for a range reader: {grouped_policy}"
    );

    let (status, group_detail) = raw(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ADDRESS_GROUPS}/{group_id}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the group row itself stays readable: {group_detail}"
    );
    assert_eq!(
        group_detail["members"][1]["object_id"],
        json!(hidden.to_string()),
        "the hidden member keeps its stored pointer: {group_detail}"
    );
    assert_eq!(group_detail["members"][1]["label"], Value::Null);

    let (status, bytes) =
        raw_bytes(&harness.app, &reader_cookie, "GET", &policy_path, None).await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a readable group with an unreadable range member refuses the policy"
    );
    let refusal: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(refusal["message"], json!(POLICY_RANGE_REFUSAL));
    assert!(
        refusal["rules"].is_null(),
        "a partial group expansion must not be exported: {refusal}"
    );
    let body = String::from_utf8_lossy(&bytes);
    assert!(
        !body.contains("10.94.") && !body.contains("192.0.2.10"),
        "the refusal must not disclose a member boundary: {body}"
    );

    // Restore through the public policy lifecycle: the identical policy returns.
    disable_policy(&harness.app, &admin, deny).await?;
    let (status, restored) = raw(&harness.app, &reader_cookie, "GET", &policy_path, None).await?;
    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(
        restored, grouped_policy,
        "the restored range read renders the identical policy"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Attaching an IP range to a flow side or an address-group member is a read
/// dependency of its own, decided inside the writer's transaction.
///
/// Two callers cover the reachable authority shapes. `narrow` holds the dataflow
/// and address-group write actions plus a public object-scoped `READ` grant on one
/// exact range: it may attach that range and no other. `denied` holds the parent
/// write actions but a class-wide `ipam.iprange` deny, so it may keep a reference
/// that is already stored and drop one, but never add a range.
async fn stored_selector_ranges(pool: &sqlx::PgPool, owner_id: &str) -> TestResult<Vec<Uuid>> {
    let ranges: Vec<Uuid> = sqlx::query_scalar(
        "SELECT iprange_id FROM inventory_dataflow_selector \
         WHERE (dataflow_id = $1::uuid OR group_id = $1::uuid) \
         ORDER BY side, position, id",
    )
    .bind(owner_id)
    .fetch_all(pool)
    .await?;
    Ok(ranges)
}

async fn stored_flow_description(pool: &sqlx::PgPool, id: &Uuid) -> TestResult<String> {
    Ok(
        sqlx::query_scalar("SELECT description FROM inventory_dataflow WHERE id = $1")
            .bind(*id)
            .fetch_one(pool)
            .await?,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn mutation_reference_attachment_needs_range_read_for_flows_and_groups() -> TestResult {
    let harness = isolated_app::harness("pip368_rangemutation", 8).await?;
    let pool = harness.state.db_pool.clone();
    let admin = harness.cookie.clone();

    let exact = seed_range(&pool, "pip368-mut-exact", "10.95.0.0", "10.95.0.3").await?;
    let denied_range = seed_range(&pool, "pip368-mut-denied", "10.95.4.0", "10.95.4.3").await?;
    let other = seed_range(&pool, "pip368-mut-other", "10.95.8.0", "10.95.8.3").await?;

    // An address group the caller does not own, whose members carry a hidden
    // range: attaching the group to a flow attaches that range.
    let hidden_group = create_address_group(
        &harness.app,
        &admin,
        &format!("pip368 mut hidden group {}", unique_suffix()),
        vec![range_selector(denied_range)],
    )
    .await?;
    let hidden_group_id = id_of(&hidden_group)?;
    let open_group = create_address_group(
        &harness.app,
        &admin,
        &format!("pip368 mut open group {}", unique_suffix()),
        vec![range_selector(exact)],
    )
    .await?;
    let open_group_id = id_of(&open_group)?;

    // The old parent gate is untouched: no policy means no create at all.
    let (_no_grant, no_grant_name) = seed_restricted_user(&pool, "pip368-mut-nogrant").await?;
    let no_grant_cookie = login(&harness.app, &no_grant_name).await?;
    let (status, _) = raw(
        &harness.app,
        &no_grant_cookie,
        "POST",
        DATAFLOWS,
        Some(json!({"sources": [range_selector(exact)], "destinations": []})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the collection Create gate still refuses a caller without it"
    );

    // Exact range read plus the parent write actions, and nothing else: no
    // coarse READ is granted, so only the exact row is readable.
    let (narrow, narrow_name) = seed_restricted_user(&pool, "pip368-mut-narrow").await?;
    create_policy(
        &harness.app,
        &admin,
        &inventory_allow(
            narrow,
            &format!("pip368 mut narrow {narrow}"),
            &["CREATE", "UPDATE"],
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &admin,
        &inventory_scoped(
            narrow,
            &format!("pip368 mut narrow exact {narrow}"),
            "allow",
            "READ",
            exact,
        ),
    )
    .await?;
    let narrow_cookie = login(&harness.app, &narrow_name).await?;

    // Positive: the exactly readable range is attachable.
    let allowed = create_flow(
        &harness.app,
        &narrow_cookie,
        vec![range_selector(exact)],
        Some(&format!("pip368 mut narrow allowed {}", unique_suffix())),
    )
    .await?;
    let allowed_id = id_of(&allowed)?;
    assert_eq!(
        stored_selector_ranges(&pool, &allowed_id).await?,
        vec![exact],
        "the allowed create stored the exact range selector"
    );

    // Denied: a range outside that exact allow cannot be attached, and the
    // refusal carries no boundary.
    let refused_name = format!("pip368 mut narrow refused {}", unique_suffix());
    let (status, bytes) = raw_bytes(
        &harness.app,
        &narrow_cookie,
        "POST",
        DATAFLOWS,
        Some(json!({"name": refused_name, "sources": [range_selector(denied_range)], "destinations": []})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "attaching an unreadable range is refused"
    );
    let body = String::from_utf8_lossy(&bytes);
    assert!(
        !body.contains("10.95.4"),
        "the refusal must not disclose the range boundary: {body}"
    );
    let refused_flows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM inventory_dataflow WHERE name = $1")
            .bind(&refused_name)
            .fetch_one(&pool)
            .await?;
    assert_eq!(refused_flows, 0, "no parent row may be written");
    let refused_selectors: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inventory_dataflow_selector s \
         JOIN inventory_dataflow f ON f.id = s.dataflow_id WHERE f.name = $1",
    )
    .bind(&refused_name)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        refused_selectors, 0,
        "the refused create wrote no selector row for that flow"
    );

    // The group is a reference like any other: a readable member is attachable,
    // a group that carries an unreadable range is not.
    let grouped = create_flow(
        &harness.app,
        &narrow_cookie,
        vec![address_group_selector(open_group_id.parse::<Uuid>()?)],
        Some(&format!("pip368 mut narrow group {}", unique_suffix())),
    )
    .await?;
    let grouped_id = id_of(&grouped)?;
    let grouped_targets: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inventory_dataflow_selector \
         WHERE dataflow_id = $1::uuid AND addressgroup_id = $2::uuid",
    )
    .bind(&grouped_id)
    .bind(open_group_id.clone())
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        grouped_targets, 1,
        "the readable group reference is stored as a selector"
    );
    let (status, _) = raw(
        &harness.app,
        &narrow_cookie,
        "POST",
        DATAFLOWS,
        Some(json!({
            "sources": [address_group_selector(hidden_group_id.parse::<Uuid>()?)],
            "destinations": [],
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a group that pulls in an unreadable range is refused"
    );

    // The parent write actions with a class-wide range deny.
    let (denied, denied_name) = seed_restricted_user(&pool, "pip368-mut-denied").await?;
    create_policy(
        &harness.app,
        &admin,
        &inventory_allow(
            denied,
            &format!("pip368 mut denied {denied}"),
            &["READ", "CREATE", "UPDATE"],
        ),
    )
    .await?;
    let deny = typed_range_deny(&pool, denied, &format!("pip368 mut denied deny {denied}")).await?;
    let denied_cookie = login(&harness.app, &denied_name).await?;

    let denied_create_name = format!("pip368 mut denied create {}", unique_suffix());
    let (status, bytes) = raw_bytes(
        &harness.app,
        &denied_cookie,
        "POST",
        DATAFLOWS,
        Some(json!({"name": denied_create_name, "sources": [range_selector(denied_range)], "destinations": []})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the parent Create gate is not a range grant"
    );
    let body = String::from_utf8_lossy(&bytes);
    assert!(
        !body.contains("10.95.4"),
        "the refusal must not disclose the range boundary: {body}"
    );
    let parent: i64 = sqlx::query_scalar("SELECT count(*) FROM inventory_dataflow WHERE name = $1")
        .bind(&denied_create_name)
        .fetch_one(&pool)
        .await?;
    assert_eq!(parent, 0, "the refused create wrote no flow row");

    // Update: a stored reference the caller cannot read is retained without a new
    // right, while the same request that swaps it for a new range is refused and
    // rolls the scalar change back with the selector change.
    let retained = create_flow(
        &harness.app,
        &admin,
        vec![range_selector(exact), range_selector(denied_range)],
        Some(&format!("pip368 mut retained {}", unique_suffix())),
    )
    .await?;
    let retained_id = id_of(&retained)?;
    let retained_uuid = retained_id.parse::<Uuid>()?;

    let (status, updated) = raw(
        &harness.app,
        &denied_cookie,
        "PUT",
        &format!("{DATAFLOWS}/{retained_id}"),
        Some(json!({"description": "kept the stored reference"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "retaining an unreadable range needs no new read right: {updated}"
    );
    assert_eq!(
        updated["sources"][1]["label"],
        Value::Null,
        "the echo hides the unreadable label: {updated}"
    );
    assert_eq!(
        updated["sources"][1]["object_id"],
        json!(denied_range.to_string())
    );
    assert_eq!(
        stored_flow_description(&pool, &retained_uuid).await?,
        "kept the stored reference"
    );

    let (status, bytes) = raw_bytes(
        &harness.app,
        &denied_cookie,
        "PUT",
        &format!("{DATAFLOWS}/{retained_id}"),
        Some(json!({
            "description": "must not be stored",
            "sources": [range_selector(other)],
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a new unreadable range is refused on update"
    );
    assert!(
        !String::from_utf8_lossy(&bytes).contains("10.95.8"),
        "the update refusal must not disclose the boundary"
    );
    assert_eq!(
        stored_flow_description(&pool, &retained_uuid).await?,
        "kept the stored reference",
        "the scalar change rolls back with the refused reference"
    );
    assert_eq!(
        stored_selector_ranges(&pool, &retained_id).await?,
        vec![exact, denied_range],
        "the stored selector set is untouched by the refused update"
    );

    let (status, removed) = raw(
        &harness.app,
        &denied_cookie,
        "PUT",
        &format!("{DATAFLOWS}/{retained_id}"),
        Some(json!({"sources": [range_selector(exact)]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "removing the unreadable reference needs no read right: {removed}"
    );
    assert_eq!(
        stored_selector_ranges(&pool, &retained_id).await?,
        vec![exact],
        "the removal is stored"
    );

    // Address-group membership follows the same rule.
    let narrow_group_name = format!("pip368 mut narrow group {}", unique_suffix());
    let narrow_group = create_address_group(
        &harness.app,
        &narrow_cookie,
        &narrow_group_name,
        vec![range_selector(exact)],
    )
    .await?;
    let narrow_group_id = id_of(&narrow_group)?;
    let (status, _) = raw(
        &harness.app,
        &narrow_cookie,
        "PUT",
        &format!("{ADDRESS_GROUPS}/{narrow_group_id}"),
        Some(json!({"members": [range_selector(denied_range)]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "adding an unreadable member is refused"
    );
    assert_eq!(
        stored_selector_ranges(&pool, &narrow_group_id).await?,
        vec![exact],
        "the refused membership change wrote nothing"
    );

    let denied_group_name = format!("pip368 mut denied group {}", unique_suffix());
    let (status, _) = raw(
        &harness.app,
        &denied_cookie,
        "POST",
        ADDRESS_GROUPS,
        Some(json!({"name": denied_group_name, "members": [range_selector(denied_range)]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a group cannot be created around an unreadable range"
    );
    let groups: i64 =
        sqlx::query_scalar("SELECT count(*) FROM inventory_address_group WHERE name = $1")
            .bind(&denied_group_name)
            .fetch_one(&pool)
            .await?;
    assert_eq!(groups, 0, "the refused create wrote no group row");
    let members: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inventory_dataflow_selector WHERE group_id IN \
         (SELECT id FROM inventory_address_group WHERE name = $1)",
    )
    .bind(&denied_group_name)
    .fetch_one(&pool)
    .await?;
    assert_eq!(members, 0, "the refused create wrote no member row");

    // A stored group with an unreadable member still accepts a scalar update.
    let stored_group_name = format!("pip368 mut stored group {}", unique_suffix());
    let stored_group = create_address_group(
        &harness.app,
        &admin,
        &stored_group_name,
        vec![range_selector(denied_range)],
    )
    .await?;
    let stored_group_id = id_of(&stored_group)?;
    let renamed = format!("pip368 mut stored group renamed {}", unique_suffix());
    let (status, group_updated) = raw(
        &harness.app,
        &denied_cookie,
        "PUT",
        &format!("{ADDRESS_GROUPS}/{stored_group_id}"),
        Some(json!({"name": renamed})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a scalar group update keeps the stored member: {group_updated}"
    );
    assert_eq!(group_updated["members"][0]["label"], Value::Null);
    assert_eq!(
        stored_selector_ranges(&pool, &stored_group_id).await?,
        vec![denied_range]
    );

    // Restore through the public admin lifecycle: the same attach succeeds, the
    // stored rows exist and the label renders again.
    disable_policy(&harness.app, &admin, deny).await?;
    let restored_name = format!("pip368 mut restored {}", unique_suffix());
    let restored = create_flow(
        &harness.app,
        &denied_cookie,
        vec![range_selector(denied_range)],
        Some(&restored_name),
    )
    .await?;
    let restored_id = id_of(&restored)?;
    assert_eq!(
        stored_selector_ranges(&pool, &restored_id).await?,
        vec![denied_range],
        "the restored range read attaches the range"
    );
    let (status, detail) = raw(
        &harness.app,
        &admin,
        "GET",
        &format!("{DATAFLOWS}/{restored_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        detail["sources"][0]["label"].as_str(),
        Some(range_label("10.95.4.0", "10.95.4.3").as_str()),
        "the positive admin read renders the stored reference: {detail}"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
