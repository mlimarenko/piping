//! PIP-368: device interfaces (`dcim.interface`) are read through the caller's
//! typed Inventory row predicate and written through the transaction-bound
//! mutation port.
//!
//! The class is a registered coarse public type: its closed projection is the
//! `object_type` discriminator plus the row identity, so no Device or networking
//! facet is invented. The hydrated Device label is decided separately by the
//! Device `Read × Inventory` predicate ANDed with the `Read × CONNECTION_TARGET`
//! ceiling the host lists apply — a hidden Device withholds only the label and
//! leaves the interface row and its structural `device_id`. A device-less stored
//! row needs its own class read only.
//!
//! Writers take the canonical `MutationAccess` decision on the writer's own
//! connection: candidate Create, locked Update/Delete, only-newly-attached
//! reference Reads, and a post-replay stored echo whose Device label is a
//! CURRENT read. Bulk create keeps one transaction per item with collected item
//! errors.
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
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const INTERFACES: &str = "/api/v1/inventory/interfaces";
const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// The exact single-object payload: structural ids, the scoped Device label, the
/// payload columns and the flattened canonical networking attributes.
const INTERFACE_KEYS: [&str; 31] = [
    "cable_connector",
    "cable_end",
    "cable_positions",
    "channel_id",
    "channels",
    "collected_presence",
    "custom_fields",
    "description",
    "device_id",
    "device_name",
    "duplex",
    "enabled",
    "id",
    "label",
    "mgmt_only",
    "mode",
    "mtu",
    "name",
    "poe_mode",
    "poe_type",
    "rf_channel",
    "rf_channel_frequency",
    "rf_channel_width",
    "rf_role",
    "speed",
    "tx_power",
    "type",
    "vlan_translation_policy_id",
    "wireless_lans",
    "wireless_link_id",
    "wwn",
];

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

/// One Inventory allow for the given mutation actions on the given objects, or on
/// every Inventory row when `ids` is empty.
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

fn connection_read(user: Uuid, name: &str, id: Uuid) -> Value {
    read_policy(
        user,
        name,
        &["connection_target"],
        vec![format!("connection_target:{id}")],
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

/// A real `dcim_interface`; `device_id` is `NULL` for the device-less case.
async fn seed_interface(
    pool: &PgPool,
    device: Option<Uuid>,
    name: &str,
    interface_type: &str,
    document: &Value,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_interface (id, custom_field_data, name, label, description, \
         mark_connected, enabled, _name, type, mgmt_only, device_id) \
         VALUES ($1, $2::jsonb, $3, '', '', false, true, $3, $4, false, $5)",
    )
    .bind(id)
    .bind(document.to_string())
    .bind(name)
    .bind(interface_type)
    .bind(device)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_wireless_lan(pool: &PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO wireless_wirelesslan (id, custom_field_data, ssid, description, comments) \
         VALUES ($1,'{}'::jsonb,$2,'','')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_wireless_link(pool: &PgPool, a: Uuid, b: Uuid, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO wireless_wirelesslink \
         (id, custom_field_data, interface_a_id, interface_b_id, description, comments) \
         VALUES ($1,'{}'::jsonb,$2,$3,$4,'')",
    )
    .bind(id)
    .bind(a)
    .bind(b)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_vlan_translation_policy(pool: &PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_vlantranslationpolicy (id, custom_field_data, comments, name, description) \
         VALUES ($1,'{}'::jsonb,'',$2,'')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn interface_count_named(pool: &PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM dcim_interface WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn interface_read_scope_labels_counts_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_ifr", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, device_a_name) = common::seed_device(&pool, "ifr-a").await?;
    let (device_b, _) = common::seed_device(&pool, "ifr-b").await?;
    let document = json!({});
    let iface_a = seed_interface(
        &pool,
        Some(device_a),
        &format!("pip368if-{suffix}-a"),
        "virtual",
        &document,
    )
    .await?;
    let iface_b = seed_interface(
        &pool,
        Some(device_b),
        &format!("pip368if-{suffix}-b"),
        "virtual",
        &document,
    )
    .await?;
    let iface_none = seed_interface(
        &pool,
        None,
        &format!("pip368if-{suffix}-n"),
        "virtual",
        &document,
    )
    .await?;
    let iface_hidden = seed_interface(
        &pool,
        Some(device_a),
        &format!("pip368if-{suffix}-h"),
        "virtual",
        &document,
    )
    .await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-ifr").await?;
    // Inventory read on three interfaces and both Devices; the connection-target
    // ceiling only on Device A, so Device B keeps its row but loses its label.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 ifr rows {reader}"),
            &[iface_a, iface_b, iface_none, device_a, device_b],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(reader, &format!("pip368 ifr ct {reader}"), device_a),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    // Scoped page and total.
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{INTERFACES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&page), 3, "only the granted rows count: {page}");
    let mut ids = item_ids(&page);
    ids.sort();
    let mut expected = vec![
        iface_a.to_string(),
        iface_b.to_string(),
        iface_none.to_string(),
    ];
    expected.sort();
    assert_eq!(ids, expected);
    assert!(
        item_ids(&page)
            .iter()
            .all(|id| *id != iface_hidden.to_string()),
        "a row outside the predicate is absent"
    );

    // Independent Device label ceiling: A visible, B withheld, structural ids kept.
    let a = item(&page, iface_a);
    assert_eq!(a["device_id"], json!(device_a.to_string()));
    assert_eq!(a["device_name"], json!(device_a_name.as_str()));
    let b = item(&page, iface_b);
    assert_eq!(b["device_id"], json!(device_b.to_string()));
    assert!(
        b["device_name"].is_null(),
        "a Device without the connection-target read keeps its id but not its label: {b}"
    );
    let none = item(&page, iface_none);
    assert!(none["device_id"].is_null());
    assert!(
        none["device_name"].is_null(),
        "a device-less row needs its own class read only: {none}"
    );

    // Search runs over the visible set only.
    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{INTERFACES}?limit=100&search=pip368if-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&searched), 3, "a hidden row is not searchable");

    // Filtering and pagination are applied inside the same visible set.
    let (status, filtered) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{INTERFACES}?limit=100&device_id={device_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&filtered), 1);
    assert_eq!(item_ids(&filtered), vec![iface_a.to_string()]);
    let (status, offset_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{INTERFACES}?limit=2&offset=2"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(offset_page["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        total(&offset_page),
        3,
        "the empty-offset fallback keeps the scoped total: {offset_page}"
    );

    // Detail: exact payload shape for an allowed row.
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{INTERFACES}/{iface_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response_keys(&detail),
        INTERFACE_KEYS.map(str::to_string).to_vec()
    );
    assert_eq!(detail["device_name"], json!(device_a_name.as_str()));
    let (status, _hidden_detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{INTERFACES}/{iface_hidden}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a row outside the predicate is indistinguishable from a missing one"
    );

    // No applicable read grant is a refusal; a granted-but-empty scope is an
    // empty page, not a 403.
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-ifr-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{INTERFACES}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{INTERFACES}/{iface_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-ifr-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 ifr empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_page) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{INTERFACES}?limit=10"),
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
        &format!("{INTERFACES}/{iface_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A personal token narrows the same rows: its scope is the row ceiling.
    let (status, token_body) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 ifr token {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{iface_b}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "token created");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{INTERFACES}?limit=100"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let scoped: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(total(&scoped), 1, "the token ceiling selects one row");
    assert_eq!(item_ids(&scoped), vec![iface_b.to_string()]);
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{INTERFACES}/{iface_a}"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a row outside the token scope is hidden"
    );
    assert!(!bytes.is_empty());

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn interface_writer_authority_references_current_echo_and_bulk() -> TestResult {
    let harness = isolated_app::harness("pip368_ifw", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, device_a_name) = common::seed_device(&pool, "ifw-a").await?;
    let (device_b, _) = common::seed_device(&pool, "ifw-b").await?;
    let (device_hidden, _) = common::seed_device(&pool, "ifw-h").await?;
    let imported_document = json!({"pip368_imported": "keep-me"});
    let iface_a = seed_interface(
        &pool,
        Some(device_a),
        &format!("pip368ifw-{suffix}-a"),
        "virtual",
        &imported_document,
    )
    .await?;
    let iface_w1 = seed_interface(
        &pool,
        Some(device_a),
        &format!("pip368ifw-{suffix}-w1"),
        "ieee802.11ac",
        &json!({}),
    )
    .await?;
    let iface_w2 = seed_interface(
        &pool,
        Some(device_b),
        &format!("pip368ifw-{suffix}-w2"),
        "ieee802.11ac",
        &json!({}),
    )
    .await?;
    let iface_w3 = seed_interface(
        &pool,
        Some(device_b),
        &format!("pip368ifw-{suffix}-w3"),
        "ieee802.11ac",
        &json!({}),
    )
    .await?;
    let iface_del = seed_interface(
        &pool,
        Some(device_a),
        &format!("pip368ifw-{suffix}-del"),
        "ieee802.11ac",
        &json!({}),
    )
    .await?;
    let policy_readable = seed_vlan_translation_policy(&pool, &format!("ifw-r-{suffix}")).await?;
    let policy_hidden = seed_vlan_translation_policy(&pool, &format!("ifw-h-{suffix}")).await?;
    let lan_readable = seed_wireless_lan(&pool, &format!("ifw-l1-{suffix}")).await?;
    let lan_hidden = seed_wireless_lan(&pool, &format!("ifw-l2-{suffix}")).await?;
    let link_readable =
        seed_wireless_link(&pool, iface_w1, iface_w2, &format!("ifw-link-{suffix}")).await?;
    let link_other =
        seed_wireless_link(&pool, iface_w2, iface_w3, &format!("ifw-other-{suffix}")).await?;
    // A membership the interface owner may not have written itself; the canonical
    // delete cascade retires it with the row.
    sqlx::query(
        "INSERT INTO dcim_interface_wirelesslans (id, interface_id, wirelesslan_id) \
         VALUES ($1,$2,$3)",
    )
    .bind(Uuid::now_v7())
    .bind(iface_del)
    .bind(lan_readable)
    .execute(&pool)
    .await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-ifw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 ifw create {writer}"),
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
            &format!("pip368 ifw refs {writer}"),
            &[
                device_a,
                policy_readable,
                link_readable,
                link_other,
                lan_readable,
            ],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(writer, &format!("pip368 ifw ct {writer}"), device_a),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 ifw update {writer}"),
            &["UPDATE"],
            &[iface_a, iface_w1],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 ifw delete {writer}"),
            &["DELETE"],
            &[iface_del],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    // Required Device: an unreadable Device refuses the create and stores nothing.
    let hidden_name = format!("pip368ifw-{suffix}-hidden");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        INTERFACES,
        Some(json!({
            "device_id": device_hidden.to_string(),
            "name": hidden_name,
            "type": "virtual",
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Device refuses the create"
    );
    assert_eq!(interface_count_named(&pool, &hidden_name).await?, 0);

    // A newly attached VLAN-translation policy needs its own Read.
    let before = interface_count_named(&pool, &format!("pip368ifw-{suffix}-c")).await?;
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        INTERFACES,
        Some(json!({
            "device_id": device_a.to_string(),
            "name": format!("pip368ifw-{suffix}-c"),
            "type": "virtual",
            "vlan_translation_policy_id": policy_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable reference refuses the create"
    );
    assert_eq!(
        interface_count_named(&pool, &format!("pip368ifw-{suffix}-c")).await?,
        before
    );

    // Authorized create: required Device plus readable reference, exact echo.
    let created_name = format!("pip368ifw-{suffix}-new");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        INTERFACES,
        Some(json!({
            "device_id": device_a.to_string(),
            "name": created_name,
            "type": "virtual",
            "speed": "1000000000000",
            "rf_channel_frequency": 2412.123,
            "vlan_translation_policy_id": policy_readable.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert_eq!(created["device_id"], json!(device_a.to_string()));
    assert_eq!(created["device_name"], json!(device_a_name.as_str()));
    assert_eq!(
        created["speed"],
        json!("1000000000000"),
        "speed keeps its exact bigint string"
    );
    assert_eq!(created["rf_channel_frequency"], json!(2412.123));
    assert_eq!(
        created["vlan_translation_policy_id"],
        json!(policy_readable.to_string())
    );
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    assert_eq!(interface_count_named(&pool, &created_name).await?, 1);

    // Update needs its own action only (no standalone Interface Read), and the
    // payload has no host field: the stored device never moves.
    let renamed = format!("pip368ifw-{suffix}-renamed");
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{INTERFACES}/{iface_a}"),
        Some(json!({"device_id": device_b.to_string(), "name": renamed})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update: {updated}");
    assert_eq!(updated["name"], json!(renamed.as_str()));
    assert_eq!(updated["device_id"], json!(device_a.to_string()));
    let stored_device: Option<Uuid> =
        sqlx::query_scalar("SELECT device_id FROM dcim_interface WHERE id = $1")
            .bind(iface_a)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_device,
        Some(device_a),
        "an update cannot move the host"
    );

    // A newly attached unreadable policy is refused; the stored one is unchanged.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{INTERFACES}/{iface_a}"),
        Some(json!({"vlan_translation_policy_id": policy_hidden.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a newly attached unreadable policy is refused"
    );

    // Wireless ownership: a real link endpoint can be attached, then the interface
    // cannot detach or move it — that stays the WirelessLink owner's decision.
    let (status, linked) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{INTERFACES}/{iface_w1}"),
        Some(json!({
            "wireless_link_id": link_readable.to_string(),
            "wireless_lans": [lan_readable.to_string()],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "wireless attach: {linked}");
    assert_eq!(linked["wireless_link_id"], json!(link_readable.to_string()));
    assert_eq!(linked["wireless_lans"], json!([lan_readable.to_string()]));
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{INTERFACES}/{iface_w1}"),
        Some(json!({"wireless_lans": [lan_readable.to_string(), lan_hidden.to_string()]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a newly attached unreadable LAN is refused"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{INTERFACES}/{iface_w1}"),
        Some(json!({"wireless_link_id": null})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a real WirelessLink cannot be detached from the Interface"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{INTERFACES}/{iface_w1}"),
        Some(json!({"wireless_link_id": link_other.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the interface cannot move to a link it is not an endpoint of"
    );
    // Omitted LANs validate the retained memberships without replacing them.
    let (status, omitted) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{INTERFACES}/{iface_w1}"),
        Some(json!({"name": format!("pip368ifw-{suffix}-w1b")})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "omitted LANs: {omitted}");
    assert_eq!(
        omitted["wireless_lans"],
        json!([lan_readable.to_string()]),
        "omitted memberships stay retained"
    );
    assert_eq!(
        omitted["wireless_link_id"],
        json!(link_readable.to_string())
    );

    // A second writer with Update only: the mutation is allowed, but the Device
    // label is a CURRENT read and is withheld; unchanged references need no new
    // Read, a newly attached one does.
    let (masker, masker_name) = seed_restricted_user(&pool, "pip368-ifw-mask").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            masker,
            &format!("pip368 ifw mask update {masker}"),
            &["UPDATE"],
            &[iface_a, iface_w1],
        ),
    )
    .await?;
    let masker_cookie = login(&harness.app, &masker_name).await?;
    let (status, masked) = request(
        &harness.app,
        &masker_cookie,
        "PUT",
        &format!("{INTERFACES}/{iface_a}"),
        Some(json!({"label": format!("masked-{suffix}")})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only echo: {masked}");
    assert_eq!(
        masked["device_id"],
        json!(device_a.to_string()),
        "the structural host id survives a hidden label"
    );
    assert!(
        masked["device_name"].is_null(),
        "an unreadable Device label is withheld on the current echo: {masked}"
    );
    let (status, same_lans) = request(
        &harness.app,
        &masker_cookie,
        "PUT",
        &format!("{INTERFACES}/{iface_w1}"),
        Some(json!({"wireless_lans": [lan_readable.to_string()]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an explicit unchanged LAN needs no new read: {same_lans}"
    );
    let (status, _) = request(
        &harness.app,
        &masker_cookie,
        "PUT",
        &format!("{INTERFACES}/{iface_w1}"),
        Some(json!({"wireless_lans": [lan_readable.to_string(), lan_hidden.to_string()]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a newly attached LAN still needs its read"
    );
    let stored_lans: Vec<Uuid> = sqlx::query_scalar(
        "SELECT wirelesslan_id FROM dcim_interface_wirelesslans WHERE interface_id = $1 \
         ORDER BY wirelesslan_id",
    )
    .bind(iface_w1)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        stored_lans,
        vec![lan_readable],
        "a refused write stores nothing"
    );

    // Exact scaling: the maximum signed bigint survives, omission preserves,
    // explicit null clears.
    let (status, scaled) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{INTERFACES}/{iface_a}"),
        Some(
            json!({"speed": "9223372036854775807", "mtu": 9000, "rf_channel_frequency": 5180.456}),
        ),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "exact scaling: {scaled}");
    assert_eq!(scaled["speed"], json!("9223372036854775807"));
    assert_eq!(scaled["mtu"], json!(9000));
    assert_eq!(scaled["rf_channel_frequency"], json!(5180.456));
    let (status, cleared) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{INTERFACES}/{iface_a}"),
        Some(json!({"mtu": null, "rf_channel_frequency": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(cleared["mtu"].is_null(), "explicit null clears");
    assert!(cleared["rf_channel_frequency"].is_null());
    assert_eq!(
        cleared["speed"],
        json!("9223372036854775807"),
        "omission preserves the stored value"
    );

    // The stored imported document is never rewritten by an interface patch.
    let stored_document: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_interface WHERE id = $1")
            .bind(iface_a)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_document, imported_document);

    // Delete is its own decision; the real FK cascade retires the membership; a
    // missing row keeps the idempotent 204 contract.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{INTERFACES}/{iface_del}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    let memberships: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM dcim_interface_wirelesslans WHERE interface_id = $1",
    )
    .bind(iface_del)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        memberships, 0,
        "the interface delete cascades its memberships"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{INTERFACES}/{iface_del}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "a missing row stays idempotent"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{INTERFACES}/{iface_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");

    // Bulk create stays per-item: the refused item rolls back and leaves no row,
    // the allowed item commits.
    let bulk_ok = format!("pip368ifw-{suffix}-bulk-ok");
    let bulk_denied = format!("pip368ifw-{suffix}-bulk-denied");
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{INTERFACES}/bulk"),
        Some(json!({
            "items": [
                {"device_id": device_a.to_string(), "name": bulk_ok, "type": "virtual"},
                {"device_id": device_hidden.to_string(), "name": bulk_denied, "type": "virtual"},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(1));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(1));
    assert_eq!(interface_count_named(&pool, &bulk_ok).await?, 1);
    assert_eq!(
        interface_count_named(&pool, &bulk_denied).await?,
        0,
        "a refused item leaves no partial row"
    );

    // An active personal token narrowed while it really waits on the owning lock:
    // the current decision refuses and nothing is stored.
    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 ifw wait token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{iface_a}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "wait token created");
    let waiting_bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let waiting_token_id = Uuid::parse_str(waiting_bearer.split('_').nth(1).ok_or("token id")?)?;
    let name_before: String = sqlx::query_scalar("SELECT name FROM dcim_interface WHERE id = $1")
        .bind(iface_a)
        .fetch_one(&pool)
        .await?;
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    // A valid write payload, so the request really reaches the owning lock.
    let pending_body = json!({"name": format!("pip368ifw-{suffix}-must-not-persist")}).to_string();
    let pending = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("{INTERFACES}/{iface_a}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {waiting_bearer}"))
        .body(axum::body::Body::from(pending_body))
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let app: Router = harness.app.clone();
    let waiting = tokio::spawn(async move { app.oneshot(pending).await });
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let waiting_now: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                 WHERE l.locktype = 'advisory' AND NOT l.granted \
                   AND $1 = ANY(pg_blocking_pids(l.pid)))",
            )
            .bind(holder_pid)
            .fetch_one(&pool)
            .await?;
            if waiting_now {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    let narrowed = sqlx::query(
        "DELETE FROM auth_user_api_token_scope WHERE token_id = $1 AND action = 'UPDATE'",
    )
    .bind(waiting_token_id)
    .execute(&mut *holder)
    .await?
    .rows_affected();
    assert_eq!(narrowed, 1, "the update scope is removed while it waits");
    holder.commit().await?;
    let response = match tokio::time::timeout(std::time::Duration::from_secs(20), waiting).await?? {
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
        denial["code"],
        json!("TOKEN_SCOPE_DENIED"),
        "the canonical scope denial, not an auth or validation failure"
    );
    let name_after: String = sqlx::query_scalar("SELECT name FROM dcim_interface WHERE id = $1")
        .bind(iface_a)
        .fetch_one(&pool)
        .await?;
    assert_eq!(name_after, name_before, "the denied write stored nothing");

    // The created row is the writer's own record and keeps its exact payload.
    let (status, created_detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{INTERFACES}/{created_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created_detail["speed"], json!("1000000000000"));

    isolated_app::shutdown(harness).await?;
    Ok(())
}
