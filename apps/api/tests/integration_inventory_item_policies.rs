//! PIP-368: inventory items (`dcim.inventoryitem`) and inventory item roles
//! (`dcim.inventoryitemrole`) are read through the caller's typed Inventory row
//! predicate and written through the transaction-bound mutation port.
//!
//! Both classes are registered coarse public types: their closed projection is
//! the `object_type` discriminator plus the row identity, so no tenant/site/role
//! facet is invented. The item response renders one reference (`component`),
//! resolved by the canonical visible association resolver: a hidden or missing
//! target keeps the stored `object_type`/`object_id` and loses only its label. A
//! role's `owner_name` is the stored admin-owned `users_owner` name of the
//! readable row, not a second per-label policy decision.
//!
//! Writers take the canonical `MutationAccess` decision on the writer's own
//! connection: candidate Create before the insert, locked Update/Delete, only
//! newly attached reference Reads, and a stored echo read back on the
//! transaction. The structural `device_id` reference needs its Device Inventory
//! Read only — the response renders no Device label — while the echoed component
//! label additionally carries that host's connection-target ceiling and keeps the
//! stored `object_type`/`object_id` when the label is masked. Bulk create keeps
//! one transaction with one savepoint per item and the existing partial-success
//! contract.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::custom_fields::domain::{
    CustomFieldType, FilterLogic, NewCustomFieldDefinition, UiEditable, UiVisible,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const ITEMS: &str = "/api/v1/inventory/inventory-items";
const ROLES: &str = "/api/v1/inventory/inventory-item-roles";
const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// The exact single-object payload of an inventory item.
const INVENTORY_ITEM_KEYS: [&str; 15] = [
    "asset_tag",
    "component",
    "custom_fields",
    "description",
    "device_id",
    "discovered",
    "id",
    "label",
    "manufacturer_id",
    "name",
    "parent_id",
    "part_id",
    "role_id",
    "serial",
    "status",
];

/// The exact single-object payload of an inventory item role.
const INVENTORY_ITEM_ROLE_KEYS: [&str; 8] = [
    "color",
    "custom_fields",
    "description",
    "id",
    "name",
    "owner_id",
    "owner_name",
    "slug",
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

/// A real `users_owner` row: the admin-owned target of an inventory item role's
/// `owner_id`.
async fn seed_owner(pool: &PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-owner-{}", unique_suffix());
    sqlx::query("INSERT INTO users_owner (id, name, description) VALUES ($1, $2, '')")
        .bind(id)
        .bind(&name)
        .execute(pool)
        .await?;
    Ok((id, name))
}

async fn seed_inventory_item_role(
    pool: &PgPool,
    name: &str,
    owner_id: Option<Uuid>,
    document: &Value,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_inventoryitemrole (id, custom_field_data, name, slug, color, \
         description, owner_id, comments) VALUES ($1, $2::jsonb, $3, $3, '9e9e9e', '', $4, '')",
    )
    .bind(id)
    .bind(document.to_string())
    .bind(name)
    .bind(owner_id)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_manufacturer(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-mfr-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_manufacturer (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '')",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_interface(
    pool: &PgPool,
    device: Uuid,
    name: &str,
    document: &Value,
) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_interface (id, custom_field_data, name, label, description, \
         mark_connected, enabled, _name, type, mgmt_only, device_id) \
         VALUES ($1, $2::jsonb, $3, '', '', false, true, $3, 'virtual', false, $4)",
    )
    .bind(id)
    .bind(document.to_string())
    .bind(name)
    .bind(device)
    .execute(pool)
    .await?;
    Ok((id, name.to_string()))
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

/// A real `dcim_inventoryitem` row with the stored document the import path may
/// have left behind.
async fn seed_inventory_item(
    pool: &PgPool,
    device: Uuid,
    name: &str,
    parent_id: Option<Uuid>,
    role_id: Option<Uuid>,
    manufacturer_id: Option<Uuid>,
    component: Option<(Uuid, Uuid)>,
    document: &Value,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let (component_type_id, component_id) = match component {
        Some((type_id, object_id)) => (Some(type_id), Some(object_id)),
        None => (None, None),
    };
    sqlx::query(
        "INSERT INTO dcim_inventoryitem (id, custom_field_data, device_id, parent_id, role_id, \
         manufacturer_id, name, label, part_id, serial, asset_tag, discovered, description, \
         status, component_type_id, component_id, lft, rght, tree_id, level) \
         VALUES ($1, $2::jsonb, $3, $4, $5, $6, $7, '', '', '', NULL, false, '', 'active', \
         $8, $9, 0, 0, 0, 0)",
    )
    .bind(id)
    .bind(document.to_string())
    .bind(device)
    .bind(parent_id)
    .bind(role_id)
    .bind(manufacturer_id)
    .bind(name)
    .bind(component_type_id)
    .bind(component_id)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn item_count_named(pool: &PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM dcim_inventoryitem WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

async fn item_name(pool: &PgPool, id: Uuid) -> TestResult<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT name FROM dcim_inventoryitem WHERE id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?,
    )
}

async fn stored_component(pool: &PgPool, id: Uuid) -> TestResult<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("SELECT component_id FROM dcim_inventoryitem WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn inventory_item_read_scope_component_labels_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_item_r", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, _) = common::seed_device(&pool, &format!("p368ir-{suffix}-a")).await?;
    let (device_b, _) = common::seed_device(&pool, &format!("p368ir-{suffix}-b")).await?;
    let interface_type = content_type_id(&pool, "dcim", "interface").await?;
    let (iface_a, iface_a_name) =
        seed_interface(&pool, device_a, &format!("p368ir-{suffix}-ia"), &json!({})).await?;
    let (iface_b, _) =
        seed_interface(&pool, device_b, &format!("p368ir-{suffix}-ib"), &json!({})).await?;

    let item_a = seed_inventory_item(
        &pool,
        device_a,
        &format!("p368ir-{suffix}-a"),
        None,
        None,
        None,
        Some((interface_type, iface_a)),
        &json!({}),
    )
    .await?;
    let item_b = seed_inventory_item(
        &pool,
        device_b,
        &format!("p368ir-{suffix}-b"),
        None,
        None,
        None,
        Some((interface_type, iface_b)),
        &json!({}),
    )
    .await?;
    let item_plain = seed_inventory_item(
        &pool,
        device_a,
        &format!("p368ir-{suffix}-plain"),
        None,
        None,
        None,
        None,
        &json!({}),
    )
    .await?;
    let item_hidden = seed_inventory_item(
        &pool,
        device_a,
        &format!("p368ir-{suffix}-hidden"),
        None,
        None,
        None,
        None,
        &json!({}),
    )
    .await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "p368-ir").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("p368 ir rows {reader}"),
            &[item_a, item_b, item_plain, iface_a],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    // Scoped page and total.
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ITEMS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&page), 3, "only the granted rows count: {page}");
    let mut ids = item_ids(&page);
    ids.sort();
    let mut expected = vec![
        item_a.to_string(),
        item_b.to_string(),
        item_plain.to_string(),
    ];
    expected.sort();
    assert_eq!(ids, expected, "a row outside the predicate is absent");
    assert!(
        item_ids(&page)
            .iter()
            .all(|id| *id != item_hidden.to_string()),
        "the hidden row is absent from the page"
    );

    // The component identity survives; only an unreadable target loses its label.
    let a = item(&page, item_a);
    assert_eq!(a["component"]["object_type"], json!("dcim.interface"));
    assert_eq!(a["component"]["object_id"], json!(iface_a.to_string()));
    assert_eq!(a["component"]["label"], json!(iface_a_name.as_str()));
    let b = item(&page, item_b);
    assert_eq!(
        b["component"]["object_type"],
        json!("dcim.interface"),
        "a hidden target keeps its stored token: {b}"
    );
    assert_eq!(b["component"]["object_id"], json!(iface_b.to_string()));
    assert!(
        b["component"]["label"].is_null(),
        "an unreadable component target withholds its label: {b}"
    );
    assert!(item(&page, item_plain)["component"].is_null());

    // Search and filters operate inside the visible set only.
    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ITEMS}?limit=100&search=p368ir-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&searched), 3, "a hidden row is not searchable");
    let (status, filtered) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ITEMS}?limit=100&device_id={device_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&filtered), 2, "the hidden sibling is not counted");
    let (status, offset_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ITEMS}?limit=2&offset=2"),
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

    // Detail: exact payload shape for an allowed row; a hidden row is missing.
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ITEMS}/{item_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response_keys(&detail),
        INVENTORY_ITEM_KEYS.map(str::to_string).to_vec()
    );
    assert_eq!(detail["component"]["label"], json!(iface_a_name.as_str()));
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ITEMS}/{item_hidden}"),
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
    let (outsider, outsider_name) = seed_restricted_user(&pool, "p368-ir-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{ITEMS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{ITEMS}/{item_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_name) = seed_restricted_user(&pool, "p368-ir-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(empty, &format!("p368 ir empty {empty}"), &[Uuid::now_v7()]),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_page) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{ITEMS}?limit=10"),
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
        &format!("{ITEMS}/{item_a}"),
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
            "name": format!("p368 ir token {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{item_b}")},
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
        &format!("{ITEMS}?limit=100"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let scoped: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(total(&scoped), 1, "the token ceiling selects one row");
    assert_eq!(item_ids(&scoped), vec![item_b.to_string()]);
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{ITEMS}/{item_a}"),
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
async fn inventory_item_role_read_scope_follows_owner_label() -> TestResult {
    let harness = isolated_app::harness("pip368_item_roles", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (owner_a, owner_a_name) = seed_owner(&pool, &format!("p368role-{suffix}-a")).await?;
    let (owner_b, owner_b_name) = seed_owner(&pool, &format!("p368role-{suffix}-b")).await?;
    let document = json!({"pip368_imported": "keep-me"});
    let role_a = seed_inventory_item_role(
        &pool,
        &format!("p368role-{suffix}-a"),
        Some(owner_a),
        &document,
    )
    .await?;
    let role_b = seed_inventory_item_role(
        &pool,
        &format!("p368role-{suffix}-b"),
        Some(owner_b),
        &json!({}),
    )
    .await?;
    let role_none =
        seed_inventory_item_role(&pool, &format!("p368role-{suffix}-n"), None, &json!({})).await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "p368-role").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("p368 role rows {reader}"),
            &[role_a, role_none],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ROLES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&page), 2, "only the granted roles count: {page}");
    let mut ids = item_ids(&page);
    ids.sort();
    let mut expected = vec![role_a.to_string(), role_none.to_string()];
    expected.sort();
    assert_eq!(ids, expected, "a role outside the predicate is absent");

    // The owner label is the stored users_owner name of the readable role row and
    // is not a second per-label policy decision.
    let a = item(&page, role_a);
    assert_eq!(a["owner_id"], json!(owner_a.to_string()));
    assert_eq!(
        a["owner_name"],
        json!(owner_a_name.as_str()),
        "the label comes from users_owner: {a}"
    );
    let none = item(&page, role_none);
    assert!(none["owner_id"].is_null());
    assert!(none["owner_name"].is_null());

    // Search and the owner filter run inside the visible set.
    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ROLES}?limit=100&search=p368role-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&searched), 2, "a hidden role is not searchable");
    let (status, filtered) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ROLES}?limit=100&owner_id={owner_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&filtered), 1);
    assert_eq!(item_ids(&filtered), vec![role_a.to_string()]);

    // Detail: exact payload shape, the same owner label, and the stored document
    // unchanged.
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ROLES}/{role_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response_keys(&detail),
        INVENTORY_ITEM_ROLE_KEYS.map(str::to_string).to_vec()
    );
    assert_eq!(detail["owner_id"], json!(owner_a.to_string()));
    assert_eq!(detail["owner_name"], json!(owner_a_name.as_str()));
    // The response carries the definition-driven masked projection; an imported
    // key with no definition is not rendered, and the stored document is kept.
    assert!(
        detail["custom_fields"].get("pip368_imported").is_none(),
        "an undefined stored key is not projected: {detail}"
    );
    let stored_document: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_inventoryitemrole WHERE id = $1")
            .bind(role_a)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_document, document,
        "the stored document is untouched by a read"
    );
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ROLES}/{role_b}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The admin's own read renders the other readable row's real owner.
    let (status, admin_detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{ROLES}/{role_b}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(admin_detail["owner_name"], json!(owner_b_name.as_str()));

    // No grant is a refusal; a granted-but-empty scope is an empty page.
    let (outsider, outsider_name) = seed_restricted_user(&pool, "p368-role-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{ROLES}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{ROLES}/{role_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (empty, empty_name) = seed_restricted_user(&pool, "p368-role-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("p368 role empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_page) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{ROLES}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&empty_page), 0);
    assert_eq!(item_ids(&empty_page), Vec::<String>::new());

    // A personal token narrows the same rows.
    let (status, token_body) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("p368 role token {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{role_a}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{ROLES}?limit=100"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let scoped: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(total(&scoped), 1);
    assert_eq!(item_ids(&scoped), vec![role_a.to_string()]);
    assert_eq!(
        item(&scoped, role_a)["owner_name"],
        json!(owner_a_name.as_str())
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn inventory_item_writer_authority_references_echo_and_bulk() -> TestResult {
    let harness = isolated_app::harness("pip368_item_w", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, device_a_name) =
        common::seed_device(&pool, &format!("p368iw-{suffix}-a")).await?;
    let (device_b, device_b_name) =
        common::seed_device(&pool, &format!("p368iw-{suffix}-b")).await?;
    // A Device the writer may not read at all: its reference decision is refused.
    let (device_c, _) = common::seed_device(&pool, &format!("p368iw-{suffix}-c")).await?;
    let interface_type = content_type_id(&pool, "dcim", "interface").await?;
    let (iface_a, iface_a_name) =
        seed_interface(&pool, device_a, &format!("p368iw-{suffix}-ia"), &json!({})).await?;
    let (iface_b, iface_b_name) =
        seed_interface(&pool, device_b, &format!("p368iw-{suffix}-ib"), &json!({})).await?;
    // Readable, but on another Device: the business component check refuses it.
    let (iface_b2, iface_b2_name) =
        seed_interface(&pool, device_b, &format!("p368iw-{suffix}-ib2"), &json!({})).await?;
    let role =
        seed_inventory_item_role(&pool, &format!("p368iw-{suffix}-role"), None, &json!({})).await?;
    let manufacturer = seed_manufacturer(&pool, &format!("p368iw-{suffix}")).await?;
    let parent = seed_inventory_item(
        &pool,
        device_a,
        &format!("p368iw-{suffix}-parent"),
        None,
        None,
        None,
        None,
        &json!({}),
    )
    .await?;
    let protected = seed_inventory_item(
        &pool,
        device_a,
        &format!("p368iw-{suffix}-protected"),
        None,
        None,
        None,
        None,
        &json!({}),
    )
    .await?;

    // Create/Update/Delete on every Inventory row; the reference Reads are
    // separate decisions. The structural Device reference needs the Device's
    // closed Inventory Read only, while a rendered component label of a component
    // mounted on Device B additionally needs that host as a connection target —
    // which this writer does not have.
    let (writer, writer_name) = seed_restricted_user(&pool, "p368-iw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("p368 iw mutations {writer}"),
            &["CREATE", "UPDATE", "DELETE"],
            &[],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("p368 iw refs {writer}"),
            &[
                device_a,
                device_b,
                role,
                manufacturer,
                parent,
                protected,
                iface_a,
                iface_b2,
            ],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(writer, &format!("p368 iw ct {writer}"), device_a),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    // A create decides the candidate Create and every attached reference; it
    // needs no standalone item Read, since the identity is minted here.
    let created_name = format!("p368iw-{suffix}-created");
    let created_label = format!("p368iw-{suffix}-label");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        ITEMS,
        Some(json!({
            "device_id": device_a.to_string(),
            "parent_id": parent.to_string(),
            "role_id": role.to_string(),
            "manufacturer_id": manufacturer.to_string(),
            "name": created_name,
            "label": created_label,
            "part_id": "PN-1",
            "serial": "SN-1",
            "status": "active",
            "component": {"object_type": "dcim.interface", "object_id": iface_a.to_string()},
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "create: {created}");
    assert_eq!(
        response_keys(&created),
        INVENTORY_ITEM_KEYS.map(str::to_string).to_vec()
    );
    assert_eq!(created["device_id"], json!(device_a.to_string()));
    assert_eq!(created["parent_id"], json!(parent.to_string()));
    assert_eq!(created["role_id"], json!(role.to_string()));
    assert_eq!(created["manufacturer_id"], json!(manufacturer.to_string()));
    assert_eq!(created["component"]["object_type"], json!("dcim.interface"));
    assert_eq!(
        created["component"]["object_id"],
        json!(iface_a.to_string())
    );
    // The writer holds Device A's Inventory Read and connection-target ceiling,
    // so the canonical echo is the qualified label.
    let qualified_component_label = json!(format!("{iface_a_name} @ {device_a_name}"));
    assert_eq!(created["component"]["label"], qualified_component_label);
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    // The read path and the writer echo agree for the same source.
    let (status, created_detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{ITEMS}/{created_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "created detail: {created_detail}");
    assert_eq!(
        created_detail["component"]["label"], qualified_component_label,
        "GET and echo agree on the qualified label: {created_detail}"
    );
    assert_eq!(item_count_named(&pool, &created_name).await?, 1);

    // A structural Device reference needs only its closed Inventory Read: the
    // response renders `device_id` and no Device label, so no connection-target
    // grant is required and the create persists.
    let ctfree_name = format!("p368iw-{suffix}-ctfree");
    let (status, ctfree) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        ITEMS,
        Some(json!({"device_id": device_b.to_string(), "name": ctfree_name})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a Device Inventory Read is the whole reference decision: {ctfree}"
    );
    assert!(ctfree["component"].is_null());
    assert_eq!(ctfree["device_id"], json!(device_b.to_string()));
    let ctfree_id = Uuid::parse_str(ctfree["id"].as_str().ok_or("ct-free item id")?)?;
    assert_eq!(item_count_named(&pool, &ctfree_name).await?, 1);
    // The same caller updates it: the payload cannot move the Device, so the
    // mutation needs no new Device decision and no connection-target grant.
    let ctfree_renamed = format!("p368iw-{suffix}-ctfree-renamed");
    let (status, ctfree_updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{ITEMS}/{ctfree_id}"),
        Some(json!({"name": ctfree_renamed})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "update on the same Device: {ctfree_updated}"
    );
    assert_eq!(ctfree_updated["name"], json!(ctfree_renamed.as_str()));
    assert_eq!(
        item_name(&pool, ctfree_id).await?,
        Some(ctfree_renamed.clone())
    );

    // A readable component on a Device the caller may read but not as a
    // connection target: the mutation is authorized (object Create and the
    // component Inventory Read) and persists. The hidden host withholds only the
    // qualifier, so the rendered label is the component's own base label — the
    // same value the canonical resolver renders for that caller.
    let host_label_name = format!("p368iw-{suffix}-hostlabel");
    let (status, host_label) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        ITEMS,
        Some(json!({
            "device_id": device_b.to_string(),
            "name": host_label_name,
            "component": {"object_type": "dcim.interface", "object_id": iface_b2.to_string()},
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the write is authorized and only the qualifier is withheld: {host_label}"
    );
    assert_eq!(
        host_label["component"]["object_type"],
        json!("dcim.interface"),
        "the stored token survives an unreadable host: {host_label}"
    );
    assert_eq!(
        host_label["component"]["object_id"],
        json!(iface_b2.to_string())
    );
    assert_eq!(
        host_label["component"]["label"],
        json!(iface_b2_name.as_str()),
        "a host the caller cannot read as a connection target withholds the qualifier, not the \
         readable target: {host_label}"
    );
    let host_label_id = Uuid::parse_str(host_label["id"].as_str().ok_or("host label item id")?)?;
    assert_eq!(item_count_named(&pool, &host_label_name).await?, 1);
    assert_eq!(
        stored_component(&pool, host_label_id).await?,
        Some(iface_b2),
        "the authorized write persisted the component"
    );

    // Label consistency: a list row, a detail row and the mutation echo render the
    // same value the canonical resolver renders.
    let hidden_item = seed_inventory_item(
        &pool,
        device_b,
        &format!("p368iw-{suffix}-hidden-component"),
        None,
        None,
        None,
        Some((interface_type, iface_b)),
        &json!({}),
    )
    .await?;

    // Host inventory-readable, no connection-target grant: the base label only.
    let (masked_reader, masked_reader_name) = seed_restricted_user(&pool, "p368-iw-masked").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            masked_reader,
            &format!("p368 iw masked rows {masked_reader}"),
            &[host_label_id, hidden_item, iface_b2, device_b],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            masked_reader,
            &format!("p368 iw masked update {masked_reader}"),
            &["UPDATE"],
            &[host_label_id, hidden_item],
        ),
    )
    .await?;
    let masked_reader_cookie = login(&harness.app, &masked_reader_name).await?;

    let base_label = json!(iface_b2_name.as_str());
    let (status, masked_page) = request(
        &harness.app,
        &masked_reader_cookie,
        "GET",
        &format!("{ITEMS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        item(&masked_page, host_label_id)["component"]["label"],
        base_label,
        "a denied host connection-target read withholds the qualifier in the list: {masked_page}"
    );
    let (status, masked_detail) = request(
        &harness.app,
        &masked_reader_cookie,
        "GET",
        &format!("{ITEMS}/{host_label_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(masked_detail["component"]["label"], base_label);
    let (status, masked_echo) = request(
        &harness.app,
        &masked_reader_cookie,
        "PUT",
        &format!("{ITEMS}/{host_label_id}"),
        Some(json!({"label": format!("masked-{suffix}")})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation echo: {masked_echo}");
    assert_eq!(
        masked_echo["component"]["label"], base_label,
        "the echo applies the resolver's rule, not a stricter one: {masked_echo}"
    );

    // The same row read through a scoped host grant (Inventory plus connection
    // target): the canonical qualifier renders.
    let (labeller, labeller_name) = seed_restricted_user(&pool, "p368-iw-label").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            labeller,
            &format!("p368 iw label rows {labeller}"),
            &[host_label_id, hidden_item, iface_b2, device_b],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(labeller, &format!("p368 iw label ct {labeller}"), device_b),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            labeller,
            &format!("p368 iw label update {labeller}"),
            &["UPDATE"],
            &[host_label_id, hidden_item],
        ),
    )
    .await?;
    let labeller_cookie = login(&harness.app, &labeller_name).await?;

    let qualified = json!(format!("{iface_b2_name} @ {device_b_name}"));
    let (status, label_page) = request(
        &harness.app,
        &labeller_cookie,
        "GET",
        &format!("{ITEMS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        item(&label_page, host_label_id)["component"]["label"],
        qualified,
        "a scoped host grant renders the canonical qualifier: {label_page}"
    );
    let (status, label_detail) = request(
        &harness.app,
        &labeller_cookie,
        "GET",
        &format!("{ITEMS}/{host_label_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(label_detail["component"]["label"], qualified);
    let (status, label_echo) = request(
        &harness.app,
        &labeller_cookie,
        "PUT",
        &format!("{ITEMS}/{host_label_id}"),
        Some(json!({"label": format!("qualified-{suffix}")})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "qualified echo: {label_echo}");
    assert_eq!(
        label_echo["component"]["label"], qualified,
        "list, detail and the echo agree: {label_echo}"
    );

    // An unreadable component target renders no label anywhere and keeps its
    // stored identity.
    let (status, hidden_page) = request(
        &harness.app,
        &labeller_cookie,
        "GET",
        &format!("{ITEMS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let hidden_row = item(&hidden_page, hidden_item);
    assert_eq!(
        hidden_row["component"]["object_type"],
        json!("dcim.interface")
    );
    assert_eq!(
        hidden_row["component"]["object_id"],
        json!(iface_b.to_string())
    );
    assert!(
        hidden_row["component"]["label"].is_null(),
        "an unreadable target renders no label: {hidden_row}"
    );
    let (status, hidden_detail) = request(
        &harness.app,
        &labeller_cookie,
        "GET",
        &format!("{ITEMS}/{hidden_item}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(hidden_detail["component"]["label"].is_null());
    assert_eq!(
        hidden_detail["component"]["object_id"],
        json!(iface_b.to_string())
    );
    let (status, hidden_echo) = request(
        &harness.app,
        &labeller_cookie,
        "PUT",
        &format!("{ITEMS}/{hidden_item}"),
        Some(json!({"label": format!("hidden-{suffix}")})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "hidden-target echo: {hidden_echo}");
    assert!(
        hidden_echo["component"]["label"].is_null(),
        "the echo keeps an unreadable target masked: {hidden_echo}"
    );
    assert_eq!(
        hidden_echo["component"]["object_id"],
        json!(iface_b.to_string())
    );

    // A Device the caller may not read at all is still refused before the insert:
    // nothing may be persisted.
    let refused_name = format!("p368iw-{suffix}-refused");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        ITEMS,
        Some(json!({
            "device_id": device_c.to_string(),
            "name": refused_name,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a Device reference still needs its own Inventory Read"
    );
    assert_eq!(
        item_count_named(&pool, &refused_name).await?,
        0,
        "a denied create stores nothing"
    );

    // Update is mutation-only: the echo is read back on the transaction, and an
    // omission keeps the stored value.
    let renamed = format!("p368iw-{suffix}-renamed");
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{ITEMS}/{created_id}"),
        Some(json!({"name": renamed})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only echo: {updated}");
    assert_eq!(updated["name"], json!(renamed));
    assert_eq!(
        updated["label"],
        json!(created_label.as_str()),
        "an omitted column keeps the stored value: {updated}"
    );
    assert_eq!(
        updated["component"]["object_id"],
        json!(iface_a.to_string())
    );
    assert_eq!(
        item_name(&pool, created_id).await?,
        Some(renamed.clone()),
        "the stored echo matches the row"
    );

    // An unchanged reference needs no new Read; a newly attached one does.
    let (status, same) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{ITEMS}/{created_id}"),
        Some(json!({
            "component": {"object_type": "dcim.interface", "object_id": iface_a.to_string()},
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged component needs no new read: {same}"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{ITEMS}/{created_id}"),
        Some(json!({
            "component": {"object_type": "dcim.interface", "object_id": iface_b.to_string()},
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a newly attached component still needs its own read"
    );
    assert_eq!(
        stored_component(&pool, created_id).await?,
        Some(iface_a),
        "a refused write stores nothing"
    );

    // Delete is its own decision and a missing row stays idempotent.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{ITEMS}/{created_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    assert_eq!(item_count_named(&pool, &renamed).await?, 0);
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{ITEMS}/{created_id}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "a missing row stays idempotent"
    );

    // A caller with no policy at all is refused on every mutation, and the row
    // keeps its stored state.
    let (denied, denied_name) = seed_restricted_user(&pool, "p368-iw-denied").await?;
    let _ = denied;
    let denied_cookie = login(&harness.app, &denied_name).await?;
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "PUT",
        &format!("{ITEMS}/{protected}"),
        Some(json!({"name": format!("p368iw-{suffix}-must-not-persist")})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Update grant is refused");
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "DELETE",
        &format!("{ITEMS}/{protected}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        ITEMS,
        Some(json!({
            "device_id": device_a.to_string(),
            "name": format!("p368iw-{suffix}-denied-create"),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Create grant is refused");
    assert_eq!(
        item_count_named(&pool, &format!("p368iw-{suffix}-denied-create")).await?,
        0,
        "a denied create stores nothing"
    );
    assert_eq!(
        item_name(&pool, protected).await?,
        Some(format!("p368iw-{suffix}-protected")),
        "a denied update and delete leave the row untouched"
    );

    // Bulk keeps the partial-success contract: the refused and the invalid item
    // roll back alone while the valid one commits.
    let bulk_ok = format!("p368iw-{suffix}-bulk-ok");
    let bulk_refused = format!("p368iw-{suffix}-bulk-refused");
    let bulk_invalid = format!("p368iw-{suffix}-bulk-invalid");
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{ITEMS}/bulk"),
        Some(json!({
            "items": [
                {"device_id": device_a.to_string(), "name": bulk_ok},
                {"device_id": device_c.to_string(), "name": bulk_refused},
                {
                    "device_id": device_a.to_string(),
                    "name": bulk_invalid,
                    "component": {"object_type": "dcim.interface", "object_id": iface_b2.to_string()},
                },
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(1));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(2));
    assert_eq!(item_count_named(&pool, &bulk_ok).await?, 1);
    assert_eq!(
        item_count_named(&pool, &bulk_refused).await?,
        0,
        "a refused item leaves no partial row"
    );
    assert_eq!(
        item_count_named(&pool, &bulk_invalid).await?,
        0,
        "an invalid item leaves no partial row"
    );

    // An active personal token carrying the Update scope can mutate the object it
    // names and nothing else.
    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("p368 iw token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{protected}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "write token created");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let pat_renamed = format!("p368iw-{suffix}-pat");
    let pat_body = json!({"name": pat_renamed}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{ITEMS}/{protected}"),
        Some(pat_body.as_str()),
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the token's own Update scope allows"
    );
    let pat_echo: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(pat_echo["name"], json!(pat_renamed.as_str()));
    assert_eq!(item_name(&pool, protected).await?, Some(pat_renamed));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn inventory_item_update_refused_after_graph_lock_wait() -> TestResult {
    let harness = isolated_app::harness("pip368_item_wait", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device, _) = common::seed_device(&pool, &format!("p368iww-{suffix}")).await?;
    let waiting_item = seed_inventory_item(
        &pool,
        device,
        &format!("p368iww-{suffix}-item"),
        None,
        None,
        None,
        None,
        &json!({}),
    )
    .await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "p368-iww").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("p368 iww update {writer}"),
            &["UPDATE"],
            &[],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    // An active personal token narrowed while it really waits on the owning
    // hardware-graph lock: the current decision refuses and nothing is stored.
    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("p368 iww wait token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{waiting_item}")},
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
    let name_before = item_name(&pool, waiting_item)
        .await?
        .ok_or("waiting item missing")?;

    let mut holder = pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    // A valid write payload, so the request really reaches the owning lock.
    let pending_body = json!({"name": format!("p368iww-{suffix}-must-not-persist")}).to_string();
    let pending = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("{ITEMS}/{waiting_item}"))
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
    assert_eq!(
        item_name(&pool, waiting_item).await?,
        Some(name_before),
        "the denied write stored nothing"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

const ROLE_SECRET_VALUE: &str = "pip368-item-role-managed-secret";

/// A real custom-field definition scoped to `dcim.inventoryitemrole`, created
/// through the production definition service.
async fn seed_role_custom_field(
    state: &piping_backend::app::AppState,
    field: &str,
    is_secret: bool,
) -> TestResult {
    let content_type_id = content_type_id(&state.db_pool, "dcim", "inventoryitemrole").await?;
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

async fn role_custom_field_document(pool: &PgPool, id: Uuid) -> TestResult<Value> {
    Ok(
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_inventoryitemrole WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

async fn role_secret_ciphertext(pool: &PgPool, id: Uuid, field: &str) -> TestResult<String> {
    Ok(sqlx::query_scalar(
        "SELECT ss.encrypted_value FROM secrets_store ss \
         JOIN secret_usage_binding b ON b.secret_id = ss.secret_id \
         WHERE b.consumer_type = 'inventory_custom_field' AND b.consumer_id = $1 \
           AND b.field_key = $2",
    )
    .bind(id)
    .bind(field)
    .fetch_one(pool)
    .await?)
}

async fn role_secret_binding_updated_at(
    pool: &PgPool,
    id: Uuid,
) -> TestResult<Option<chrono::DateTime<chrono::Utc>>> {
    Ok(sqlx::query_scalar(
        "SELECT max(b.updated_at) FROM secret_usage_binding b \
         WHERE b.consumer_type = 'inventory_custom_field' AND b.consumer_id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn inventory_item_role_custom_fields_are_validated_masked_and_preserved() -> TestResult {
    let harness = isolated_app::harness("pip368_item_role_cf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let public_field = format!("pip368_public_{suffix}");
    let secret_field = format!("pip368_secret_{suffix}");
    seed_role_custom_field(&harness.state, &public_field, false).await?;
    seed_role_custom_field(&harness.state, &secret_field, true).await?;

    let role_name = format!("p368role-cf-{suffix}");
    let (status, created) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        ROLES,
        Some(json!({
            "name": role_name,
            "custom_fields": {
                public_field.clone(): "pip368-public-value",
                secret_field.clone(): ROLE_SECRET_VALUE,
            },
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "create: {created}");
    let role_id = Uuid::parse_str(created["id"].as_str().ok_or("role id")?)?;
    assert_eq!(
        created["custom_fields"][public_field.as_str()],
        json!("pip368-public-value")
    );
    assert_eq!(
        created["custom_fields"][secret_field.as_str()],
        json!("****"),
        "the create echo is the canonical masked map: {created}"
    );

    // The stored anchors: the document keeps the public value and no plaintext
    // secret, while the encrypted store and its usage binding exist.
    let stored = role_custom_field_document(&pool, role_id).await?;
    assert_eq!(stored[public_field.as_str()], json!("pip368-public-value"));
    assert!(
        !stored.to_string().contains(ROLE_SECRET_VALUE),
        "the row document never stores a managed secret: {stored}"
    );
    let ciphertext_before = role_secret_ciphertext(&pool, role_id, &secret_field).await?;
    assert!(!ciphertext_before.is_empty(), "the secret is encrypted");
    let binding_before = role_secret_binding_updated_at(&pool, role_id).await?;
    assert!(binding_before.is_some(), "the usage binding exists");

    // A policy-governed read gets the same masked projection on both paths.
    let (reader, reader_name) = seed_restricted_user(&pool, "p368-role-cf").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(reader, &format!("p368 role cf rows {reader}"), &[role_id]),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ROLES}/{role_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "detail: {detail}");
    assert_eq!(
        detail["custom_fields"][public_field.as_str()],
        json!("pip368-public-value")
    );
    assert_eq!(
        detail["custom_fields"][secret_field.as_str()],
        json!("****"),
        "a managed secret stays masked: {detail}"
    );
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ROLES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        item(&page, role_id)["custom_fields"],
        detail["custom_fields"],
        "the list and detail project the same masked map"
    );

    // A metadata-only update keeps the stored document, the ciphertext and the
    // binding untouched.
    let (status, renamed) = request(
        &harness.app,
        &harness.cookie,
        "PUT",
        &format!("{ROLES}/{role_id}"),
        Some(json!({"name": format!("{role_name}-renamed")})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "metadata update: {renamed}");
    assert_eq!(
        role_custom_field_document(&pool, role_id).await?,
        stored,
        "an omitted custom_fields keeps the stored document and its bindings"
    );
    assert_eq!(
        role_secret_ciphertext(&pool, role_id, &secret_field).await?,
        ciphertext_before
    );
    assert_eq!(
        role_secret_binding_updated_at(&pool, role_id).await?,
        binding_before
    );

    // A partial custom-field update changes only the public key: the unrelated
    // secret entry, its ciphertext and its binding survive, and the result is
    // still masked.
    let (status, updated) = request(
        &harness.app,
        &harness.cookie,
        "PUT",
        &format!("{ROLES}/{role_id}"),
        Some(json!({
            "custom_fields": {public_field.clone(): "pip368-public-value-2"},
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "partial custom-field update: {updated}"
    );
    assert_eq!(
        updated["custom_fields"][public_field.as_str()],
        json!("pip368-public-value-2")
    );
    assert_eq!(
        updated["custom_fields"][secret_field.as_str()],
        json!("****"),
        "the untouched secret stays masked: {updated}"
    );
    let stored_after = role_custom_field_document(&pool, role_id).await?;
    assert_eq!(
        stored_after[public_field.as_str()],
        json!("pip368-public-value-2")
    );
    assert_eq!(
        stored_after[secret_field.as_str()],
        stored[secret_field.as_str()],
        "the unrelated secret entry survives the partial update: {stored_after}"
    );
    assert_eq!(
        role_secret_ciphertext(&pool, role_id, &secret_field).await?,
        ciphertext_before,
        "the untouched secret is not re-encrypted"
    );
    assert_eq!(
        role_secret_binding_updated_at(&pool, role_id).await?,
        binding_before,
        "the untouched binding is not re-written"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
