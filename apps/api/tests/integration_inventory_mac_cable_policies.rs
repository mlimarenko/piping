//! PIP-368: MAC addresses (`dcim.macaddress`) and cables (`dcim.cable`) are read
//! through the caller's typed Inventory row predicate and written through the
//! transaction-bound mutation port.
//!
//! Both classes are registered coarse public types: their closed projection is
//! the `object_type` discriminator plus the row identity, so no facet is
//! invented. The reference labels are decided separately:
//!
//! - `dcim_macaddress.assigned_object` is a polymorphic generic FK with no
//!   database constraint. Its stored `(type_id, object_id)` survives an
//!   unreadable target (the token and the id stay), and only the label is
//!   withheld. The stored document is masked by the canonical custom-field
//!   owner, never projected raw.
//! - `dcim_cable.bundle_name` is a reference label of `dcim.cablebundle` with
//!   its own `Read`; `bundle_id` is structural and is always present.
//!
//! Writers take the canonical `MutationAccess` decision on the writer's own
//! connection: candidate Create without a standalone Read, mutation-only
//! Update/Delete, a reference `Read` only for a changed/new reference, and the
//! post-replay stored echo. Bulk keeps the per-item partial-success contract.
//!
//! The cabling workstation renders only endpoints of the kinds and ids the
//! caller may read, and a trace of a visible endpoint never reveals a hidden
//! peer.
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
use piping_inventory_domain::custom_fields::domain::{
    CustomFieldType, FilterLogic, NewCustomFieldDefinition, UiEditable, UiVisible,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const MAC_ADDRESSES: &str = "/api/v1/inventory/mac-addresses";
const CABLES: &str = "/api/v1/inventory/cables";
const CABLING_ENDPOINTS: &str = "/api/v1/inventory/cabling/endpoints";
const CABLING_TRACE: &str = "/api/v1/inventory/cabling/trace";
const POLICIES: &str = "/api/v1/admin/access-control/policies";
const API_TOKENS: &str = "/api/v1/user/settings/api-tokens";

/// The exact single-object MAC payload.
const MAC_KEYS: [&str; 6] = [
    "assigned_object",
    "comments",
    "custom_fields",
    "description",
    "id",
    "mac_address",
];

/// The exact single-object cable payload.
const CABLE_KEYS: [&str; 9] = [
    "bundle_id",
    "bundle_name",
    "color",
    "id",
    "label",
    "length",
    "length_unit",
    "status",
    "type",
];

// ---------------------------------------------------------------------------
// Shared harness helpers
// ---------------------------------------------------------------------------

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

/// One Inventory allow for the given actions on the given objects, or on every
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

/// The `Read × CONNECTION_TARGET` leg a host reference label must also pass.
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

async fn request_bearer(
    app: &Router,
    bearer: &str,
    method: &str,
    path: &str,
) -> TestResult<(StatusCode, Value)> {
    let (status, bytes) =
        common::request_with_auth(app, method, path, None, None, Some(bearer)).await?;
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

fn assert_keys(body: &Value, expected: &[&str]) {
    let mut expected: Vec<String> = expected.iter().map(|key| (*key).to_string()).collect();
    expected.sort();
    assert_eq!(response_keys(body), expected, "exact payload keys: {body}");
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

fn sorted_item_ids(body: &Value) -> Vec<String> {
    let mut ids = item_ids(body);
    ids.sort();
    ids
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

async fn content_type_id(pool: &PgPool, app_label: &str, model: &str) -> TestResult<Uuid> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = $1 AND model = $2",
    )
    .bind(app_label)
    .bind(model)
    .fetch_one(pool)
    .await?)
}

/// A process-unique `macaddr` literal; Postgres renders it back in the same
/// lowercase colon form.
fn unique_mac() -> String {
    let id = Uuid::now_v7();
    let bytes = id.as_bytes();
    format!(
        "02:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4]
    )
}

// ---------------------------------------------------------------------------
// Seeded native rows
// ---------------------------------------------------------------------------

async fn seed_interface(
    pool: &PgPool,
    device: Uuid,
    name: &str,
    cable_id: Option<Uuid>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_interface \
         (id, custom_field_data, device_id, name, _name, label, description, type, \
          enabled, mgmt_only, mark_connected, cable_id) \
         VALUES ($1, '{}'::jsonb, $2, $3, $3, '', '', 'virtual', true, false, false, $4)",
    )
    .bind(id)
    .bind(device)
    .bind(name)
    .bind(cable_id)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_front_port(pool: &PgPool, device: Uuid, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_frontport \
         (id, custom_field_data, device_id, name, label, description, mark_connected, \
          type, color, positions, cable_id) \
         VALUES ($1, '{}'::jsonb, $2, $3, '', '', false, '8p8c', '', 1, NULL)",
    )
    .bind(id)
    .bind(device)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_virtual_machine(pool: &PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO virtualization_virtualmachine \
         (id, custom_field_data, name, status, comments, description, \
          interface_count, virtual_disk_count, serial, start_on_boot) \
         VALUES ($1, '{}'::jsonb, $2, 'active', '', '', 0, 0, '', '')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_vm_interface(pool: &PgPool, virtual_machine: Uuid, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO virtualization_vminterface \
         (id, custom_field_data, virtual_machine_id, name, _name, enabled, description) \
         VALUES ($1, '{}'::jsonb, $2, $3, $3, true, '')",
    )
    .bind(id)
    .bind(virtual_machine)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real `dcim_macaddress`; `assigned` is the materialized
/// `(assigned_object_type_id, assigned_object_id)` pair the GFK stores.
async fn seed_mac(
    pool: &PgPool,
    mac_address: &str,
    assigned: Option<(Uuid, Uuid)>,
    description: &str,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let (assigned_object_type_id, assigned_object_id) = match assigned {
        Some((type_id, object_id)) => (Some(type_id), Some(object_id)),
        None => (None, None),
    };
    sqlx::query(
        "INSERT INTO dcim_macaddress \
         (id, custom_field_data, mac_address, assigned_object_type_id, assigned_object_id, \
          description, comments) \
         VALUES ($1, '{}'::jsonb, $2::macaddr, $3, $4, $5, '')",
    )
    .bind(id)
    .bind(mac_address)
    .bind(assigned_object_type_id)
    .bind(assigned_object_id)
    .bind(description)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_cable_bundle(pool: &PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_cablebundle (id, custom_field_data, name, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, '', '')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_cable(pool: &PgPool, label: &str, bundle_id: Option<Uuid>) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_cable \
         (id, custom_field_data, status, label, color, comments, description, profile, bundle_id) \
         VALUES ($1, '{}'::jsonb, 'connected', $2, '', '', '', '', $3)",
    )
    .bind(id)
    .bind(label)
    .bind(bundle_id)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn mac_assignment(
    pool: &PgPool,
    id: Uuid,
) -> TestResult<(Option<Uuid>, Option<Uuid>, String)> {
    Ok(sqlx::query_as(
        "SELECT assigned_object_type_id, assigned_object_id, description \
         FROM dcim_macaddress WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?)
}

async fn mac_count_by_description(pool: &PgPool, description: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM dcim_macaddress WHERE description = $1")
            .bind(description)
            .fetch_one(pool)
            .await?,
    )
}

async fn mac_exists(pool: &PgPool, id: Uuid) -> TestResult<bool> {
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM dcim_macaddress WHERE id = $1)")
            .bind(id)
            .fetch_one(pool)
            .await?;
    Ok(exists)
}

async fn cable_bundle_of(pool: &PgPool, id: Uuid) -> TestResult<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("SELECT bundle_id FROM dcim_cable WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

async fn cable_label_of(pool: &PgPool, id: Uuid) -> TestResult<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT label FROM dcim_cable WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

async fn cable_count_by_label(pool: &PgPool, label: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM dcim_cable WHERE label = $1")
            .bind(label)
            .fetch_one(pool)
            .await?,
    )
}

async fn cable_exists(pool: &PgPool, id: Uuid) -> TestResult<bool> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM dcim_cable WHERE id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await?;
    Ok(exists)
}

/// Mint a personal access token for `cookie` and return `(id, raw value)`.
async fn mint_token(
    app: &Router,
    cookie: &str,
    name: &str,
    action: &str,
    resource_id: Uuid,
) -> TestResult<(Uuid, String)> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        API_TOKENS,
        Some(json!({
            "name": name,
            "scopes": [
                {"action": action, "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{resource_id}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "token created: {body}");
    let raw = body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let token_id = Uuid::parse_str(raw.split('_').nth(1).ok_or("token id")?)?;
    Ok((token_id, raw))
}

// ---------------------------------------------------------------------------
// 1. MAC reads
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn mac_read_scope_assignment_label_counts_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_mac_r", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device, device_name) = common::seed_device(&pool, "pip368macr").await?;
    let iface_visible_name = format!("pip368macr-{suffix}-iface-visible");
    let iface_hidden_name = format!("pip368macr-{suffix}-iface-hidden");
    let iface_visible = seed_interface(&pool, device, &iface_visible_name, None).await?;
    let iface_hidden = seed_interface(&pool, device, &iface_hidden_name, None).await?;
    let vm = seed_virtual_machine(&pool, &format!("pip368macr-{suffix}-vm")).await?;
    let vm_iface_name = format!("pip368macr-{suffix}-veth0");
    let vm_iface = seed_vm_interface(&pool, vm, &vm_iface_name).await?;

    let interface_type = content_type_id(&pool, "dcim", "interface").await?;
    let vminterface_type = content_type_id(&pool, "virtualization", "vminterface").await?;

    let mac_a_literal = unique_mac();
    let mac_b_literal = unique_mac();
    let mac_c_literal = unique_mac();
    let mac_hidden_literal = unique_mac();
    let mac_a = seed_mac(
        &pool,
        &mac_a_literal,
        Some((interface_type, iface_visible)),
        &format!("pip368mac-{suffix}-a"),
    )
    .await?;
    let mac_b = seed_mac(
        &pool,
        &mac_b_literal,
        Some((interface_type, iface_hidden)),
        &format!("pip368mac-{suffix}-b"),
    )
    .await?;
    let mac_c = seed_mac(
        &pool,
        &mac_c_literal,
        Some((vminterface_type, vm_iface)),
        &format!("pip368mac-{suffix}-c"),
    )
    .await?;
    let mac_hidden_description = format!("pip368mac-{suffix}-hidden");
    let mac_hidden = seed_mac(&pool, &mac_hidden_literal, None, &mac_hidden_description).await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-macr").await?;
    // The MAC rows plus the two readable assignment targets. The hidden
    // interface keeps its stored identity and loses only its label.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 macr rows {reader}"),
            &[mac_a, mac_b, mac_c, iface_visible, vm_iface],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    // Scoped page and total.
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MAC_ADDRESSES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "page: {page}");
    assert_eq!(total(&page), 3, "only the granted rows count: {page}");
    let mut expected = vec![mac_a.to_string(), mac_b.to_string(), mac_c.to_string()];
    expected.sort();
    assert_eq!(sorted_item_ids(&page), expected);
    assert!(
        !item_ids(&page)
            .iter()
            .any(|id| *id == mac_hidden.to_string()),
        "a row outside the predicate is absent"
    );

    // A readable assignment target always renders its own label; the Device
    // qualifier is withheld here because this reader holds no Device row read at
    // all. A hidden target keeps the stored token and id and renders no label.
    let a = item(&page, mac_a);
    assert_eq!(
        a["assigned_object"]["object_type"],
        json!("dcim.interface"),
        "the stored token survives: {a}"
    );
    assert_eq!(
        a["assigned_object"]["object_id"],
        json!(iface_visible.to_string())
    );
    assert_eq!(
        a["assigned_object"]["label"],
        json!(iface_visible_name.as_str()),
        "an unreadable parent keeps the readable target's base label: {a}"
    );

    let b = item(&page, mac_b);
    assert_eq!(b["assigned_object"]["object_type"], json!("dcim.interface"));
    assert_eq!(
        b["assigned_object"]["object_id"],
        json!(iface_hidden.to_string()),
        "the identity stays when the target is unreadable: {b}"
    );
    assert!(
        b["assigned_object"]["label"].is_null(),
        "an unreadable target renders no label: {b}"
    );

    let c = item(&page, mac_c);
    assert_eq!(
        c["assigned_object"]["object_type"],
        json!("virtualization.vminterface")
    );
    assert_eq!(
        c["assigned_object"]["object_id"],
        json!(vm_iface.to_string())
    );
    assert_eq!(
        c["assigned_object"]["label"],
        json!(vm_iface_name.as_str()),
        "an unreadable VirtualMachine keeps the readable target's base label: {c}"
    );

    // Search runs over the MAC columns only and cannot reach a hidden row.
    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MAC_ADDRESSES}?limit=100&search=pip368mac-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&searched), 3, "a hidden row is not searchable");
    let (status, hidden_search) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MAC_ADDRESSES}?limit=100&search={mac_hidden_description}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&hidden_search),
        0,
        "a search over a hidden row's own columns yields nothing: {hidden_search}"
    );

    // Filtering stays inside the visible set and is structural.
    let (status, filtered_iface) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MAC_ADDRESSES}?limit=100&assigned_object_id={iface_hidden}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&filtered_iface),
        1,
        "the assignment filter is structural: {filtered_iface}"
    );
    assert_eq!(item_ids(&filtered_iface), vec![mac_b.to_string()]);
    let (status, filtered_type) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MAC_ADDRESSES}?limit=100&assigned_object_type_id={interface_type}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&filtered_type),
        2,
        "two granted MACs name an interface"
    );

    // The empty-page offset keeps the scoped total through the count fallback.
    let (status, offset_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MAC_ADDRESSES}?limit=3&offset=3&sort=mac_address&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(offset_page["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        total(&offset_page),
        3,
        "the empty-offset fallback keeps the scoped total: {offset_page}"
    );

    // Detail: exact payload and the same label decision as the list.
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MAC_ADDRESSES}/{mac_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "detail: {detail}");
    assert_keys(&detail, &MAC_KEYS);
    assert_eq!(detail["mac_address"], json!(mac_a_literal));
    assert_eq!(
        detail["assigned_object"]["label"], a["assigned_object"]["label"],
        "the detail renders the same label as the list"
    );
    let (status, hidden_detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MAC_ADDRESSES}/{mac_hidden}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a row outside the predicate is indistinguishable from a missing one"
    );
    assert!(hidden_detail["code"].is_string());

    // A reader that holds the Device row read AND the connection-target ceiling
    // gets exactly one qualifier appended: list and detail render the same string.
    let (qualified, qualified_name) = seed_restricted_user(&pool, "pip368-macr-q").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            qualified,
            &format!("pip368 macr qualified {qualified}"),
            &[mac_a, iface_visible, device],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(qualified, &format!("pip368 macr q ct {qualified}"), device),
    )
    .await?;
    let qualified_cookie = login(&harness.app, &qualified_name).await?;
    let qualified_label = format!("{iface_visible_name} @ {device_name}");
    let (status, qualified_page) = request(
        &harness.app,
        &qualified_cookie,
        "GET",
        &format!("{MAC_ADDRESSES}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "qualified page: {qualified_page}");
    let qualified_row = item(&qualified_page, mac_a);
    assert_eq!(
        qualified_row["assigned_object"]["label"],
        json!(qualified_label.as_str()),
        "a visible parent appends exactly one qualifier: {qualified_row}"
    );
    let (status, qualified_detail) = request(
        &harness.app,
        &qualified_cookie,
        "GET",
        &format!("{MAC_ADDRESSES}/{mac_a}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "qualified detail: {qualified_detail}"
    );
    assert_eq!(
        qualified_detail["assigned_object"]["label"], qualified_row["assigned_object"]["label"],
        "the detail and the list agree on the qualified label"
    );

    // No grant is a refusal; a granted-but-empty scope is an empty page.
    let (_, outsider_name) = seed_restricted_user(&pool, "pip368-macr-out").await?;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{MAC_ADDRESSES}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{MAC_ADDRESSES}/{mac_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-macr-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 macr empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_page) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{MAC_ADDRESSES}?limit=10"),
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
        &format!("{MAC_ADDRESSES}/{mac_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A personal token narrows the rows it reaches.
    let (_, reader_bearer) = mint_token(
        &harness.app,
        &reader_cookie,
        &format!("pip368 macr token {suffix}"),
        "read",
        mac_a,
    )
    .await?;
    let (status, scoped) = request_bearer(
        &harness.app,
        &reader_bearer,
        "GET",
        &format!("{MAC_ADDRESSES}?limit=100"),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "token page: {scoped}");
    assert_eq!(total(&scoped), 1, "the token ceiling selects one row");
    assert_eq!(item_ids(&scoped), vec![mac_a.to_string()]);
    let (status, scoped_search) = request_bearer(
        &harness.app,
        &reader_bearer,
        "GET",
        &format!("{MAC_ADDRESSES}?limit=100&search=pip368mac-{suffix}"),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&scoped_search), 1, "search stays under the ceiling");
    let (status, scoped_filter) = request_bearer(
        &harness.app,
        &reader_bearer,
        "GET",
        &format!("{MAC_ADDRESSES}?limit=100&assigned_object_id={iface_hidden}"),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&scoped_filter),
        0,
        "the filter cannot reach a row outside the token scope"
    );
    let (status, scoped_detail) = request_bearer(
        &harness.app,
        &reader_bearer,
        "GET",
        &format!("{MAC_ADDRESSES}/{mac_a}"),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = request_bearer(
        &harness.app,
        &reader_bearer,
        "GET",
        &format!("{MAC_ADDRESSES}/{mac_b}"),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a row outside the token scope is hidden"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 2. MAC custom fields
// ---------------------------------------------------------------------------

async fn seed_custom_field(
    state: &piping_backend::app::AppState,
    field: &str,
    is_secret: bool,
) -> TestResult {
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'macaddress'",
    )
    .fetch_one(&state.db_pool)
    .await?;
    state
        .services
        .custom_field_definitions
        .create(NewCustomFieldDefinition {
            name: field.to_owned(),
            label: field.to_owned(),
            field_type: CustomFieldType::Text,
            description: String::new(),
            group_name: String::new(),
            required: false,
            enforce_unique: false,
            is_secret,
            default_value: None,
            weight: 100,
            validation_minimum: None,
            validation_maximum: None,
            validation_regex: String::new(),
            validation_schema: None,
            choice_set_id: None,
            related_object_type_id: None,
            related_object_filter: None,
            ui_visible: UiVisible::Always,
            ui_editable: UiEditable::Yes,
            is_cloneable: false,
            search_weight: 1000,
            filter_logic: FilterLogic::Loose,
            object_types: vec![content_type_id],
            applicability: Default::default(),
        })
        .await?;
    Ok(())
}

async fn seed_custom_field_values(
    state: &piping_backend::app::AppState,
    entity: Uuid,
    public_field: &str,
    secret_field: &str,
) -> TestResult {
    let mut set = Map::new();
    set.insert(public_field.to_owned(), json!("pip368-public-value"));
    set.insert(secret_field.to_owned(), json!("pip368-secret-value"));
    let outcome = state
        .services
        .custom_field_values
        .write_for_entity_token("dcim.macaddress", &set, Default::default())
        .await?;
    sqlx::query("UPDATE dcim_macaddress SET custom_field_data = $2 WHERE id = $1")
        .bind(entity)
        .bind(&outcome.custom_field_data)
        .execute(&state.db_pool)
        .await?;
    state
        .services
        .custom_field_values
        .apply_secret_intents(entity, outcome.secret_intents)
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn mac_custom_fields_mask_secrets_without_rewriting_storage() -> TestResult {
    let harness = isolated_app::harness("pip368_mac_cf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let public_field = format!("pip368_public_{suffix}");
    let secret_field = format!("pip368_secret_{suffix}");
    seed_custom_field(&harness.state, &public_field, false).await?;
    seed_custom_field(&harness.state, &secret_field, true).await?;

    let mac = seed_mac(&pool, &unique_mac(), None, &format!("pip368maccf-{suffix}")).await?;
    seed_custom_field_values(&harness.state, mac, &public_field, &secret_field).await?;

    // Stored anchors a read must not rewrite.
    let stored_document: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_macaddress WHERE id = $1")
            .bind(mac)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_document[secret_field.as_str()],
        Value::Null,
        "the row document never stores a managed secret"
    );
    assert_eq!(
        stored_document[public_field.as_str()],
        json!("pip368-public-value")
    );
    let ciphertext_before: String = sqlx::query_scalar(
        "SELECT ss.encrypted_value FROM secrets_store ss \
         JOIN secret_usage_binding b ON b.secret_id = ss.secret_id \
         WHERE b.consumer_type = 'inventory_custom_field' AND b.consumer_id = $1 \
           AND b.field_key = $2",
    )
    .bind(mac)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-maccf").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(reader, &format!("pip368 maccf read {reader}"), &[mac]),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MAC_ADDRESSES}/{mac}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "detail: {detail}");
    assert_keys(&detail, &MAC_KEYS);
    assert_eq!(
        detail["custom_fields"][public_field.as_str()],
        json!("pip368-public-value"),
        "a public custom field is the canonical stored value"
    );
    assert_eq!(
        detail["custom_fields"][secret_field.as_str()],
        json!("****"),
        "a managed secret stays masked without its authority: {detail}"
    );

    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MAC_ADDRESSES}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&page), 1);
    let listed = item(&page, mac);
    assert_eq!(
        listed["custom_fields"][secret_field.as_str()],
        json!("****")
    );
    assert_eq!(
        listed["custom_fields"], detail["custom_fields"],
        "the list and detail project the same masked map"
    );
    assert!(
        !page.to_string().contains("pip368-secret-value"),
        "the page never carries the cleartext secret: {page}"
    );

    // Neither read rewrote the document or re-encrypted the secret.
    let stored_after: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_macaddress WHERE id = $1")
            .bind(mac)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_after, stored_document);
    let ciphertext_after: String = sqlx::query_scalar(
        "SELECT ss.encrypted_value FROM secrets_store ss \
         JOIN secret_usage_binding b ON b.secret_id = ss.secret_id \
         WHERE b.consumer_type = 'inventory_custom_field' AND b.consumer_id = $1 \
           AND b.field_key = $2",
    )
    .bind(mac)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(ciphertext_after, ciphertext_before);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 3. MAC writes
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn mac_writer_authority_assignment_decisions_and_bulk() -> TestResult {
    let harness = isolated_app::harness("pip368_mac_w", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device, device_name) = common::seed_device(&pool, "pip368macw").await?;
    let iface_visible_name = format!("pip368macw-{suffix}-iface-visible");
    let iface_visible = seed_interface(&pool, device, &iface_visible_name, None).await?;
    let iface_hidden = seed_interface(
        &pool,
        device,
        &format!("pip368macw-{suffix}-iface-hidden"),
        None,
    )
    .await?;
    let interface_type = content_type_id(&pool, "dcim", "interface").await?;

    let mac_keep_literal = unique_mac();
    let mac_keep = seed_mac(
        &pool,
        &mac_keep_literal,
        Some((interface_type, iface_hidden)),
        &format!("pip368macw-{suffix}-keep"),
    )
    .await?;
    let mac_switch_literal = unique_mac();
    let mac_switch = seed_mac(
        &pool,
        &mac_switch_literal,
        None,
        &format!("pip368macw-{suffix}-switch"),
    )
    .await?;
    let mac_del = seed_mac(
        &pool,
        &unique_mac(),
        None,
        &format!("pip368macw-{suffix}-del"),
    )
    .await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-macw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 macw create {writer}"),
            &["CREATE"],
            &[],
        ),
    )
    .await?;
    // The readable assignment target, its host row and the connection-target
    // ceiling the host label is rendered under.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 macw refs {writer}"),
            &[iface_visible, device],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(writer, &format!("pip368 macw ct {writer}"), device),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 macw update {writer}"),
            &["UPDATE"],
            &[mac_keep, mac_switch],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 macw delete {writer}"),
            &["DELETE"],
            &[mac_del],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    // Candidate Create claims no standalone Read: the create-only caller holds
    // no Inventory Read at all and still commits an address with no assignment.
    let (create_only, create_only_name) = seed_restricted_user(&pool, "pip368-macw-co").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            create_only,
            &format!("pip368 macw co {create_only}"),
            &["CREATE"],
            &[],
        ),
    )
    .await?;
    let create_only_cookie = login(&harness.app, &create_only_name).await?;
    let unassigned_literal = unique_mac();
    let (status, unassigned) = request(
        &harness.app,
        &create_only_cookie,
        "POST",
        MAC_ADDRESSES,
        Some(json!({
            "mac_address": unassigned_literal,
            "description": format!("pip368macw-{suffix}-no-read"),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a create-only caller needs no Read: {unassigned}"
    );
    assert_keys(&unassigned, &MAC_KEYS);
    assert!(
        unassigned["assigned_object"].is_null(),
        "no assignment was requested: {unassigned}"
    );

    // An unreadable assignment refuses the create and stores nothing.
    let hidden_description = format!("pip368macw-{suffix}-hidden-ref");
    let (status, refusal) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        MAC_ADDRESSES,
        Some(json!({
            "mac_address": unique_mac(),
            "assigned_object": {
                "object_type": "dcim.interface",
                "object_id": iface_hidden.to_string(),
            },
            "description": hidden_description,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable assignment refuses the create: {refusal}"
    );
    assert_eq!(
        mac_count_by_description(&pool, &hidden_description).await?,
        0,
        "the refused create persisted nothing"
    );

    // Authorized create with a readable assignment: stored echo and row.
    let created_description = format!("pip368macw-{suffix}-created");
    let created_literal = unique_mac();
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        MAC_ADDRESSES,
        Some(json!({
            "mac_address": created_literal,
            "assigned_object": {
                "object_type": "dcim.interface",
                "object_id": iface_visible.to_string(),
            },
            "description": created_description,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert_keys(&created, &MAC_KEYS);
    assert_eq!(created["mac_address"], json!(created_literal));
    assert_eq!(
        created["assigned_object"]["object_type"],
        json!("dcim.interface")
    );
    assert_eq!(
        created["assigned_object"]["object_id"],
        json!(iface_visible.to_string())
    );
    assert_eq!(
        created["assigned_object"]["label"],
        json!(format!("{iface_visible_name} @ {device_name}")),
        "the echo renders the readable target with its visible host: {created}"
    );
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let (stored_type, stored_object, stored_description) =
        mac_assignment(&pool, created_id).await?;
    assert_eq!(stored_type, Some(interface_type));
    assert_eq!(stored_object, Some(iface_visible));
    assert_eq!(stored_description, created_description);

    // Update claims its own action only. Restating the stored pair needs no new
    // Read, so the writer without a read grant on that interface still commits.
    let renamed = format!("pip368macw-{suffix}-renamed");
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{MAC_ADDRESSES}/{mac_keep}"),
        Some(json!({
            "mac_address": mac_keep_literal,
            "assigned_object": {
                "object_type": "dcim.interface",
                "object_id": iface_hidden.to_string(),
            },
            "description": renamed,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged reference needs no new Read: {updated}"
    );
    assert_eq!(updated["description"], json!(renamed.as_str()));
    assert!(
        updated["assigned_object"]["label"].is_null(),
        "the echo withholds the unreadable target's label: {updated}"
    );
    let (stored_type, stored_object, stored_description) = mac_assignment(&pool, mac_keep).await?;
    assert_eq!(stored_type, Some(interface_type));
    assert_eq!(stored_object, Some(iface_hidden));
    assert_eq!(stored_description, renamed);

    // A changed reference to an unreadable target is refused and stores nothing.
    let (status, refusal) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{MAC_ADDRESSES}/{mac_switch}"),
        Some(json!({
            "mac_address": mac_switch_literal,
            "assigned_object": {
                "object_type": "dcim.interface",
                "object_id": iface_hidden.to_string(),
            },
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a new unreadable reference is refused: {refusal}"
    );
    let (_, stored_object, _) = mac_assignment(&pool, mac_switch).await?;
    assert!(stored_object.is_none(), "the refused update stored nothing");

    // A changed reference to a readable target commits and echoes its label.
    let (status, switched) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{MAC_ADDRESSES}/{mac_switch}"),
        Some(json!({
            "mac_address": mac_switch_literal,
            "assigned_object": {
                "object_type": "dcim.interface",
                "object_id": iface_visible.to_string(),
            },
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "readable re-point: {switched}");
    assert_eq!(
        switched["assigned_object"]["label"],
        json!(format!("{iface_visible_name} @ {device_name}")),
        "a readable target with its visible host echoes the qualified label: {switched}"
    );
    let (stored_type, stored_object, _) = mac_assignment(&pool, mac_switch).await?;
    assert_eq!(stored_type, Some(interface_type));
    assert_eq!(stored_object, Some(iface_visible));

    // A writer that reads the target and its host row but holds no
    // connection-target ceiling keeps the base label: the qualifier is decided per
    // parent row and withheld, the readable target is not.
    let (no_ct, no_ct_name) = seed_restricted_user(&pool, "pip368-macw-noct").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            no_ct,
            &format!("pip368 macw no-ct update {no_ct}"),
            &["UPDATE"],
            &[mac_switch],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            no_ct,
            &format!("pip368 macw no-ct refs {no_ct}"),
            &[iface_visible, device],
        ),
    )
    .await?;
    let no_ct_cookie = login(&harness.app, &no_ct_name).await?;
    let (status, base_only) = request(
        &harness.app,
        &no_ct_cookie,
        "PUT",
        &format!("{MAC_ADDRESSES}/{mac_switch}"),
        Some(json!({
            "mac_address": mac_switch_literal,
            "assigned_object": {
                "object_type": "dcim.interface",
                "object_id": iface_visible.to_string(),
            },
            "description": format!("pip368macw-{suffix}-base-label"),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the unchanged pair needs no new Read: {base_only}"
    );
    assert_eq!(
        base_only["assigned_object"]["label"],
        json!(iface_visible_name.as_str()),
        "a denied connection-target ceiling withholds only the qualifier: {base_only}"
    );

    // Delete is its own decision. The base route reads the row first and answers
    // 404 when it is absent (`get_by_id` -> `Ok(None) => NotFound`); the current
    // repository preserves that contract, so a repeat delete is 404, not 204.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{MAC_ADDRESSES}/{mac_del}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    assert!(!mac_exists(&pool, mac_del).await?, "the row is removed");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{MAC_ADDRESSES}/{mac_del}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a missing row keeps the base 404 contract"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{MAC_ADDRESSES}/{mac_keep}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");
    assert!(
        mac_exists(&pool, mac_keep).await?,
        "the refused delete kept the row"
    );

    // Mixed bulk: the refused item leaves no partial row while the valid one
    // commits, and the envelope carries both arrays.
    let bulk_ok = format!("pip368macbulk-{suffix}-ok");
    let bulk_denied = format!("pip368macbulk-{suffix}-denied");
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{MAC_ADDRESSES}/bulk"),
        Some(json!({
            "items": [
                {
                    "mac_address": unique_mac(),
                    "assigned_object": {
                        "object_type": "dcim.interface",
                        "object_id": iface_visible.to_string(),
                    },
                    "description": bulk_ok,
                },
                {
                    "mac_address": unique_mac(),
                    "assigned_object": {
                        "object_type": "dcim.interface",
                        "object_id": iface_hidden.to_string(),
                    },
                    "description": bulk_denied,
                },
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(1));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        bulk["errors"][0]["index"],
        json!(2),
        "the refused item keeps its 1-based position: {bulk}"
    );
    assert_eq!(mac_count_by_description(&pool, &bulk_ok).await?, 1);
    assert_eq!(
        mac_count_by_description(&pool, &bulk_denied).await?,
        0,
        "a refused item leaves no partial row"
    );

    // A caller with no Create writes nothing.
    let (_, no_create_name) = seed_restricted_user(&pool, "pip368-macw-nc").await?;
    let no_create_cookie = login(&harness.app, &no_create_name).await?;
    let no_create_description = format!("pip368macw-{suffix}-no-create");
    let (status, _) = request(
        &harness.app,
        &no_create_cookie,
        "POST",
        MAC_ADDRESSES,
        Some(json!({
            "mac_address": unique_mac(),
            "description": no_create_description,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Create grant is refused");
    assert_eq!(
        mac_count_by_description(&pool, &no_create_description).await?,
        0
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 4. Cable reads
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cable_read_scope_bundle_label_counts_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_cable_r", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let bundle_visible_name = format!("pip368cb-{suffix}-visible");
    let bundle_hidden_name = format!("pip368cb-{suffix}-hidden");
    let bundle_visible = seed_cable_bundle(&pool, &bundle_visible_name).await?;
    let bundle_hidden = seed_cable_bundle(&pool, &bundle_hidden_name).await?;

    let label_a = format!("pip368cable-{suffix}-a");
    let label_b = format!("pip368cable-{suffix}-b");
    let label_hidden = format!("pip368cable-{suffix}-hidden");
    let cable_a = seed_cable(&pool, &label_a, Some(bundle_visible)).await?;
    let cable_b = seed_cable(&pool, &label_b, Some(bundle_hidden)).await?;
    let cable_hidden = seed_cable(&pool, &label_hidden, Some(bundle_visible)).await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-cabler").await?;
    // Both cables plus only the one readable bundle.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 cabler rows {reader}"),
            &[cable_a, cable_b, bundle_visible],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CABLES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "page: {page}");
    assert_eq!(total(&page), 2, "only the granted rows count: {page}");
    let mut expected = vec![cable_a.to_string(), cable_b.to_string()];
    expected.sort();
    assert_eq!(sorted_item_ids(&page), expected);
    assert!(
        !item_ids(&page)
            .iter()
            .any(|id| *id == cable_hidden.to_string())
    );

    // The readable bundle renders its name; the hidden one keeps only its id.
    let a = item(&page, cable_a);
    assert_eq!(a["bundle_id"], json!(bundle_visible.to_string()));
    assert_eq!(
        a["bundle_name"],
        json!(bundle_visible_name.as_str()),
        "the readable bundle renders its name: {a}"
    );
    let b = item(&page, cable_b);
    assert_eq!(
        b["bundle_id"],
        json!(bundle_hidden.to_string()),
        "bundle_id is structural and stays: {b}"
    );
    assert!(
        b["bundle_name"].is_null(),
        "an unreadable bundle renders a null name: {b}"
    );
    assert!(
        !page.to_string().contains(&bundle_hidden_name),
        "the page never renders the hidden bundle name: {page}"
    );

    // Search covers the cable columns only.
    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CABLES}?limit=100&search=pip368cable-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&searched), 2, "a hidden row is not searchable");
    let (status, hidden_search) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CABLES}?limit=100&search={label_hidden}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&hidden_search), 0, "{hidden_search}");

    // Structural filters stay inside the visible set; a hidden bundle id is a
    // filter value, not a read of that bundle.
    let (status, filtered_visible) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CABLES}?limit=100&bundle_id={bundle_visible}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&filtered_visible), 1);
    assert_eq!(item_ids(&filtered_visible), vec![cable_a.to_string()]);
    let (status, filtered_hidden) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CABLES}?limit=100&bundle_id={bundle_hidden}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&filtered_hidden),
        1,
        "the bundle filter is structural: {filtered_hidden}"
    );
    assert_eq!(item_ids(&filtered_hidden), vec![cable_b.to_string()]);
    let (status, filtered_hidden_id) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CABLES}?limit=100&ids={cable_hidden}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&filtered_hidden_id),
        0,
        "an id filter cannot reach a hidden row: {filtered_hidden_id}"
    );

    // The empty-page offset keeps the scoped total through the count fallback.
    let (status, offset_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CABLES}?limit=2&offset=2&sort=label&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(offset_page["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        total(&offset_page),
        2,
        "the empty-offset fallback keeps the scoped total: {offset_page}"
    );

    // Detail.
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CABLES}/{cable_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "detail: {detail}");
    assert_keys(&detail, &CABLE_KEYS);
    assert_eq!(detail["label"], json!(label_a.as_str()));
    assert_eq!(detail["bundle_name"], json!(bundle_visible_name.as_str()));
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CABLES}/{cable_hidden}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // No grant is a refusal; a granted-but-empty scope is an empty page.
    let (_, outsider_name) = seed_restricted_user(&pool, "pip368-cabler-out").await?;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{CABLES}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{CABLES}/{cable_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-cabler-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 cabler empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_page) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{CABLES}?limit=10"),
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
        &format!("{CABLES}/{cable_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A personal token narrows the rows it reaches.
    let (_, reader_bearer) = mint_token(
        &harness.app,
        &reader_cookie,
        &format!("pip368 cabler token {suffix}"),
        "read",
        cable_a,
    )
    .await?;
    let (status, scoped) = request_bearer(
        &harness.app,
        &reader_bearer,
        "GET",
        &format!("{CABLES}?limit=100"),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "token page: {scoped}");
    assert_eq!(total(&scoped), 1);
    assert_eq!(item_ids(&scoped), vec![cable_a.to_string()]);
    let (status, _) = request_bearer(
        &harness.app,
        &reader_bearer,
        "GET",
        &format!("{CABLES}/{cable_a}"),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = request_bearer(
        &harness.app,
        &reader_bearer,
        "GET",
        &format!("{CABLES}/{cable_b}"),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a row outside the token scope is hidden"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 5. Cable writes
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cable_writer_authority_bundle_decisions_and_bulk() -> TestResult {
    let harness = isolated_app::harness("pip368_cable_w", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let bundle_visible_name = format!("pip368cbw-{suffix}-visible");
    let bundle_visible = seed_cable_bundle(&pool, &bundle_visible_name).await?;
    let bundle_hidden = seed_cable_bundle(&pool, &format!("pip368cbw-{suffix}-hidden")).await?;

    let cable_free = seed_cable(&pool, &format!("pip368cbw-{suffix}-free"), None).await?;
    let cable_reuse = seed_cable(
        &pool,
        &format!("pip368cbw-{suffix}-reuse"),
        Some(bundle_hidden),
    )
    .await?;
    let cable_switch = seed_cable(&pool, &format!("pip368cbw-{suffix}-switch"), None).await?;
    let cable_del = seed_cable(&pool, &format!("pip368cbw-{suffix}-del"), None).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-cbw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 cbw create {writer}"),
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
            &format!("pip368 cbw bundle {writer}"),
            &[bundle_visible],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 cbw update {writer}"),
            &["UPDATE"],
            &[cable_free, cable_reuse, cable_switch],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 cbw delete {writer}"),
            &["DELETE"],
            &[cable_del],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    // Candidate Create claims no standalone Read: no read grant on the bundle,
    // and a bundleless cable commits.
    let (create_only, create_only_name) = seed_restricted_user(&pool, "pip368-cbw-co").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            create_only,
            &format!("pip368 cbw co {create_only}"),
            &["CREATE"],
            &[],
        ),
    )
    .await?;
    let create_only_cookie = login(&harness.app, &create_only_name).await?;
    let no_bundle_label = format!("pip368cbw-{suffix}-no-read");
    let (status, no_bundle) = request(
        &harness.app,
        &create_only_cookie,
        "POST",
        CABLES,
        Some(json!({"label": no_bundle_label})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a create-only caller needs no Read: {no_bundle}"
    );
    assert_keys(&no_bundle, &CABLE_KEYS);
    assert!(no_bundle["bundle_id"].is_null());
    assert!(no_bundle["bundle_name"].is_null());

    // An unreadable bundle refuses the create and stores nothing.
    let hidden_ref_label = format!("pip368cbw-{suffix}-hidden-ref");
    let (status, refusal) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        CABLES,
        Some(json!({
            "label": hidden_ref_label,
            "bundle_id": bundle_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable bundle refuses the create: {refusal}"
    );
    assert_eq!(cable_count_by_label(&pool, &hidden_ref_label).await?, 0);

    // Authorized create with a readable bundle: stored echo and row.
    let created_label = format!("pip368cbw-{suffix}-created");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        CABLES,
        Some(json!({
            "label": created_label,
            "bundle_id": bundle_visible.to_string(),
            "status": "connected",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert_keys(&created, &CABLE_KEYS);
    assert_eq!(created["label"], json!(created_label.as_str()));
    assert_eq!(
        created["bundle_name"],
        json!(bundle_visible_name.as_str()),
        "the echo renders the current bundle name: {created}"
    );
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    assert_eq!(
        cable_bundle_of(&pool, created_id).await?,
        Some(bundle_visible)
    );

    // Update claims its own action only (no standalone cable Read).
    let free_renamed = format!("pip368cbw-{suffix}-free-renamed");
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{CABLES}/{cable_free}"),
        Some(json!({"label": free_renamed})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update: {updated}");
    assert_eq!(updated["label"], json!(free_renamed.as_str()));
    assert_eq!(cable_label_of(&pool, cable_free).await?, Some(free_renamed));

    // Restating the stored (unreadable) bundle needs no new Read.
    let reuse_renamed = format!("pip368cbw-{suffix}-reuse-renamed");
    let (status, reused) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{CABLES}/{cable_reuse}"),
        Some(json!({
            "label": reuse_renamed,
            "bundle_id": bundle_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged bundle needs no new Read: {reused}"
    );
    assert!(
        reused["bundle_name"].is_null(),
        "the echo withholds the unreadable bundle name: {reused}"
    );
    assert_eq!(
        reused["bundle_id"],
        json!(bundle_hidden.to_string()),
        "the structural id stays"
    );
    assert_eq!(
        cable_bundle_of(&pool, cable_reuse).await?,
        Some(bundle_hidden)
    );

    // A changed reference to an unreadable bundle is refused and stores nothing.
    let (status, refusal) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{CABLES}/{cable_free}"),
        Some(json!({"bundle_id": bundle_hidden.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a new unreadable bundle is refused: {refusal}"
    );
    assert_eq!(
        cable_bundle_of(&pool, cable_free).await?,
        None,
        "the refused update stored nothing"
    );

    // A changed reference to a readable bundle commits and echoes its name.
    let (status, switched) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{CABLES}/{cable_switch}"),
        Some(json!({"bundle_id": bundle_visible.to_string()})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "readable re-point: {switched}");
    assert_eq!(switched["bundle_name"], json!(bundle_visible_name.as_str()));
    assert_eq!(
        cable_bundle_of(&pool, cable_switch).await?,
        Some(bundle_visible)
    );

    // Delete is its own decision; a missing row keeps the idempotent contract.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{CABLES}/{cable_del}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    assert!(!cable_exists(&pool, cable_del).await?, "the row is removed");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{CABLES}/{cable_del}"),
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
        &format!("{CABLES}/{cable_free}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");
    assert!(cable_exists(&pool, cable_free).await?);

    // Mixed bulk: the refused item rolls back alone while the valid one commits.
    let bulk_ok = format!("pip368cablebulk-{suffix}-ok");
    let bulk_denied = format!("pip368cablebulk-{suffix}-denied");
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{CABLES}/bulk"),
        Some(json!({
            "items": [
                {"label": bulk_ok, "bundle_id": bundle_visible.to_string()},
                {"label": bulk_denied, "bundle_id": bundle_hidden.to_string()},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(1));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(1));
    assert!(
        bulk["errors"][0].is_string(),
        "the cable bulk carries item error strings: {bulk}"
    );
    assert_eq!(cable_count_by_label(&pool, &bulk_ok).await?, 1);
    assert_eq!(
        cable_count_by_label(&pool, &bulk_denied).await?,
        0,
        "a refused item leaves no partial row"
    );

    // A caller with no Create writes nothing.
    let (_, no_create_name) = seed_restricted_user(&pool, "pip368-cbw-nc").await?;
    let no_create_cookie = login(&harness.app, &no_create_name).await?;
    let no_create_label = format!("pip368cbw-{suffix}-no-create");
    let (status, _) = request(
        &harness.app,
        &no_create_cookie,
        "POST",
        CABLES,
        Some(json!({"label": no_create_label})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Create grant is refused");
    assert_eq!(cable_count_by_label(&pool, &no_create_label).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 6. Cable update that really waits and then loses its scope
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cable_update_waits_then_loses_its_scope() -> TestResult {
    let harness = isolated_app::harness("pip368_cable_wait", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let label_before_value = format!("pip368cablewait-{suffix}");
    let cable = seed_cable(&pool, &label_before_value, None).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-cw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 cw update {writer}"),
            &["UPDATE"],
            &[cable],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let (waiting_token_id, waiting_bearer) = mint_token(
        &harness.app,
        &writer_cookie,
        &format!("pip368 cw wait token {suffix}"),
        "update",
        cable,
    )
    .await?;
    let label_before = cable_label_of(&pool, cable).await?;

    // The holder takes the hardware graph; the writer's update must wait there.
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let pending_body = json!({
        "label": format!("pip368cablewait-{suffix}-must-not-persist"),
    })
    .to_string();
    let pending = Request::builder()
        .method("PUT")
        .uri(format!("{CABLES}/{cable}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {waiting_bearer}"))
        .body(Body::from(pending_body))
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let app: Router = harness.app.clone();
    let waiting = tokio::spawn(async move { app.oneshot(pending).await });
    tokio::time::timeout(Duration::from_secs(20), async {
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

    // The scope is revoked while the request really waits on the owning lock.
    let narrowed = sqlx::query(
        "DELETE FROM auth_user_api_token_scope WHERE token_id = $1 AND action = 'UPDATE'",
    )
    .bind(waiting_token_id)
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
        "the active token lost Update and is refused: {denial}"
    );
    assert_eq!(
        denial["code"],
        json!("TOKEN_SCOPE_DENIED"),
        "the canonical scope denial, not an auth or validation failure: {denial}"
    );
    let label_after = cable_label_of(&pool, cable).await?;
    assert_eq!(label_after, label_before, "the denied write stored nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 7. Cabling endpoints and trace
// ---------------------------------------------------------------------------

fn trace_uri(kind: &str, id: Uuid) -> String {
    format!("{CABLING_TRACE}?endpoint_kind={kind}&endpoint_id={id}&max_hops=50")
}

fn endpoint_ids(body: &Value) -> Vec<String> {
    let mut ids: Vec<String> = body["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["endpoint"]["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cabling_endpoints_and_trace_follow_the_caller_read_grants() -> TestResult {
    let harness = isolated_app::harness("pip368_cabling_read", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device, _) = common::seed_device(&pool, "pip368cabling").await?;
    let cable_ab = seed_cable(&pool, &format!("pip368cabling-{suffix}-ab"), None).await?;
    let iface_visible_name = format!("pip368cabling-{suffix}-iface-a");
    let iface_hidden_name = format!("pip368cabling-{suffix}-iface-b");
    let iface_visible = seed_interface(&pool, device, &iface_visible_name, Some(cable_ab)).await?;
    let iface_hidden = seed_interface(&pool, device, &iface_hidden_name, Some(cable_ab)).await?;
    let front_hidden_name = format!("pip368cabling-{suffix}-front");
    let front_hidden = seed_front_port(&pool, device, &front_hidden_name).await?;

    // A caller that may read both interfaces: the whole visible cable path.
    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-cabling").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 cabling rows {reader}"),
            &[iface_visible, iface_hidden],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    let endpoints_uri = format!("{CABLING_ENDPOINTS}?device_id={device}");
    let (status, endpoints) =
        request(&harness.app, &reader_cookie, "GET", &endpoints_uri, None).await?;
    assert_eq!(status, StatusCode::OK, "endpoints: {endpoints}");
    let mut expected = vec![iface_visible.to_string(), iface_hidden.to_string()];
    expected.sort();
    assert_eq!(
        endpoint_ids(&endpoints),
        expected,
        "only the granted endpoints of the granted kinds are listed: {endpoints}"
    );
    assert_eq!(
        total(&endpoints),
        2,
        "the total agrees with the visible page: {endpoints}"
    );
    assert!(
        !endpoints.to_string().contains(&front_hidden.to_string()),
        "a kind without a read grant is omitted: {endpoints}"
    );

    let (status, trace) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &trace_uri("interface", iface_visible),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "trace: {trace}");
    assert_eq!(trace["state"], json!("complete"));
    assert_eq!(
        trace["segments"].as_array().map(Vec::len),
        Some(1),
        "one visible cable hop: {trace}"
    );
    assert_eq!(
        trace["segments"][0]["to"]["id"],
        json!(iface_hidden.to_string()),
        "the visible peer is rendered: {trace}"
    );

    // A caller that may read only the first interface: the list drops both the
    // hidden interface and the never-granted front port kind, and the trace of a
    // visible endpoint reveals nothing about the hidden peer.
    let (partial, partial_name) = seed_restricted_user(&pool, "pip368-cabling-p").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            partial,
            &format!("pip368 cabling partial {partial}"),
            &[iface_visible],
        ),
    )
    .await?;
    let partial_cookie = login(&harness.app, &partial_name).await?;

    let (status, partial_endpoints) =
        request(&harness.app, &partial_cookie, "GET", &endpoints_uri, None).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "partial endpoints: {partial_endpoints}"
    );
    assert_eq!(
        endpoint_ids(&partial_endpoints),
        vec![iface_visible.to_string()],
        "a hidden endpoint of a granted kind is omitted: {partial_endpoints}"
    );
    assert_eq!(total(&partial_endpoints), 1);

    let (status, blind_trace) = request(
        &harness.app,
        &partial_cookie,
        "GET",
        &trace_uri("interface", iface_visible),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "blind trace: {blind_trace}");
    assert_eq!(
        blind_trace["state"],
        json!("incomplete"),
        "the cable has no readable peer: {blind_trace}"
    );
    assert_eq!(
        blind_trace["segments"].as_array().map(Vec::len),
        Some(0),
        "no hidden peer segment is rendered: {blind_trace}"
    );
    assert_eq!(
        blind_trace["issues"][0]["code"],
        json!("open-end"),
        "the path ends at the visible endpoint: {blind_trace}"
    );
    assert_eq!(
        blind_trace["issues"][0]["endpoint"]["id"],
        json!(iface_visible.to_string())
    );
    assert!(
        !blind_trace.to_string().contains(&iface_hidden.to_string()),
        "the hidden peer id is never revealed: {blind_trace}"
    );
    assert!(
        !blind_trace.to_string().contains(&iface_hidden_name),
        "the hidden peer label is never revealed: {blind_trace}"
    );
    assert!(
        !blind_trace.to_string().contains(&front_hidden_name),
        "an unrelated hidden endpoint kind stays out: {blind_trace}"
    );
    assert_eq!(
        blind_trace["start"]["label"],
        json!(iface_visible_name.as_str()),
        "the visible endpoint label is rendered: {blind_trace}"
    );

    // A hidden start endpoint is indistinguishable from a missing one.
    let (status, _) = request(
        &harness.app,
        &partial_cookie,
        "GET",
        &trace_uri("interface", iface_hidden),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // No read grant at all is a refusal for both surfaces.
    let (_, outsider_name) = seed_restricted_user(&pool, "pip368-cabling-out").await?;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(&harness.app, &outsider_cookie, "GET", &endpoints_uri, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &trace_uri("interface", iface_visible),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 8. Cabling reference labels
// ---------------------------------------------------------------------------

/// One readable endpoint whose Device, Site, Rack, Location and Cable are all
/// denied: the endpoint stays listed with every structural id and the derived
/// link state, and no denied reference contributes a name, status or colour to
/// the page, the free-text search or the trace. Granting those classes (and the
/// Device connection-target leg) fills the same values back in.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cabling_reference_labels_follow_the_callers_grants() -> TestResult {
    let harness = isolated_app::harness("pip368_cabling_refs", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, device_a_name) = common::seed_device(&pool, "pip368cabling-refs-a").await?;
    let (device_b, _) = common::seed_device(&pool, "pip368cabling-refs-b").await?;
    let (site_id, site_name): (Uuid, String) = sqlx::query_as(
        "SELECT s.id, s.name FROM dcim_site s JOIN dcim_device d ON d.site_id = s.id WHERE d.id = $1",
    )
    .bind(device_a)
    .fetch_one(&pool)
    .await?;

    let rack = Uuid::now_v7();
    let rack_name = format!("pip368cabling-refs-{suffix}-rack");
    sqlx::query(
        "INSERT INTO dcim_rack (id, custom_field_data, name, status, serial, width, u_height, \
         desc_units, comments, site_id, description, starting_unit) \
         VALUES ($1,'{}'::jsonb,$2,'active','',19,42,false,'',$3,'',1)",
    )
    .bind(rack)
    .bind(&rack_name)
    .bind(site_id)
    .execute(&pool)
    .await?;

    let location = Uuid::now_v7();
    let location_name = format!("pip368cabling-refs-{suffix}-loc");
    sqlx::query(
        "INSERT INTO dcim_location (id, custom_field_data, name, slug, description, lft, rght, \
         tree_id, level, site_id, status, facility, comments) \
         VALUES ($1,'{}'::jsonb,$2,$2,'',0,0,0,0,$3,'active','','')",
    )
    .bind(location)
    .bind(&location_name)
    .bind(site_id)
    .execute(&pool)
    .await?;

    let cable = seed_cable(&pool, &format!("pip368cabling-refs-{suffix}-ab"), None).await?;
    sqlx::query("UPDATE dcim_cable SET color = 'ff0000' WHERE id = $1")
        .bind(cable)
        .execute(&pool)
        .await?;
    let cable_label: String = sqlx::query_scalar("SELECT label FROM dcim_cable WHERE id = $1")
        .bind(cable)
        .fetch_one(&pool)
        .await?;

    let iface_a_name = format!("pip368cabling-refs-{suffix}-iface-a");
    let iface_b_name = format!("pip368cabling-refs-{suffix}-iface-b");
    let iface_a = seed_interface(&pool, device_a, &iface_a_name, Some(cable)).await?;
    let iface_b = seed_interface(&pool, device_b, &iface_b_name, Some(cable)).await?;
    // The component's denormalized site/rack/location columns are the endpoint's
    // structural topology. Nothing in the native write path maintains them, so
    // the fixture stores them exactly as an inventory pull does.
    sqlx::query(
        "UPDATE dcim_interface SET _site_id = $2, _rack_id = $3, _location_id = $4 WHERE id = $1",
    )
    .bind(iface_a)
    .bind(site_id)
    .bind(rack)
    .bind(location)
    .execute(&pool)
    .await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-cabling-refs").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 cabling refs endpoint {reader}"),
            &[iface_a],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    // The endpoint is readable; every class it references is not, so the row keeps
    // its identity and loses all descriptive reference values.
    let endpoints_uri = format!("{CABLING_ENDPOINTS}?device_id={device_a}");
    let (status, endpoints) =
        request(&harness.app, &reader_cookie, "GET", &endpoints_uri, None).await?;
    assert_eq!(status, StatusCode::OK, "denied references: {endpoints}");
    assert_eq!(
        endpoint_ids(&endpoints),
        vec![iface_a.to_string()],
        "the readable endpoint is listed regardless of its denials: {endpoints}"
    );
    assert_eq!(total(&endpoints), 1);
    let listed = &endpoints["items"][0];
    assert_eq!(listed["endpoint"]["id"], json!(iface_a.to_string()));
    assert_eq!(listed["endpoint"]["label"], json!(iface_a_name.as_str()));
    assert_eq!(listed["parent"]["id"], json!(device_a.to_string()));
    assert_eq!(listed["location"]["site"]["id"], json!(site_id.to_string()));
    assert_eq!(listed["location"]["rack"]["id"], json!(rack.to_string()));
    assert_eq!(
        listed["location"]["location"]["id"],
        json!(location.to_string())
    );
    assert_eq!(listed["cable"]["id"], json!(cable.to_string()));
    assert_eq!(
        listed["link_state"],
        json!("cabled"),
        "the link state stays structural: {endpoints}"
    );
    for (field, value) in [
        ("parent.label", &listed["parent"]["label"]),
        ("location.site.label", &listed["location"]["site"]["label"]),
        ("location.rack.label", &listed["location"]["rack"]["label"]),
        (
            "location.location.label",
            &listed["location"]["location"]["label"],
        ),
        ("cable.label", &listed["cable"]["label"]),
        ("cable.status", &listed["cable"]["status"]),
        ("cable.color", &listed["cable"]["color"]),
    ] {
        assert_eq!(
            value,
            &Value::Null,
            "a denied reference renders no {field}: {endpoints}"
        );
    }

    // A denied reference name matches no row; the endpoint's own label still does.
    let hidden_search_uri = format!("{CABLING_ENDPOINTS}?query={device_a_name}");
    let (status, hidden_search) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &hidden_search_uri,
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "hidden search: {hidden_search}");
    assert!(
        endpoint_ids(&hidden_search).is_empty(),
        "the denied Device name is not searchable: {hidden_search}"
    );
    assert_eq!(total(&hidden_search), 0);

    let own_search_uri = format!("{CABLING_ENDPOINTS}?query={iface_a_name}");
    let (status, own_search) =
        request(&harness.app, &reader_cookie, "GET", &own_search_uri, None).await?;
    assert_eq!(status, StatusCode::OK, "own search: {own_search}");
    assert_eq!(
        endpoint_ids(&own_search),
        vec![iface_a.to_string()],
        "the endpoint's own label still matches: {own_search}"
    );

    let (status, trace) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &trace_uri("interface", iface_a),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "denied reference trace: {trace}");
    assert_eq!(trace["start"]["id"], json!(iface_a.to_string()));
    assert_eq!(trace["start"]["label"], json!(iface_a_name.as_str()));
    let segments = trace["segments"].as_array().cloned().unwrap_or_default();
    assert!(
        segments
            .iter()
            .all(|segment| segment["to"]["id"] != json!(iface_b.to_string())),
        "the hidden peer is never a segment target: {trace}"
    );
    for segment in &segments {
        if segment["cable"].is_object() {
            assert_eq!(segment["cable"]["id"], json!(cable.to_string()));
            for value in [
                &segment["cable"]["label"],
                &segment["cable"]["status"],
                &segment["cable"]["color"],
            ] {
                assert_eq!(
                    value,
                    &Value::Null,
                    "a denied cable contributes no descriptive value: {trace}"
                );
            }
        }
    }
    let cable_links: Vec<&Value> = trace["related_links"]
        .as_array()
        .map(|links| {
            links
                .iter()
                .filter(|link| link["entity"] == json!("Cables"))
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(
        cable_links.len(),
        1,
        "the endpoint keeps its structural cable link: {trace}"
    );
    assert_eq!(cable_links[0]["id"], json!(cable.to_string()));
    assert_eq!(cable_links[0]["label"], Value::Null);
    for hidden_name in [
        device_a_name.as_str(),
        site_name.as_str(),
        rack_name.as_str(),
        location_name.as_str(),
        cable_label.as_str(),
    ] {
        assert!(
            !trace.to_string().contains(hidden_name),
            "a denied reference name {hidden_name} never reaches the trace: {trace}"
        );
    }

    // Granting the referenced classes — and the Device connection-target leg —
    // fills the same endpoint's names back in.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 cabling refs referenced {reader}"),
            &[
                iface_a, iface_b, device_a, device_b, site_id, rack, location, cable,
            ],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(
            reader,
            &format!("pip368 cabling refs target a {reader}"),
            device_a,
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(
            reader,
            &format!("pip368 cabling refs target b {reader}"),
            device_b,
        ),
    )
    .await?;

    let (status, granted_endpoints) =
        request(&harness.app, &reader_cookie, "GET", &endpoints_uri, None).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "granted references: {granted_endpoints}"
    );
    assert_eq!(
        endpoint_ids(&granted_endpoints),
        vec![iface_a.to_string()],
        "the same endpoint is still the only one on its device: {granted_endpoints}"
    );
    let granted = &granted_endpoints["items"][0];
    assert_eq!(
        granted["endpoint"]["label"],
        json!(iface_a_name.as_str()),
        "the endpoint label is unchanged: {granted_endpoints}"
    );
    assert_eq!(granted["parent"]["label"], json!(device_a_name.as_str()));
    assert_eq!(
        granted["location"]["site"]["label"],
        json!(site_name.as_str())
    );
    assert_eq!(
        granted["location"]["rack"]["label"],
        json!(rack_name.as_str())
    );
    assert_eq!(
        granted["location"]["location"]["label"],
        json!(location_name.as_str())
    );
    assert_eq!(granted["cable"]["label"], json!(cable_label.as_str()));
    assert_eq!(granted["cable"]["status"], json!("connected"));
    assert_eq!(granted["cable"]["color"], json!("ff0000"));

    let (status, granted_trace) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &trace_uri("interface", iface_a),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "granted trace: {granted_trace}");
    assert_eq!(granted_trace["state"], json!("complete"));
    assert_eq!(
        granted_trace["segments"].as_array().map(Vec::len),
        Some(1),
        "the readable peer completes one cable hop: {granted_trace}"
    );
    assert_eq!(
        granted_trace["segments"][0]["to"]["id"],
        json!(iface_b.to_string())
    );
    assert_eq!(
        granted_trace["segments"][0]["cable"]["id"],
        json!(cable.to_string())
    );
    assert_eq!(
        granted_trace["segments"][0]["cable"]["label"],
        json!(cable_label.as_str())
    );
    assert_eq!(
        granted_trace["segments"][0]["cable"]["status"],
        json!("connected")
    );
    assert_eq!(
        granted_trace["segments"][0]["cable"]["color"],
        json!("ff0000")
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
