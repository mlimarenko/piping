//! PIP-368: Wireless LAN groups, Wireless LANs, Wireless Links and Site Types are
//! read through the caller's typed Inventory row predicate and written through
//! the transaction-bound mutation port.
//!
//! All four classes are registered coarse public types: the row predicate carries
//! the identity and the `object_type` discriminator only, so no tenant/site/role
//! facet is invented here. Updates decide the object `Update` and only the
//! references whose stored value or declared type actually changed; a create
//! decides its candidate `Create` plus every reference it attaches. Site Type
//! updates and deletes are mutation-only decisions on the locked preimage.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::time::Duration;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const GROUPS: &str = "/api/v1/inventory/wireless_lan_groups";
const LANS: &str = "/api/v1/inventory/wireless_lans";
const LINKS: &str = "/api/v1/inventory/wireless_links";
const SITE_TYPES: &str = "/api/v1/inventory/site_types";
const POLICIES: &str = "/api/v1/admin/access-control/policies";
const API_TOKENS: &str = "/api/v1/user/settings/api-tokens";

/// The exact single-object payload of a Wireless LAN group: the stored row
/// columns, the three specific columns and the custom-field envelope.
const GROUP_KEYS: [&str; 13] = [
    "comments",
    "created",
    "custom_fields",
    "description",
    "external_id",
    "id",
    "last_updated",
    "name",
    "owner_id",
    "parent_id",
    "piping_synced_at",
    "slug",
    "tags",
];

const LAN_KEYS: [&str; 20] = [
    "auth_cipher",
    "auth_psk",
    "auth_type",
    "comments",
    "created",
    "custom_fields",
    "description",
    "external_id",
    "group_id",
    "id",
    "last_updated",
    "owner_id",
    "piping_synced_at",
    "scope_id",
    "scope_type",
    "ssid",
    "status",
    "tags",
    "tenant_id",
    "vlan_id",
];

const LINK_KEYS: [&str; 20] = [
    "auth_cipher",
    "auth_psk",
    "auth_type",
    "comments",
    "created",
    "custom_fields",
    "description",
    "distance",
    "distance_unit",
    "external_id",
    "id",
    "interface_a_id",
    "interface_b_id",
    "last_updated",
    "owner_id",
    "piping_synced_at",
    "ssid",
    "status",
    "tags",
    "tenant_id",
];

const SITE_TYPE_KEYS: [&str; 5] = ["custom_fields", "description", "id", "name", "slug"];

async fn seed_restricted_user(pool: &PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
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
    let (status, _response) = common::request_with_auth(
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
    Ok(())
}

fn read_policy(user: Uuid, name: &str, resource_types: &[&str], resources: Vec<String>) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": ["READ"],
        "resource_types": resource_types,
        "resources": resources,
        "subjects": [format!("user:{user}")],
        "enabled": true,
    })
}

/// One Inventory grant for the given actions on the given objects, or on every
/// Inventory row when `ids` is empty.
fn action_policy(user: Uuid, name: &str, actions: &[&str], ids: &[Uuid]) -> Value {
    let resources = if ids.is_empty() {
        vec!["*".to_string()]
    } else {
        ids.iter().map(|id| format!("inventory:{id}")).collect()
    };
    json!({
        "name": name,
        "effect": "allow",
        "actions": actions,
        "resource_types": ["inventory"],
        "resources": resources,
        "subjects": [format!("user:{user}")],
        "enabled": true,
    })
}

fn inventory_read(user: Uuid, name: &str, ids: &[Uuid]) -> Value {
    read_policy(
        user,
        name,
        &["inventory"],
        ids.iter().map(|id| format!("inventory:{id}")).collect(),
    )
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

fn response_keys(body: &Value) -> Vec<String> {
    let mut keys: Vec<String> = body
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys
}

fn expected_keys(keys: &[&str]) -> Vec<String> {
    let mut expected: Vec<String> = keys.iter().map(|key| (*key).to_string()).collect();
    expected.sort();
    expected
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

async fn create_personal_token(
    app: &Router,
    cookie: &str,
    name: &str,
    scopes: Value,
) -> TestResult<String> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        API_TOKENS,
        Some(json!({"name": name, "scopes": scopes})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("personal token create answered {status}: {body}").into());
    }
    Ok(body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned())
}

fn token_id(bearer: &str) -> TestResult<Uuid> {
    Ok(Uuid::parse_str(
        bearer.split('_').nth(1).ok_or("token id component")?,
    )?)
}

async fn content_type_id(pool: &PgPool, token: &str) -> TestResult<Uuid> {
    let (app_label, model) = token.split_once('.').ok_or("content type token")?;
    Ok(sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = $1 AND model = $2",
    )
    .bind(app_label)
    .bind(model)
    .fetch_one(pool)
    .await?)
}

/// A real `wireless_wirelesslangroup`; the MPTT columns are the stored zeros the
/// native insert path also writes.
async fn seed_group(
    pool: &PgPool,
    name: &str,
    parent: Option<Uuid>,
    owner: Option<Uuid>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO wireless_wirelesslangroup \
         (id, custom_field_data, name, slug, description, lft, rght, tree_id, level, \
          parent_id, comments, owner_id, tags) \
         VALUES ($1, '{}'::jsonb, $2, $3, '', 0, 0, 0, 0, $4, '', $5, $6)",
    )
    .bind(id)
    .bind(name)
    .bind(name)
    .bind(parent)
    .bind(owner)
    .bind(Vec::<String>::new())
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real `wireless_wirelesslan`. The polymorphic scope stores the declared type
/// as an `inventory_content_type` id, never a guessed UUID kind.
#[allow(clippy::too_many_arguments)]
async fn seed_lan(
    pool: &PgPool,
    ssid: &str,
    group: Option<Uuid>,
    status: &str,
    vlan: Option<Uuid>,
    tenant: Option<Uuid>,
    scope: Option<(&str, Uuid)>,
    owner: Option<Uuid>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let scope_type_id = match scope {
        Some((token, _)) => Some(content_type_id(pool, token).await?),
        None => None,
    };
    sqlx::query(
        "INSERT INTO wireless_wirelesslan \
         (id, custom_field_data, ssid, group_id, status, vlan_id, tenant_id, \
          scope_type_id, scope_id, description, comments, owner_id, tags) \
         VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, $8, '', '', $9, $10)",
    )
    .bind(id)
    .bind(ssid)
    .bind(group)
    .bind(status)
    .bind(vlan)
    .bind(tenant)
    .bind(scope_type_id)
    .bind(scope.map(|(_, id)| id))
    .bind(owner)
    .bind(Vec::<String>::new())
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real `wireless_wirelesslink` between two stored interfaces.
async fn seed_link(
    pool: &PgPool,
    interface_a: Uuid,
    interface_b: Uuid,
    ssid: &str,
    status: &str,
    tenant: Option<Uuid>,
    owner: Option<Uuid>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO wireless_wirelesslink \
         (id, custom_field_data, interface_a_id, interface_b_id, ssid, status, tenant_id, \
          description, comments, owner_id, tags) \
         VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, '', '', $7, $8)",
    )
    .bind(id)
    .bind(interface_a)
    .bind(interface_b)
    .bind(ssid)
    .bind(status)
    .bind(tenant)
    .bind(owner)
    .bind(Vec::<String>::new())
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real `dcim_interface`; `ieee802.11ax` is a wireless type the link validator
/// accepts.
async fn seed_interface(pool: &PgPool, device: Uuid, name: &str, kind: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_interface \
         (id, custom_field_data, name, label, description, mark_connected, enabled, \
          _name, type, mgmt_only, device_id) \
         VALUES ($1, '{}'::jsonb, $2, '', '', false, true, $2, $3, false, $4)",
    )
    .bind(id)
    .bind(name)
    .bind(kind)
    .bind(device)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_owner(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-owner-{}", unique_suffix());
    sqlx::query("INSERT INTO users_owner (id, name, description) VALUES ($1, $2, '')")
        .bind(id)
        .bind(&name)
        .execute(pool)
        .await?;
    Ok(id)
}

async fn seed_tenant(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-tenant-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO tenancy_tenant (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '')",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_vlan(pool: &PgPool, vid: i16, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-vlan-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO ipam_vlan (id, custom_field_data, vid, name, status, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, 'active', '', '')",
    )
    .bind(id)
    .bind(vid)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_site(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-site-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_site \
         (id, custom_field_data, name, slug, status, facility, description, \
          physical_address, shipping_address, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, 'active', '', '', '', '', '')",
    )
    .bind(id)
    .bind(&name)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_site_type(pool: &PgPool, name: &str, description: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_sitetype (id, name, slug, description, custom_field_data) \
         VALUES ($1, $2, $3, $4, '{}'::jsonb)",
    )
    .bind(id)
    .bind(name)
    .bind(name)
    .bind(description)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn lan_count_ssid(pool: &PgPool, ssid: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM wireless_wirelesslan WHERE ssid = $1")
            .bind(ssid)
            .fetch_one(pool)
            .await?,
    )
}

async fn stored_lan_group(pool: &PgPool, id: Uuid) -> TestResult<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("SELECT group_id FROM wireless_wirelesslan WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

async fn stored_lan_owner(pool: &PgPool, id: Uuid) -> TestResult<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("SELECT owner_id FROM wireless_wirelesslan WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

async fn stored_lan_scope(pool: &PgPool, id: Uuid) -> TestResult<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("SELECT scope_id FROM wireless_wirelesslan WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

async fn stored_lan_scope_type(pool: &PgPool, id: Uuid) -> TestResult<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("SELECT scope_type_id FROM wireless_wirelesslan WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

async fn stored_link_ssid(pool: &PgPool, id: Uuid) -> TestResult<String> {
    Ok(
        sqlx::query_scalar("SELECT ssid FROM wireless_wirelesslink WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

async fn stored_site_type(pool: &PgPool, id: Uuid) -> TestResult<(String, String, String)> {
    Ok(
        sqlx::query_as("SELECT name, slug, description FROM dcim_sitetype WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

async fn site_type_count_named(pool: &PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM dcim_sitetype WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

/// Wait until PostgreSQL reports the spawned writer waiting on the holder's
/// advisory lock. No `sleep`: the loop yields, bounded by one timeout.
async fn wait_for_advisory_wait(pool: &PgPool, holder_pid: i32) -> TestResult {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let waiting_now: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                 WHERE l.locktype = 'advisory' AND NOT l.granted \
                   AND $1 = ANY(pg_blocking_pids(l.pid)))",
            )
            .bind(holder_pid)
            .fetch_one(pool)
            .await?;
            if waiting_now {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    Ok(())
}

/// Wait until PostgreSQL reports the spawned writer waiting on the holder's row
/// lock. No `sleep`: the loop yields, bounded by one timeout.
async fn wait_for_row_lock_wait(pool: &PgPool, holder_pid: i32) -> TestResult {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let waiting_now: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity a \
                 WHERE a.datname = current_database() AND a.wait_event_type = 'Lock' \
                   AND $1 = ANY(pg_blocking_pids(a.pid)))",
            )
            .bind(holder_pid)
            .fetch_one(pool)
            .await?;
            if waiting_now {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    Ok(())
}

fn denial_code(body: &Value) -> String {
    body["code"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("no code in {body}"))
}

/// Wireless groups, LANs and links read through the caller's coarse row
/// predicate: allow / deny / personal-token ceiling on list, search, filter and
/// detail, an honest scoped total, and the empty-page count fallback.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn wireless_reads_scope_search_filter_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_wireless_r", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let group_visible = seed_group(&pool, &format!("pip368wr-{suffix}-ga"), None, None).await?;
    let group_hidden = seed_group(&pool, &format!("pip368hx-{suffix}-gb"), None, None).await?;
    let owner = seed_owner(&pool, "pip368-wr").await?;
    let tenant = seed_tenant(&pool, &format!("pip368wr-{suffix}")).await?;
    let vlan = seed_vlan(&pool, 177, &format!("pip368wr-{suffix}")).await?;

    let lan_visible = seed_lan(
        &pool,
        &format!("pip368wr-{suffix}-lan"),
        Some(group_visible),
        "active",
        Some(vlan),
        Some(tenant),
        None,
        Some(owner),
    )
    .await?;
    // A second LAN in the SAME readable group stays hidden: the row predicate,
    // not the group grant, decides the page.
    let lan_hidden_same_group = seed_lan(
        &pool,
        &format!("pip368hx-{suffix}-lan"),
        Some(group_visible),
        "reserved",
        None,
        None,
        None,
        None,
    )
    .await?;

    let (device, _) = common::seed_device(&pool, &format!("pip368wr-{suffix}")).await?;
    let iface_a1 = seed_interface(&pool, device, "wr-a1", "ieee802.11ax").await?;
    let iface_b1 = seed_interface(&pool, device, "wr-b1", "ieee802.11ax").await?;
    let iface_a2 = seed_interface(&pool, device, "wr-a2", "ieee802.11ax").await?;
    let iface_b2 = seed_interface(&pool, device, "wr-b2", "ieee802.11ax").await?;
    let link_visible = seed_link(
        &pool,
        iface_a1,
        iface_b1,
        &format!("pip368wr-{suffix}-lna"),
        "connected",
        Some(tenant),
        Some(owner),
    )
    .await?;
    let link_hidden = seed_link(
        &pool,
        iface_a2,
        iface_b2,
        &format!("pip368hx-{suffix}-lnb"),
        "planned",
        None,
        None,
    )
    .await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-wrr").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 wr rows {reader}"),
            &[group_visible, lan_visible, link_visible],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    // Groups: one granted row, the second group absent from page and total.
    let (status, groups) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&groups), 1, "only the granted group counts: {groups}");
    assert_eq!(item_ids(&groups), vec![group_visible.to_string()]);
    assert_eq!(
        item(&groups, group_visible)["name"],
        json!(format!("pip368wr-{suffix}-ga")),
        "the list row is the granted row: {groups}"
    );
    assert_eq!(
        groups["limit"],
        json!(100),
        "the envelope reports the applied clamp: {groups}"
    );
    let (status, group_search) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}?limit=100&search=pip368hx-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&group_search),
        0,
        "a hidden group is not searchable: {group_search}"
    );
    let (status, group_filter) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}?limit=100&parent_id={group_visible}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&group_filter), 0, "no granted group has that parent");

    // LANs: the page, total and every filter agree with the same grant.
    let (status, lans) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{LANS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&lans), 1, "only the granted LAN counts: {lans}");
    assert_eq!(item_ids(&lans), vec![lan_visible.to_string()]);
    let (status, lan_search) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{LANS}?limit=100&search=pip368hx-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&lan_search), 0, "search stays inside the grant");
    let (status, by_group) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{LANS}?limit=100&group_id={group_visible}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&by_group),
        1,
        "the readable group's second LAN is still hidden: {by_group}"
    );
    assert_eq!(item_ids(&by_group), vec![lan_visible.to_string()]);
    let (status, by_status) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{LANS}?limit=100&status=reserved"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&by_status),
        0,
        "a hidden row cannot be reached through a filter: {by_status}"
    );
    let (status, by_vlan) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{LANS}?limit=100&vlan_id={vlan}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_vlan), 1);
    assert_eq!(item_ids(&by_vlan), vec![lan_visible.to_string()]);

    // The empty-page fallback keeps the honest scoped count.
    let (status, empty_offset) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{LANS}?limit=5&offset=50"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty_offset["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        total(&empty_offset),
        1,
        "the empty page still reports the scoped total: {empty_offset}"
    );

    // Links: page, filter and detail.
    let (status, links) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{LINKS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&links), 1, "only the granted link counts: {links}");
    assert_eq!(item_ids(&links), vec![link_visible.to_string()]);
    let (status, link_filter) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{LINKS}?limit=100&interface_a_id={iface_a1}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&link_filter), 1);
    assert_eq!(item_ids(&link_filter), vec![link_visible.to_string()]);
    let (status, hidden_link_filter) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{LINKS}?limit=100&interface_a_id={iface_a2}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&hidden_link_filter),
        0,
        "the hidden link's endpoint filter cannot reveal it"
    );

    // Detail: exact payload shapes and the hidden row is a 404.
    let (status, group_detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}/{group_visible}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response_keys(&group_detail), expected_keys(&GROUP_KEYS));
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}/{group_hidden}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a group outside the predicate is indistinguishable from a missing one"
    );
    let (status, lan_detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{LANS}/{lan_visible}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response_keys(&lan_detail), expected_keys(&LAN_KEYS));
    assert_eq!(lan_detail["status"], json!("active"));
    assert_eq!(lan_detail["group_id"], json!(group_visible.to_string()));
    assert_eq!(lan_detail["vlan_id"], json!(vlan.to_string()));
    assert_eq!(lan_detail["tenant_id"], json!(tenant.to_string()));
    assert_eq!(lan_detail["owner_id"], json!(owner.to_string()));
    assert!(lan_detail["scope_id"].is_null());
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{LANS}/{lan_hidden_same_group}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, link_detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{LINKS}/{link_visible}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response_keys(&link_detail), expected_keys(&LINK_KEYS));
    assert_eq!(link_detail["interface_a_id"], json!(iface_a1.to_string()));
    assert_eq!(link_detail["interface_b_id"], json!(iface_b1.to_string()));
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{LINKS}/{link_hidden}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // No Inventory read grant at all is a refusal on every collection.
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-wr-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    for collection in [GROUPS, LANS, LINKS] {
        let (status, _) = request(
            &harness.app,
            &outsider_cookie,
            "GET",
            &format!("{collection}?limit=10"),
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "no read grant for {collection}"
        );
    }
    for (collection, id) in [
        (GROUPS, group_visible),
        (LANS, lan_visible),
        (LINKS, link_visible),
    ] {
        let (status, _) = request(
            &harness.app,
            &outsider_cookie,
            "GET",
            &format!("{collection}/{id}"),
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "no read grant for {collection}"
        );
    }

    // A grant that matches no row is an empty page, not a 403.
    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-wr-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 wr empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_page) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{LANS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&empty_page), 0);
    assert_eq!(item_ids(&empty_page), Vec::<String>::new());
    let (status, empty_offset) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{LANS}?limit=10&offset=5"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&empty_offset), 0);
    assert_eq!(empty_offset["items"].as_array().map(Vec::len), Some(0));
    let (status, _) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{LANS}/{lan_visible}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A personal token is a ceiling on the same predicate.
    let bearer = create_personal_token(
        &harness.app,
        &reader_cookie,
        &format!("pip368 wlr token {suffix}"),
        json!([
            {"action": "read", "resource_type": "inventory",
             "resource_pattern": format!("inventory:{lan_visible}")},
        ]),
    )
    .await?;
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{LANS}?limit=100"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let scoped: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(total(&scoped), 1, "the token ceiling selects one LAN");
    assert_eq!(item_ids(&scoped), vec![lan_visible.to_string()]);
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{LANS}/{lan_visible}"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!bytes.is_empty());
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{GROUPS}?limit=100"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the ceiling narrows the page instead of widening it"
    );
    let ceiling: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        total(&ceiling),
        0,
        "the LAN-scoped token sees no group: {ceiling}"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Site Types read through the caller's coarse row predicate with the same
/// allow / deny / personal-token shape as the Wireless collections.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_type_reads_scope_search_and_details() -> TestResult {
    let harness = isolated_app::harness("pip368_site_type_r", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let visible = seed_site_type(
        &pool,
        &format!("pip368sr-{suffix}-a"),
        "visible description",
    )
    .await?;
    let hidden = seed_site_type(&pool, &format!("pip368sh-{suffix}-b"), "hidden").await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-str").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(reader, &format!("pip368 str rows {reader}"), &[visible]),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{SITE_TYPES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&page), 1, "only the granted site type counts: {page}");
    assert_eq!(item_ids(&page), vec![visible.to_string()]);
    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{SITE_TYPES}?limit=100&search=pip368sh-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&searched),
        0,
        "a hidden site type is not searchable: {searched}"
    );
    let (status, matched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{SITE_TYPES}?limit=100&search=pip368sr-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&matched), 1);
    assert_eq!(item_ids(&matched), vec![visible.to_string()]);
    let (status, empty_offset) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{SITE_TYPES}?limit=5&offset=40"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty_offset["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        total(&empty_offset),
        1,
        "the empty page keeps the scoped total: {empty_offset}"
    );

    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{SITE_TYPES}/{visible}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response_keys(&detail), expected_keys(&SITE_TYPE_KEYS));
    assert_eq!(detail["name"], json!(format!("pip368sr-{suffix}-a")));
    assert_eq!(detail["description"], json!("visible description"));
    assert_eq!(detail["custom_fields"], json!({}));
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{SITE_TYPES}/{hidden}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a site type outside the predicate is a 404"
    );

    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-str-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{SITE_TYPES}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{SITE_TYPES}/{visible}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-str-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 str empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_page) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{SITE_TYPES}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&empty_page), 0);
    assert_eq!(item_ids(&empty_page), Vec::<String>::new());
    let (status, _) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{SITE_TYPES}/{visible}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let bearer = create_personal_token(
        &harness.app,
        &reader_cookie,
        &format!("pip368 str token {suffix}"),
        json!([
            {"action": "read", "resource_type": "inventory",
             "resource_pattern": format!("inventory:{visible}")},
        ]),
    )
    .await?;
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{SITE_TYPES}?limit=100"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let scoped: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(total(&scoped), 1, "the token ceiling selects one site type");
    assert_eq!(item_ids(&scoped), vec![visible.to_string()]);
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{SITE_TYPES}/{hidden}"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a site type outside the token scope is hidden"
    );
    assert!(!bytes.is_empty());

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A Wireless LAN update decides `Update` on the object and only the references
/// whose stored value actually changed: an unchanged group/vlan/tenant/owner
/// scope needs no new `Read`, a changed unreadable target is refused and stores
/// nothing, and a changed readable scope persists.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn wireless_lan_update_authorizes_only_changed_references() -> TestResult {
    let harness = isolated_app::harness("pip368_wireless_w", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let group_readable = seed_group(&pool, &format!("pip368ww-{suffix}-ga"), None, None).await?;
    let group_hidden = seed_group(&pool, &format!("pip368wh-{suffix}-gh"), None, None).await?;
    let vlan_readable = seed_vlan(&pool, 211, &format!("pip368ww-{suffix}")).await?;
    let vlan_hidden = seed_vlan(&pool, 212, &format!("pip368wh-{suffix}")).await?;
    let tenant_readable = seed_tenant(&pool, &format!("pip368ww-{suffix}")).await?;
    let tenant_hidden = seed_tenant(&pool, &format!("pip368wh-{suffix}")).await?;
    let owner_readable = seed_owner(&pool, "pip368-ww").await?;
    let owner_hidden = seed_owner(&pool, "pip368-wh").await?;
    let owner_denied = seed_owner(&pool, "pip368-wd").await?;
    let site_readable = seed_site(&pool, &format!("pip368ww-{suffix}")).await?;
    let site_hidden = seed_site(&pool, &format!("pip368wh-{suffix}")).await?;
    let site_denied = seed_site(&pool, &format!("pip368wd-{suffix}")).await?;

    let lan_open = seed_lan(
        &pool,
        &format!("pip368ww-{suffix}-open"),
        Some(group_readable),
        "active",
        Some(vlan_readable),
        Some(tenant_readable),
        None,
        Some(owner_readable),
    )
    .await?;
    let lan_hidden = seed_lan(
        &pool,
        &format!("pip368wh-{suffix}-hidden"),
        Some(group_hidden),
        "reserved",
        Some(vlan_hidden),
        Some(tenant_hidden),
        Some(("dcim.site", site_hidden)),
        Some(owner_hidden),
    )
    .await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-wwriter").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 ww update {writer}"),
            &["UPDATE"],
            &[lan_open, lan_hidden],
        ),
    )
    .await?;
    // The only reference the writer may read is the scope it will attach. The
    // group/vlan/tenant/owner targets stay unreadable on purpose.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 ww refs {writer}"),
            &[site_readable],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    // Every stored reference is repeated unchanged and none of them is readable:
    // the update still succeeds because only changed values need a new Read.
    let (status, unchanged) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{LANS}/{lan_open}"),
        Some(json!({
            "description": "unchanged references",
            "group_id": group_readable.to_string(),
            "vlan_id": vlan_readable.to_string(),
            "tenant_id": tenant_readable.to_string(),
            "owner_id": owner_readable.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "unchanged references need no new read: {unchanged}"
    );
    assert_eq!(unchanged["description"], json!("unchanged references"));
    assert_eq!(unchanged["group_id"], json!(group_readable.to_string()));
    assert_eq!(unchanged["vlan_id"], json!(vlan_readable.to_string()));
    assert_eq!(unchanged["tenant_id"], json!(tenant_readable.to_string()));
    assert_eq!(unchanged["owner_id"], json!(owner_readable.to_string()));
    assert_eq!(
        stored_lan_group(&pool, lan_open).await?,
        Some(group_readable)
    );

    // The same holds for a row whose every reference is invisible to the writer,
    // including the polymorphic scope.
    let (status, unchanged_hidden) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{LANS}/{lan_hidden}"),
        Some(json!({
            "description": "hidden references kept",
            "group_id": group_hidden.to_string(),
            "vlan_id": vlan_hidden.to_string(),
            "tenant_id": tenant_hidden.to_string(),
            "owner_id": owner_hidden.to_string(),
            "scope_type": "dcim.site",
            "scope_id": site_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged scope needs no read: {unchanged_hidden}"
    );
    assert_eq!(
        unchanged_hidden["scope_type"],
        json!("dcim.site"),
        "the stored declared type round-trips: {unchanged_hidden}"
    );
    assert_eq!(unchanged_hidden["scope_id"], json!(site_hidden.to_string()));

    // A changed owner the writer cannot read is refused before any write.
    let (status, denial) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{LANS}/{lan_hidden}"),
        Some(json!({"owner_id": owner_denied.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a changed unreadable owner is refused: {denial}"
    );
    assert_eq!(
        stored_lan_owner(&pool, lan_hidden).await?,
        Some(owner_hidden),
        "a refused update stores nothing"
    );

    // A changed scope the writer cannot read is refused and stores nothing.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{LANS}/{lan_open}"),
        Some(json!({
            "scope_type": "dcim.site",
            "scope_id": site_denied.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a changed unreadable scope target is refused"
    );
    assert!(
        stored_lan_scope(&pool, lan_open).await?.is_none(),
        "a refused scope change stores nothing"
    );
    assert!(
        stored_lan_scope_type(&pool, lan_open).await?.is_none(),
        "a refused scope change stores no declared type either"
    );

    // A changed group the writer cannot read is refused likewise.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{LANS}/{lan_open}"),
        Some(json!({"group_id": group_hidden.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a changed unreadable group is refused"
    );
    assert_eq!(
        stored_lan_group(&pool, lan_open).await?,
        Some(group_readable),
        "a refused group change keeps the stored group"
    );

    // The same change against a readable target is accepted and stored.
    let (status, scoped) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{LANS}/{lan_open}"),
        Some(json!({
            "scope_type": "dcim.site",
            "scope_id": site_readable.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a readable scope is accepted: {scoped}"
    );
    assert_eq!(scoped["scope_type"], json!("dcim.site"));
    assert_eq!(scoped["scope_id"], json!(site_readable.to_string()));
    assert_eq!(
        stored_lan_scope(&pool, lan_open).await?,
        Some(site_readable),
        "the readable scope is stored"
    );
    assert_eq!(
        stored_lan_scope_type(&pool, lan_open).await?,
        Some(content_type_id(&pool, "dcim.site").await?),
        "the declared type is stored as the registered content type"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A Wireless LAN bulk keeps its per-item contract: the refused item rolls back
/// alone while the allowed item commits, and the response carries both halves.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn wireless_lan_bulk_partial_success_leaves_no_refused_row() -> TestResult {
    let harness = isolated_app::harness("pip368_wireless_bulk", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let group_readable = seed_group(&pool, &format!("pip368wb-{suffix}-ga"), None, None).await?;
    let group_hidden = seed_group(&pool, &format!("pip368bh-{suffix}-gh"), None, None).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-wbulk").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 wbulk create {writer}"),
            &["CREATE"],
            &[],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 wbulk refs {writer}"),
            &[group_readable],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let accepted_ssid = format!("pip368wb-{suffix}-ok");
    let refused_ssid = format!("pip368bh-{suffix}-no");
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{LANS}/bulk"),
        Some(json!({
            "items": [
                {"ssid": accepted_ssid, "group_id": group_readable.to_string()},
                {"ssid": refused_ssid, "group_id": group_hidden.to_string()},
            ],
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the batch keeps its envelope: {bulk}"
    );
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(1));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(1));
    assert_eq!(bulk["created"][0]["ssid"], json!(accepted_ssid.as_str()));
    assert_eq!(
        bulk["errors"][0]["index"],
        json!(2),
        "the refused row keeps its 1-based position: {bulk}"
    );
    assert_eq!(
        lan_count_ssid(&pool, &accepted_ssid).await?,
        1,
        "the allowed item commits"
    );
    assert_eq!(
        lan_count_ssid(&pool, &refused_ssid).await?,
        0,
        "a refused item leaves no partial row"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Site Type writes: allow / deny / personal token, mutation-only Update and
/// Delete, the stored echo and a denied write that persists nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_type_write_authority_mutation_only_and_token() -> TestResult {
    let harness = isolated_app::harness("pip368_site_type_w", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let updatable = seed_site_type(&pool, &format!("pip368sw-{suffix}-u"), "stored").await?;
    let deletable = seed_site_type(&pool, &format!("pip368sw-{suffix}-d"), "stored").await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-stw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 stw create {writer}"),
            &["CREATE"],
            &[],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 stw update {writer}"),
            &["UPDATE"],
            &[],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 stw delete {writer}"),
            &["DELETE"],
            &[],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let (denied, denied_name) = seed_restricted_user(&pool, "pip368-stwd").await?;
    let _ = denied;
    let denied_cookie = login(&harness.app, &denied_name).await?;

    // Create: exact echo and the stored row.
    let created_name = format!("pip368sw-{suffix}-created");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        SITE_TYPES,
        Some(json!({
            "name": created_name,
            "slug": created_name,
            "description": "created",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert_eq!(response_keys(&created), expected_keys(&SITE_TYPE_KEYS));
    assert_eq!(created["name"], json!(created_name.as_str()));
    assert_eq!(created["description"], json!("created"));
    assert_eq!(created["custom_fields"], json!({}));
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored_created = stored_site_type(&pool, created_id).await?;
    assert_eq!(stored_created.0, created_name, "the name is stored");
    assert_eq!(stored_created.2, "created", "the description is stored");

    // Update needs its own action only: the same caller holds no Site Type Read.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "GET",
        &format!("{SITE_TYPES}/{updatable}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the writer holds no detail Read on the row it may update"
    );
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{SITE_TYPES}/{updatable}"),
        Some(json!({"description": "updated without a read"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update: {updated}");
    assert_eq!(updated["name"], json!(format!("pip368sw-{suffix}-u")));
    assert_eq!(updated["description"], json!("updated without a read"));
    let (name, slug, description) = stored_site_type(&pool, updatable).await?;
    assert_eq!(
        name,
        format!("pip368sw-{suffix}-u"),
        "the omitted name stays"
    );
    assert_eq!(
        slug,
        format!("pip368sw-{suffix}-u"),
        "the omitted slug stays"
    );
    assert_eq!(description, "updated without a read");

    // A denied create writes no row.
    let denied_name_value = format!("pip368sw-{suffix}-denied");
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        SITE_TYPES,
        Some(json!({
            "name": denied_name_value,
            "slug": denied_name_value,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Create grant is refused");
    assert_eq!(
        site_type_count_named(&pool, &denied_name_value).await?,
        0,
        "a refused create persists nothing"
    );

    // A denied update and a denied delete persist nothing either.
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "PUT",
        &format!("{SITE_TYPES}/{updatable}"),
        Some(json!({"description": "must not persist"})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Update grant is refused");
    assert_eq!(
        stored_site_type(&pool, updatable).await?.2,
        "updated without a read",
        "a refused update changes nothing"
    );
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "DELETE",
        &format!("{SITE_TYPES}/{deletable}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");
    assert_eq!(
        site_type_count_named(&pool, &format!("pip368sw-{suffix}-d")).await?,
        1,
        "a refused delete keeps the row"
    );

    // Delete is its own decision and needs no parent Read.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{SITE_TYPES}/{deletable}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    assert_eq!(
        site_type_count_named(&pool, &format!("pip368sw-{suffix}-d")).await?,
        0,
        "the stored row is removed"
    );

    // A personal token with the three Inventory scopes drives the same paths.
    let bearer = create_personal_token(
        &harness.app,
        &writer_cookie,
        &format!("pip368 stw token {suffix}"),
        json!([
            {"action": "create", "resource_type": "inventory", "resource_pattern": "inventory:*"},
            {"action": "update", "resource_type": "inventory", "resource_pattern": "inventory:*"},
            {"action": "delete", "resource_type": "inventory", "resource_pattern": "inventory:*"},
        ]),
    )
    .await?;
    let token_name = format!("pip368sw-{suffix}-token");
    let token_payload = json!({
        "name": token_name,
        "slug": token_name,
        "description": "by token",
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        SITE_TYPES,
        Some(token_payload.as_str()),
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "token create");
    let token_created: Value = serde_json::from_slice(&bytes)?;
    let token_id_value = Uuid::parse_str(token_created["id"].as_str().ok_or("token row id")?)?;
    assert_eq!(site_type_count_named(&pool, &token_name).await?, 1);
    let token_update_payload = json!({"description": "token updated"}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{SITE_TYPES}/{token_id_value}"),
        Some(token_update_payload.as_str()),
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "token update");
    let token_updated: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(token_updated["description"], json!("token updated"));
    assert_eq!(
        stored_site_type(&pool, token_id_value).await?.2,
        "token updated"
    );
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{SITE_TYPES}/{token_id_value}"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "token delete");
    assert_eq!(
        site_type_count_named(&pool, &token_name).await?,
        0,
        "the token delete is committed"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A Wireless Link update really waits on the owning hardware-graph lock; the
/// writer's personal token scope is revoked during that wait, so the current
/// decision refuses with the canonical scope denial and stores nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn wireless_link_update_revoked_scope_while_waiting_on_hardware_graph() -> TestResult {
    let harness = isolated_app::harness("pip368_wireless_wait", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device, _) = common::seed_device(&pool, &format!("pip368wlw-{suffix}")).await?;
    let iface_a = seed_interface(&pool, device, "wlw-a", "ieee802.11ax").await?;
    let iface_b = seed_interface(&pool, device, "wlw-b", "ieee802.11ax").await?;
    let ssid = format!("pip368wlw-{suffix}");
    let link = seed_link(&pool, iface_a, iface_b, &ssid, "connected", None, None).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-wlwait").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 wlwait update {writer}"),
            &["UPDATE"],
            &[link],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 wlwait refs {writer}"),
            &[iface_a, iface_b],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let bearer = create_personal_token(
        &harness.app,
        &writer_cookie,
        &format!("pip368 wlwait token {suffix}"),
        json!([
            {"action": "update", "resource_type": "inventory",
             "resource_pattern": format!("inventory:{link}")},
            {"action": "read", "resource_type": "inventory", "resource_pattern": "inventory:*"},
        ]),
    )
    .await?;
    let token = token_id(&bearer)?;

    let ssid_before = stored_link_ssid(&pool, link).await?;
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;

    // A valid payload, so the request really reaches the owning lock.
    let pending_body = json!({"ssid": format!("pip368wlw-{suffix}-wait")}).to_string();
    let pending = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("{LINKS}/{link}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(axum::body::Body::from(pending_body))
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let app: Router = harness.app.clone();
    let waiting = tokio::spawn(async move { app.oneshot(pending).await });
    wait_for_advisory_wait(&pool, holder_pid).await?;

    let narrowed = sqlx::query(
        "DELETE FROM auth_user_api_token_scope \
         WHERE token_id = $1 AND lower(action) = 'update'",
    )
    .bind(token)
    .execute(&mut *holder)
    .await?
    .rows_affected();
    assert_eq!(narrowed, 1, "the update scope is removed while it waits");
    holder.commit().await?;

    let response = match tokio::time::timeout(Duration::from_secs(20), waiting).await?? {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let denial_status = response.status();
    let denial_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let denial: Value = serde_json::from_slice(&denial_bytes)?;
    assert_eq!(
        denial_status,
        StatusCode::FORBIDDEN,
        "the active token lost Update and is refused"
    );
    assert_eq!(
        denial_code(&denial),
        "TOKEN_SCOPE_DENIED",
        "the canonical scope denial, not an auth or validation failure"
    );
    assert_eq!(
        stored_link_ssid(&pool, link).await?,
        ssid_before,
        "the denied write stored nothing"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A Site Type update waits on the row `FOR UPDATE` preimage lock; the writer's
/// personal token scope is revoked during that wait, so the current decision
/// refuses and nothing is stored.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_type_update_revoked_scope_while_waiting_on_row_lock() -> TestResult {
    let harness = isolated_app::harness("pip368_site_type_wait", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let site_type = seed_site_type(&pool, &format!("pip368swt-{suffix}"), "stored").await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-stwait").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 stwait update {writer}"),
            &["UPDATE"],
            &[site_type],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let bearer = create_personal_token(
        &harness.app,
        &writer_cookie,
        &format!("pip368 stwait token {suffix}"),
        json!([
            {"action": "update", "resource_type": "inventory",
             "resource_pattern": format!("inventory:{site_type}")},
        ]),
    )
    .await?;
    let token = token_id(&bearer)?;

    let stored_before = stored_site_type(&pool, site_type).await?;
    // A plain row holder: a Site Type writes no hardware graph, so the preimage
    // `FOR UPDATE` is the write-order lock the request waits on.
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT id FROM dcim_sitetype WHERE id = $1 FOR UPDATE")
        .bind(site_type)
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;

    let pending_body = json!({"description": format!("must-not-persist-{suffix}")}).to_string();
    let pending = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("{SITE_TYPES}/{site_type}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(axum::body::Body::from(pending_body))
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let app: Router = harness.app.clone();
    let waiting = tokio::spawn(async move { app.oneshot(pending).await });
    wait_for_row_lock_wait(&pool, holder_pid).await?;

    let narrowed = sqlx::query(
        "DELETE FROM auth_user_api_token_scope \
         WHERE token_id = $1 AND lower(action) = 'update'",
    )
    .bind(token)
    .execute(&mut *holder)
    .await?
    .rows_affected();
    assert_eq!(narrowed, 1, "the update scope is removed while it waits");
    holder.commit().await?;

    let response = match tokio::time::timeout(Duration::from_secs(20), waiting).await?? {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let denial_status = response.status();
    let denial_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let denial: Value = serde_json::from_slice(&denial_bytes)?;
    assert_eq!(
        denial_status,
        StatusCode::FORBIDDEN,
        "the active token lost Update and is refused"
    );
    assert_eq!(
        denial_code(&denial),
        "TOKEN_SCOPE_DENIED",
        "the canonical scope denial, not an auth or validation failure"
    );
    assert_eq!(
        stored_site_type(&pool, site_type).await?,
        stored_before,
        "the denied update stored nothing"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
