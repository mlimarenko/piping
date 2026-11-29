//! PIP-368: power ports (`dcim.powerport`) are read through the caller's typed
//! Inventory row predicate and written through the transaction-bound mutation
//! port.
//!
//! `dcim.powerport` is a registered coarse public type: the closed projection is
//! the `object_type` discriminator plus the row identity. The response exposes no
//! Device or Module name, so a reference needs only its coarse Inventory `Read`
//! and no connection-target ceiling or label masking exists here.
//!
//! Writers take the canonical `MutationAccess` decision on the writer's own
//! transaction: candidate Create plus the newly attached Device and Module Reads,
//! a locked Update/Delete, a post-replay stored echo, and the batch/savepoint bulk
//! contract. The update payload has no host or module field, so an update takes
//! its own `Update` action and no reference `Read` at all.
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

const POWER_PORTS: &str = "/api/v1/inventory/power-ports";
const POLICIES: &str = "/api/v1/admin/access-control/policies";
const TABLE: &str = "dcim_powerport";

/// The exact single-object payload: structural ids, the stored row columns and
/// the read-only structural cable id. There is no label, no custom fields and no
/// owner.
const PORT_KEYS: [&str; 11] = [
    "allocated_draw",
    "cable_id",
    "description",
    "device_id",
    "id",
    "label",
    "mark_connected",
    "maximum_draw",
    "module_id",
    "name",
    "type_",
];

/// `TABLE` and every table name used below are trusted compile-time constants,
/// never request input, so the audited dynamic SQL is safe.
fn table_sql(sql: String) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(sql)
}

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

/// One Inventory grant for the given mutation actions on the given objects, or on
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

async fn anonymous_request(
    app: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> TestResult<StatusCode> {
    let payload = body.map(|value| value.to_string());
    let (status, _bytes) =
        common::request_with_auth(app, method, path, payload.as_deref(), None, None).await?;
    Ok(status)
}

fn response_keys(body: &Value) -> Vec<String> {
    let mut keys: Vec<String> = body
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys
}

fn sorted_keys() -> Vec<String> {
    let mut keys = PORT_KEYS.map(str::to_string).to_vec();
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

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

/// A real `dcim_module` with the manufacturer, module type and module bay rows its
/// foreign keys require.
async fn seed_module(pool: &PgPool, device: Uuid, prefix: &str) -> TestResult<Uuid> {
    let manufacturer = Uuid::now_v7();
    let module_type = Uuid::now_v7();
    let module_bay = Uuid::now_v7();
    let module = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_manufacturer (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '')",
    )
    .bind(manufacturer)
    .bind(format!("{prefix}-mfr-{}", unique_suffix()))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO dcim_moduletype \
         (id, custom_field_data, model, part_number, comments, manufacturer_id, description, module_count) \
         VALUES ($1, '{}'::jsonb, $2, '', '', $3, '', 0)",
    )
    .bind(module_type)
    .bind(format!("{prefix}-mt-{}", unique_suffix()))
    .bind(manufacturer)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO dcim_modulebay \
         (id, custom_field_data, name, label, \"position\", description, device_id, module_id, level, lft, rght, tree_id) \
         VALUES ($1, '{}'::jsonb, $2, '', '1', '', $3, NULL, 0, 1, 2, 1)",
    )
    .bind(module_bay)
    .bind(format!("{prefix}-bay-{}", unique_suffix()))
    .bind(device)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO dcim_module \
         (id, custom_field_data, serial, comments, device_id, module_bay_id, module_type_id, description, status) \
         VALUES ($1, '{}'::jsonb, '', '', $2, $3, $4, '', 'active')",
    )
    .bind(module)
    .bind(device)
    .bind(module_bay)
    .bind(module_type)
    .execute(pool)
    .await?;
    Ok(module)
}

/// A real power-port row with a stored custom-field document the public payload
/// can never touch.
async fn seed_power_port(
    pool: &PgPool,
    device: Uuid,
    module: Option<Uuid>,
    name: &str,
    type_: Option<&str>,
    maximum_draw: Option<i32>,
    mark_connected: bool,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_powerport \
         (id, custom_field_data, device_id, module_id, name, label, description, type, \
          maximum_draw, allocated_draw, mark_connected) \
         VALUES ($1, $2::jsonb, $3, $4, $5, '', '', $6, $7, NULL, $8)",
    )
    .bind(id)
    .bind(json!({"pip368": "keep-me"}).to_string())
    .bind(device)
    .bind(module)
    .bind(name)
    .bind(type_)
    .bind(maximum_draw)
    .bind(mark_connected)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real power outlet fed from `power_port`: the inbound row that blocks a
/// power-port delete.
async fn seed_outlet_feeding_from(
    pool: &PgPool,
    device: Uuid,
    power_port: Uuid,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_poweroutlet \
         (id, custom_field_data, device_id, module_id, name, label, description, type, \
          feed_leg, power_port_id, mark_connected, color, status) \
         VALUES ($1, '{}'::jsonb, $2, NULL, $3, '', '', NULL, NULL, $4, false, '', '')",
    )
    .bind(id)
    .bind(device)
    .bind(format!("pip368-blk-{}", unique_suffix()))
    .bind(power_port)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn port_count_named(pool: &PgPool, name: &str) -> TestResult<i64> {
    Ok(sqlx::query_scalar(table_sql(format!(
        "SELECT count(*) FROM {TABLE} WHERE name = $1"
    )))
    .bind(name)
    .fetch_one(pool)
    .await?)
}

async fn port_count_prefix(pool: &PgPool, prefix: &str) -> TestResult<i64> {
    Ok(sqlx::query_scalar(table_sql(format!(
        "SELECT count(*) FROM {TABLE} WHERE name LIKE $1"
    )))
    .bind(format!("{prefix}%"))
    .fetch_one(pool)
    .await?)
}

async fn port_count_id(pool: &PgPool, id: Uuid) -> TestResult<i64> {
    Ok(sqlx::query_scalar(table_sql(format!(
        "SELECT count(*) FROM {TABLE} WHERE id = $1"
    )))
    .bind(id)
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn power_ports_read_scope_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_power_port_r", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, _) = common::seed_device(&pool, &format!("p368ppr-{suffix}-a")).await?;
    let (device_b, _) = common::seed_device(&pool, &format!("p368ppr-{suffix}-b")).await?;
    let module_a = seed_module(&pool, device_a, &format!("p368ppr-{suffix}")).await?;

    let namespace = format!("pip368_power_port-{suffix}");
    let row_a = seed_power_port(
        &pool,
        device_a,
        Some(module_a),
        &format!("{namespace}-a"),
        Some("iec-60320-c14"),
        Some(9600),
        false,
    )
    .await?;
    let row_b = seed_power_port(
        &pool,
        device_b,
        None,
        &format!("{namespace}-b"),
        Some("iec-60320-c20"),
        Some(115200),
        true,
    )
    .await?;
    let row_hidden = seed_power_port(
        &pool,
        device_a,
        None,
        &format!("{namespace}-hidden"),
        None,
        None,
        false,
    )
    .await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-ppr").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 ppr rows {reader}"),
            &[row_a, row_b],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    // Scoped page and total.
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_PORTS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&page), 2, "only the granted rows count: {page}");
    let mut ids = item_ids(&page);
    ids.sort();
    let mut expected = vec![row_a.to_string(), row_b.to_string()];
    expected.sort();
    assert_eq!(ids, expected);
    assert!(
        !item_ids(&page)
            .iter()
            .any(|id| id == &row_hidden.to_string()),
        "a row outside the predicate is absent from the page"
    );
    assert_eq!(response_keys(&page["items"][0]), sorted_keys());

    // Search stays inside the visible set even though the hidden row shares the
    // namespace prefix.
    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_PORTS}?limit=100&search={namespace}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&searched),
        2,
        "a hidden row is not searchable: {searched}"
    );
    assert!(
        !item_ids(&searched)
            .iter()
            .any(|id| id == &row_hidden.to_string())
    );

    // Filters stay inside the same visible set.
    let (status, by_device) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_PORTS}?limit=100&device_id={device_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_device), 1);
    assert_eq!(item_ids(&by_device), vec![row_a.to_string()]);
    let (status, by_module) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_PORTS}?limit=100&module_id={module_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_module), 1);
    assert_eq!(item_ids(&by_module), vec![row_a.to_string()]);
    let (status, by_type) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_PORTS}?limit=100&type=iec-60320-c14"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_type), 1);
    assert_eq!(item_ids(&by_type), vec![row_a.to_string()]);
    let (status, by_connected) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_PORTS}?limit=100&mark_connected=true"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_connected), 1);
    assert_eq!(item_ids(&by_connected), vec![row_b.to_string()]);
    let (status, by_cable) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_PORTS}?limit=100&cable_id={}", Uuid::now_v7()),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_cable), 0, "an unmatched filter counts nothing");
    assert_eq!(item_ids(&by_cable), Vec::<String>::new());

    // Ordering and pagination share the visible set and its total.
    let (status, first_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_PORTS}?limit=1&offset=0&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&first_page), vec![row_a.to_string()]);
    assert_eq!(total(&first_page), 2);
    let (status, second_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_PORTS}?limit=1&offset=1&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&second_page), vec![row_b.to_string()]);
    assert_eq!(total(&second_page), 2);
    let (status, empty_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_PORTS}?limit=2&offset=2&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty_page["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        total(&empty_page),
        2,
        "the empty-offset fallback keeps the scoped total: {empty_page}"
    );

    // Detail: exact payload shape, stored columns and structural ids.
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_PORTS}/{row_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response_keys(&detail), sorted_keys());
    assert_eq!(detail["device_id"], json!(device_a.to_string()));
    assert_eq!(detail["module_id"], json!(module_a.to_string()));
    assert_eq!(detail["type_"], json!("iec-60320-c14"));
    assert_eq!(detail["maximum_draw"], json!(9600));
    assert_eq!(detail["allocated_draw"], Value::Null);
    assert_eq!(detail["mark_connected"], json!(false));
    assert_eq!(detail["cable_id"], Value::Null);
    assert_eq!(detail["label"], json!(""));
    assert_eq!(detail["description"], json!(""));
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_PORTS}/{row_hidden}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a hidden row is indistinguishable from a missing one"
    );

    // No applicable read grant is a refusal; a granted-but-empty scope is an
    // empty page, not a 403.
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-ppr-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{POWER_PORTS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{POWER_PORTS}/{row_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // An anonymous reader has no grant at all, while a writer extractor refuses
    // the missing session outright.
    let status = anonymous_request(
        &harness.app,
        "GET",
        &format!("{POWER_PORTS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let status = anonymous_request(
        &harness.app,
        "POST",
        POWER_PORTS,
        Some(json!({"device_id": device_a.to_string(), "name": "anonymous"})),
    )
    .await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-ppr-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 ppr empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_page) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{POWER_PORTS}?limit=10"),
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
        &format!("{POWER_PORTS}/{row_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A personal token narrows the rows of its active scopes.
    let (status, token_body) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 ppr token {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{row_a}")},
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
        &format!("{POWER_PORTS}?limit=100"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let scoped: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(total(&scoped), 1, "the token ceiling selects one row");
    assert_eq!(item_ids(&scoped), vec![row_a.to_string()]);
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{POWER_PORTS}/{row_b}"),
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
async fn power_ports_writer_authority_echo_and_guard() -> TestResult {
    let harness = isolated_app::harness("pip368_power_port_w", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_visible, _) = common::seed_device(&pool, &format!("p368ppw-{suffix}-v")).await?;
    let (device_hidden, _) = common::seed_device(&pool, &format!("p368ppw-{suffix}-h")).await?;
    let module_visible = seed_module(&pool, device_visible, &format!("p368ppw-{suffix}")).await?;
    let module_hidden = seed_module(&pool, device_visible, &format!("p368ppw-{suffix}-h")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-ppw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 ppw actions {writer}"),
            &["CREATE", "UPDATE", "DELETE"],
            &[],
        ),
    )
    .await?;
    // Only the visible Device and Module are readable; the writer has no port Read
    // grant, so update and delete prove mutation-only authority.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 ppw refs {writer}"),
            &[device_visible, module_visible],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    // The second writer holds Update only: a power port update has no authorable
    // reference, so an unreadable Device and Module must not block it.
    let (updater, updater_name) = seed_restricted_user(&pool, "pip368-ppw-upd").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            updater,
            &format!("pip368 ppw update {updater}"),
            &["UPDATE"],
            &[],
        ),
    )
    .await?;
    let updater_cookie = login(&harness.app, &updater_name).await?;

    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-ppw-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;

    let namespace = format!("pip368w_power_port-{suffix}");
    let row_update = seed_power_port(
        &pool,
        device_visible,
        Some(module_visible),
        &format!("{namespace}-upd"),
        None,
        Some(100),
        false,
    )
    .await?;
    let row_delete = seed_power_port(
        &pool,
        device_visible,
        None,
        &format!("{namespace}-del"),
        None,
        None,
        false,
    )
    .await?;

    // An unreadable Device and an unreadable Module each refuse the create and
    // store nothing.
    let hidden_device_name = format!("{namespace}-hidden-device");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        POWER_PORTS,
        Some(json!({
            "device_id": device_hidden.to_string(),
            "name": hidden_device_name,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Device refuses the create"
    );
    assert_eq!(port_count_named(&pool, &hidden_device_name).await?, 0);

    let hidden_module_name = format!("{namespace}-hidden-module");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        POWER_PORTS,
        Some(json!({
            "device_id": device_visible.to_string(),
            "module_id": module_hidden.to_string(),
            "name": hidden_module_name,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Module refuses the create"
    );
    assert_eq!(port_count_named(&pool, &hidden_module_name).await?, 0);

    // Authorized create: the stored echo, defaults and no extra fields.
    let created_name = format!("{namespace}-new");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        POWER_PORTS,
        Some(json!({
            "device_id": device_visible.to_string(),
            "module_id": module_visible.to_string(),
            "name": created_name,
            "label": "",
            "description": "created",
            "type_": "iec-60320-c14",
            "maximum_draw": 1200,
            "allocated_draw": 300,
            "mark_connected": true,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert_eq!(response_keys(&created), sorted_keys());
    assert_eq!(created["device_id"], json!(device_visible.to_string()));
    assert_eq!(created["module_id"], json!(module_visible.to_string()));
    assert_eq!(created["type_"], json!("iec-60320-c14"));
    assert_eq!(created["maximum_draw"], json!(1200));
    assert_eq!(created["allocated_draw"], json!(300));
    assert_eq!(created["mark_connected"], json!(true));
    assert_eq!(created["cable_id"], Value::Null);
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored_document: Value = sqlx::query_scalar(table_sql(format!(
        "SELECT custom_field_data FROM {TABLE} WHERE id = $1"
    )))
    .bind(created_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored_document,
        json!({}),
        "the public payload writes no custom fields"
    );
    let stored_mark: bool = sqlx::query_scalar(table_sql(format!(
        "SELECT mark_connected FROM {TABLE} WHERE id = $1"
    )))
    .bind(created_id)
    .fetch_one(&pool)
    .await?;
    assert!(stored_mark);

    // The stored echo is the GET payload.
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{POWER_PORTS}/{created_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail, created, "the writer echo equals the stored detail");

    // Update needs its own action only and echoes the stored row.
    let renamed = format!("{namespace}-renamed");
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{POWER_PORTS}/{row_update}"),
        Some(json!({
            "name": renamed,
            "label": "renamed-label",
            "description": "renamed-description",
            "type_": "iec-60320-c20",
            "maximum_draw": 2000,
            "allocated_draw": 500,
            "mark_connected": true,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update: {updated}");
    assert_eq!(response_keys(&updated), sorted_keys());
    assert_eq!(updated["name"], json!(renamed.as_str()));
    assert_eq!(updated["label"], json!("renamed-label"));
    assert_eq!(updated["description"], json!("renamed-description"));
    assert_eq!(updated["type_"], json!("iec-60320-c20"));
    assert_eq!(updated["maximum_draw"], json!(2000));
    assert_eq!(updated["allocated_draw"], json!(500));
    assert_eq!(updated["mark_connected"], json!(true));
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{POWER_PORTS}/{row_update}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail, updated, "the update echo equals the stored detail");
    let stored_document: Value = sqlx::query_scalar(table_sql(format!(
        "SELECT custom_field_data FROM {TABLE} WHERE id = $1"
    )))
    .bind(row_update)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored_document,
        json!({"pip368": "keep-me"}),
        "an update never rewrites the stored custom fields"
    );
    let stored_host: (Uuid, Option<Uuid>) = sqlx::query_as(table_sql(format!(
        "SELECT device_id, module_id FROM {TABLE} WHERE id = $1"
    )))
    .bind(row_update)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored_host,
        (device_visible, Some(module_visible)),
        "an update cannot move the host or module"
    );

    // A writer with Update only and no Device or Module read right still updates
    // the row: the payload attaches no reference.
    let (status, updated_again) = request(
        &harness.app,
        &updater_cookie,
        "PUT",
        &format!("{POWER_PORTS}/{row_update}"),
        Some(json!({"description": "second-writer"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged reference needs no second reference Read: {updated_again}"
    );
    assert_eq!(updated_again["description"], json!("second-writer"));

    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{POWER_PORTS}/{}", Uuid::now_v7()),
        Some(json!({"name": "missing"})),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "a missing row is a 404");

    // A caller without Update is refused and stores nothing.
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "PUT",
        &format!("{POWER_PORTS}/{row_update}"),
        Some(json!({"name": "outsider"})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Update grant is refused");
    let stored_name: String =
        sqlx::query_scalar(table_sql(format!("SELECT name FROM {TABLE} WHERE id = $1")))
            .bind(row_update)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_name, renamed, "the denied update stored nothing");

    // Delete is its own decision; a missing row keeps the idempotent 204.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{POWER_PORTS}/{row_delete}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    assert_eq!(port_count_id(&pool, row_delete).await?, 0);
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{POWER_PORTS}/{row_delete}"),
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
        &outsider_cookie,
        "DELETE",
        &format!("{POWER_PORTS}/{row_update}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");
    assert_eq!(port_count_id(&pool, row_update).await?, 1);

    // A power outlet fed from this port is a real inbound reference: the guard
    // blocks the delete and keeps both rows.
    let row_blocked = seed_power_port(
        &pool,
        device_visible,
        None,
        &format!("{namespace}-blocked"),
        None,
        None,
        false,
    )
    .await?;
    let outlet = seed_outlet_feeding_from(&pool, device_visible, row_blocked).await?;
    let (status, blocked) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{POWER_PORTS}/{row_blocked}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a referencing power outlet blocks the delete: {blocked}"
    );
    assert_eq!(port_count_id(&pool, row_blocked).await?, 1);
    let outlets: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM dcim_poweroutlet WHERE id = $1 AND power_port_id = $2",
    )
    .bind(outlet)
    .bind(row_blocked)
    .fetch_one(&pool)
    .await?;
    assert_eq!(outlets, 1, "the referencing row survives");

    // An active personal token narrowed while it really waits on the owning
    // graph lock: the current decision refuses and nothing is stored.
    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 ppw wait token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{row_update}")},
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
    let name_before: String =
        sqlx::query_scalar(table_sql(format!("SELECT name FROM {TABLE} WHERE id = $1")))
            .bind(row_update)
            .fetch_one(&pool)
            .await?;
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let pending_body = json!({"description": format!("must-not-persist-{suffix}")}).to_string();
    let pending = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("{POWER_PORTS}/{row_update}"))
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
    let stored_description: String = sqlx::query_scalar(table_sql(format!(
        "SELECT description FROM {TABLE} WHERE id = $1"
    )))
    .bind(row_update)
    .fetch_one(&pool)
    .await?;
    assert!(
        !stored_description.starts_with("must-not-persist"),
        "the denied write stored nothing"
    );
    let name_after: String =
        sqlx::query_scalar(table_sql(format!("SELECT name FROM {TABLE} WHERE id = $1")))
            .bind(row_update)
            .fetch_one(&pool)
            .await?;
    assert_eq!(name_after, name_before, "the denied write stored nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn power_ports_bulk_partial_success_and_no_write() -> TestResult {
    let harness = isolated_app::harness("pip368_power_port_b", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_visible, _) = common::seed_device(&pool, &format!("p368ppb-{suffix}-v")).await?;
    let (device_hidden, _) = common::seed_device(&pool, &format!("p368ppb-{suffix}-h")).await?;
    let module_visible = seed_module(&pool, device_visible, &format!("p368ppb-{suffix}")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-ppb").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 ppb actions {writer}"),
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
            &format!("pip368 ppb refs {writer}"),
            &[device_visible, module_visible],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-ppb-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;

    // One refused item (an unreadable Device) and one real constraint failure
    // (the duplicated `(device_id, name)` of an earlier item) roll back alone while
    // the allowed items commit.
    let bulk_prefix = format!("pip368bulk_power_port-{suffix}");
    let bulk_ok_1 = format!("{bulk_prefix}-1");
    let bulk_conflict = bulk_ok_1.clone();
    let bulk_denied = format!("{bulk_prefix}-denied");
    let bulk_ok_2 = format!("{bulk_prefix}-2");
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{POWER_PORTS}/bulk"),
        Some(json!({
            "items": [
                {"device_id": device_visible.to_string(), "name": bulk_ok_1},
                {"device_id": device_visible.to_string(), "name": bulk_conflict},
                {"device_id": device_hidden.to_string(), "name": bulk_denied},
                {"device_id": device_visible.to_string(),
                 "module_id": module_visible.to_string(), "name": bulk_ok_2,
                 "maximum_draw": 1200},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(2));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(2));
    let created = bulk["created"].as_array().ok_or("created array")?;
    for item in created {
        assert_eq!(response_keys(item), sorted_keys());
    }
    assert_eq!(port_count_named(&pool, &bulk_ok_1).await?, 1);
    assert_eq!(port_count_named(&pool, &bulk_ok_2).await?, 1);
    assert_eq!(
        port_count_named(&pool, &bulk_denied).await?,
        0,
        "a refused item leaves no partial row"
    );
    assert_eq!(
        port_count_prefix(&pool, &bulk_prefix).await?,
        2,
        "only the two allowed items persisted"
    );

    // A caller without Create writes no row: the batch keeps its per-item
    // envelope instead of answering a collection status.
    let no_create_prefix = format!("pip368nobulk_power_port-{suffix}");
    let (status, no_create_bulk) = request(
        &harness.app,
        &outsider_cookie,
        "POST",
        &format!("{POWER_PORTS}/bulk"),
        Some(json!({
            "items": [
                {"device_id": device_visible.to_string(), "name": format!("{no_create_prefix}-1")},
                {"device_id": device_visible.to_string(), "name": format!("{no_create_prefix}-2")},
            ],
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the batch keeps its per-item envelope: {no_create_bulk}"
    );
    assert_eq!(no_create_bulk["created"].as_array().map(Vec::len), Some(0));
    assert_eq!(no_create_bulk["errors"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        port_count_prefix(&pool, &no_create_prefix).await?,
        0,
        "a no-Create bulk caller writes no row"
    );

    // An active personal token narrowed while it waits on the owning graph lock:
    // every item is refused by the current decision and nothing is stored.
    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 ppb bulk token {suffix}"),
            "scopes": [
                {"action": "create", "resource_type": "inventory",
                 "resource_pattern": "inventory:*"},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "bulk wait token created");
    let waiting_bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let waiting_token_id = Uuid::parse_str(waiting_bearer.split('_').nth(1).ok_or("token id")?)?;
    let narrowed_prefix = format!("pip368narrowbulk_power_port-{suffix}");
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let pending_body = json!({
        "items": [
            {"device_id": device_visible.to_string(), "name": format!("{narrowed_prefix}-1")},
            {"device_id": device_visible.to_string(), "name": format!("{narrowed_prefix}-2")},
        ],
    })
    .to_string();
    let pending = axum::http::Request::builder()
        .method("POST")
        .uri(format!("{POWER_PORTS}/bulk"))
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
        "DELETE FROM auth_user_api_token_scope WHERE token_id = $1 AND action = 'CREATE'",
    )
    .bind(waiting_token_id)
    .execute(&mut *holder)
    .await?
    .rows_affected();
    assert_eq!(narrowed, 1, "the create scope is removed while it waits");
    holder.commit().await?;
    let response = match tokio::time::timeout(std::time::Duration::from_secs(20), waiting).await?? {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let narrowed_status = response.status();
    let narrowed_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let narrowed_bulk: Value = serde_json::from_slice(&narrowed_bytes)?;
    assert_eq!(
        narrowed_status,
        StatusCode::OK,
        "the batch reports its per-item envelope: {narrowed_bulk}"
    );
    assert_eq!(
        narrowed_bulk["created"].as_array().map(Vec::len),
        Some(0),
        "the narrowed token creates nothing"
    );
    assert_eq!(narrowed_bulk["errors"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        port_count_prefix(&pool, &narrowed_prefix).await?,
        0,
        "the narrowed batch committed no row"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The earlier items of a batch complete their own replay before a later item
/// waits on its reference lock. The batch therefore re-decides every inserted
/// candidate immediately before the owning commit: an authority narrowed during
/// that wait must roll the whole transaction back, not persist and return stale
/// rows.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn power_ports_bulk_replays_earlier_candidates_before_commit() -> TestResult {
    let harness = isolated_app::harness("pip368_power_port_late", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, _) = common::seed_device(&pool, &format!("p368pplate-{suffix}-a")).await?;
    let (device_b, _) = common::seed_device(&pool, &format!("p368pplate-{suffix}-b")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-pplate").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 pplate create {writer}"),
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
            &format!("pip368 pplate refs {writer}"),
            &[device_a, device_b],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 pplate token {suffix}"),
            "scopes": [
                {"action": "create", "resource_type": "inventory"},
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{device_a}")},
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{device_b}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "late token created");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let token_id = Uuid::parse_str(bearer.split('_').nth(1).ok_or("token id")?)?;

    let prefix = format!("p368pplate-{suffix}");
    let first = format!("{prefix}-1");
    let second = format!("{prefix}-2");

    // Hold device B so the second item blocks on its reference `FOR SHARE` after
    // the first item's insert already happened.
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT id FROM dcim_device WHERE id = $1 FOR UPDATE")
        .bind(device_b)
        .fetch_one(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;

    let pending_body = json!({"items": [
        {"device_id": device_a.to_string(), "name": first},
        {"device_id": device_b.to_string(), "name": second},
    ]})
    .to_string();
    let pending = axum::http::Request::builder()
        .method("POST")
        .uri(format!("{POWER_PORTS}/bulk"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(axum::body::Body::from(pending_body))
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let app: Router = harness.app.clone();
    let waiting = tokio::spawn(async move { app.oneshot(pending).await });

    // Observation runs on the holder's connection, so it cannot queue behind the
    // writer. The blocked pid must already hold the item-table write lock, which
    // proves the first item's insert preceded the second item's reference wait.
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            sqlx::query("SELECT pg_stat_clear_snapshot()")
                .execute(&mut *holder)
                .await?;
            let pid: Option<i32> = sqlx::query_scalar(
                "SELECT a.pid FROM pg_stat_activity a \
                 WHERE a.state = 'active' AND a.wait_event_type = 'Lock' \
                   AND a.query LIKE '%FROM dcim_device t%FOR SHARE%' \
                   AND $1 = ANY(pg_blocking_pids(a.pid)) \
                 LIMIT 1",
            )
            .bind(holder_pid)
            .fetch_optional(&mut *holder)
            .await?;
            if let Some(pid) = pid {
                let inserted: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                     WHERE l.pid = $1 AND l.granted AND l.mode = 'RowExclusiveLock' \
                       AND l.relation = 'dcim_powerport'::regclass)",
                )
                .bind(pid)
                .fetch_one(&mut *holder)
                .await?;
                if inserted {
                    return Ok::<(), sqlx::Error>(());
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;

    // Remove only the active token's device-A read, so the second item's device-B
    // reference still passes and the narrowing is visible exactly to the
    // already-inserted first item at the batch replay.
    let narrowed = sqlx::query(
        "DELETE FROM auth_user_api_token_scope \
         WHERE token_id = $1 AND action = 'READ' AND resource_pattern = $2",
    )
    .bind(token_id)
    .bind(format!("inventory:{device_a}"))
    .execute(&mut *holder)
    .await?
    .rows_affected();
    assert_eq!(narrowed, 1, "only the device-A read scope is removed");
    let retained: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_user_api_token_scope \
         WHERE token_id = $1 AND action = 'READ' AND resource_pattern = $2",
    )
    .bind(token_id)
    .bind(format!("inventory:{device_b}"))
    .fetch_one(&mut *holder)
    .await?;
    assert_eq!(retained, 1, "the device-B read scope survives");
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
    let created = denial["created"].as_array().map(Vec::len);
    assert_eq!(
        port_count_prefix(&pool, &prefix).await?,
        0,
        "the abandoned batch must not commit its earlier item: status={denial_status} created={created:?}"
    );
    assert_eq!(
        denial_status,
        StatusCode::FORBIDDEN,
        "the batch replay must refuse the narrowed first item: {denial}"
    );
    assert_eq!(
        denial["code"],
        json!("TOKEN_SCOPE_DENIED"),
        "the canonical current-scope denial, not a generic refusal"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
