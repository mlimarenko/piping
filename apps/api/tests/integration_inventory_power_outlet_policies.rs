//! PIP-368: power outlets (`dcim.poweroutlet`) are read through the caller's
//! typed Inventory row predicate and written through the transaction-bound
//! mutation port.
//!
//! `dcim.poweroutlet` is a registered coarse public type: the closed projection is
//! the `object_type` discriminator plus the row identity. The response exposes no
//! Device, Module or Power port name, so every reference needs only its coarse
//! Inventory `Read` and no connection-target ceiling or label masking exists here.
//!
//! Writers take the canonical `MutationAccess` decision on the writer's own
//! transaction: candidate Create plus the newly attached Device, Module and Power
//! port Reads, a locked Update/Delete, a post-replay stored echo, and the
//! batch/savepoint bulk contract. An update decides only the Power port the
//! payload actually changes: an omitted or unchanged reference keeps its row and
//! takes no second `Read`.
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

const POWER_OUTLETS: &str = "/api/v1/inventory/power-outlets";
const POLICIES: &str = "/api/v1/admin/access-control/policies";
const TABLE: &str = "dcim_poweroutlet";

/// The exact single-object payload: structural ids, the stored row columns and
/// the read-only structural cable id. There is no label, no custom fields and no
/// owner.
const OUTLET_KEYS: [&str; 11] = [
    "cable_id",
    "description",
    "device_id",
    "feed_leg",
    "id",
    "label",
    "mark_connected",
    "module_id",
    "name",
    "power_port_id",
    "type_",
];

/// `TABLE` is a trusted compile-time constant, never request input, so the
/// audited dynamic SQL is safe.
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
    let mut keys = OUTLET_KEYS.map(str::to_string).to_vec();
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

/// A real power port the outlets below are fed from.
async fn seed_power_port(pool: &PgPool, device: Uuid, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_powerport \
         (id, custom_field_data, device_id, module_id, name, label, description, type, \
          maximum_draw, allocated_draw, mark_connected) \
         VALUES ($1, '{}'::jsonb, $2, NULL, $3, '', '', NULL, NULL, NULL, false)",
    )
    .bind(id)
    .bind(device)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real power-outlet row with a stored custom-field document the public payload
/// can never touch.
#[allow(clippy::too_many_arguments)]
async fn seed_power_outlet(
    pool: &PgPool,
    device: Uuid,
    module: Option<Uuid>,
    name: &str,
    type_: Option<&str>,
    feed_leg: Option<&str>,
    power_port: Option<Uuid>,
    mark_connected: bool,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_poweroutlet \
         (id, custom_field_data, device_id, module_id, name, label, description, type, \
          feed_leg, power_port_id, mark_connected, color, status) \
         VALUES ($1, $2::jsonb, $3, $4, $5, '', '', $6, $7, $8, $9, '', '')",
    )
    .bind(id)
    .bind(json!({"pip368": "keep-me"}).to_string())
    .bind(device)
    .bind(module)
    .bind(name)
    .bind(type_)
    .bind(feed_leg)
    .bind(power_port)
    .bind(mark_connected)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn outlet_count_named(pool: &PgPool, name: &str) -> TestResult<i64> {
    Ok(sqlx::query_scalar(table_sql(format!(
        "SELECT count(*) FROM {TABLE} WHERE name = $1"
    )))
    .bind(name)
    .fetch_one(pool)
    .await?)
}

async fn outlet_count_prefix(pool: &PgPool, prefix: &str) -> TestResult<i64> {
    Ok(sqlx::query_scalar(table_sql(format!(
        "SELECT count(*) FROM {TABLE} WHERE name LIKE $1"
    )))
    .bind(format!("{prefix}%"))
    .fetch_one(pool)
    .await?)
}

async fn outlet_count_id(pool: &PgPool, id: Uuid) -> TestResult<i64> {
    Ok(sqlx::query_scalar(table_sql(format!(
        "SELECT count(*) FROM {TABLE} WHERE id = $1"
    )))
    .bind(id)
    .fetch_one(pool)
    .await?)
}

async fn outlet_power_port(pool: &PgPool, id: Uuid) -> TestResult<Option<Uuid>> {
    Ok(sqlx::query_scalar(table_sql(format!(
        "SELECT power_port_id FROM {TABLE} WHERE id = $1"
    )))
    .bind(id)
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn power_outlets_read_scope_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_power_outlet_r", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, _) = common::seed_device(&pool, &format!("p368por-{suffix}-a")).await?;
    let (device_b, _) = common::seed_device(&pool, &format!("p368por-{suffix}-b")).await?;
    let module_a = seed_module(&pool, device_a, &format!("p368por-{suffix}")).await?;
    let port_a = seed_power_port(&pool, device_a, &format!("p368por-{suffix}-port")).await?;

    let namespace = format!("pip368_power_outlet-{suffix}");
    let row_a = seed_power_outlet(
        &pool,
        device_a,
        Some(module_a),
        &format!("{namespace}-a"),
        Some("iec-60320-c13"),
        Some("L1"),
        Some(port_a),
        false,
    )
    .await?;
    let row_b = seed_power_outlet(
        &pool,
        device_b,
        None,
        &format!("{namespace}-b"),
        Some("iec-60320-c19"),
        Some("L2"),
        None,
        true,
    )
    .await?;
    let row_hidden = seed_power_outlet(
        &pool,
        device_a,
        None,
        &format!("{namespace}-hidden"),
        None,
        None,
        None,
        false,
    )
    .await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-por").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 por rows {reader}"),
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
        &format!("{POWER_OUTLETS}?limit=100"),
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
        &format!("{POWER_OUTLETS}?limit=100&search={namespace}"),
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
        &format!("{POWER_OUTLETS}?limit=100&device_id={device_a}"),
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
        &format!("{POWER_OUTLETS}?limit=100&module_id={module_a}"),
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
        &format!("{POWER_OUTLETS}?limit=100&type=iec-60320-c13"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_type), 1);
    assert_eq!(item_ids(&by_type), vec![row_a.to_string()]);
    let (status, by_leg) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_OUTLETS}?limit=100&feed_leg=L1"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_leg), 1);
    assert_eq!(item_ids(&by_leg), vec![row_a.to_string()]);
    let (status, by_port) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_OUTLETS}?limit=100&power_port_id={port_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_port), 1);
    assert_eq!(item_ids(&by_port), vec![row_a.to_string()]);
    let (status, by_connected) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_OUTLETS}?limit=100&mark_connected=true"),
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
        &format!("{POWER_OUTLETS}?limit=100&cable_id={}", Uuid::now_v7()),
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
        &format!("{POWER_OUTLETS}?limit=1&offset=0&sort=name&order=asc"),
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
        &format!("{POWER_OUTLETS}?limit=1&offset=1&sort=name&order=asc"),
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
        &format!("{POWER_OUTLETS}?limit=2&offset=2&sort=name&order=asc"),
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
        &format!("{POWER_OUTLETS}/{row_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response_keys(&detail), sorted_keys());
    assert_eq!(detail["device_id"], json!(device_a.to_string()));
    assert_eq!(detail["module_id"], json!(module_a.to_string()));
    assert_eq!(detail["type_"], json!("iec-60320-c13"));
    assert_eq!(detail["feed_leg"], json!("L1"));
    assert_eq!(detail["power_port_id"], json!(port_a.to_string()));
    assert_eq!(detail["mark_connected"], json!(false));
    assert_eq!(detail["cable_id"], Value::Null);
    assert_eq!(detail["label"], json!(""));
    assert_eq!(detail["description"], json!(""));
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POWER_OUTLETS}/{row_hidden}"),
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
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-por-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{POWER_OUTLETS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{POWER_OUTLETS}/{row_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // An anonymous reader has no grant at all, while a writer extractor refuses
    // the missing session outright.
    let status = anonymous_request(
        &harness.app,
        "GET",
        &format!("{POWER_OUTLETS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let status = anonymous_request(
        &harness.app,
        "POST",
        POWER_OUTLETS,
        Some(json!({"device_id": device_a.to_string(), "name": "anonymous"})),
    )
    .await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-por-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 por empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_page) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{POWER_OUTLETS}?limit=10"),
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
        &format!("{POWER_OUTLETS}/{row_a}"),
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
            "name": format!("pip368 por token {suffix}"),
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
        &format!("{POWER_OUTLETS}?limit=100"),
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
        &format!("{POWER_OUTLETS}/{row_b}"),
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
async fn power_outlets_writer_authority_echo_and_guard() -> TestResult {
    let harness = isolated_app::harness("pip368_power_outlet_w", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_visible, _) = common::seed_device(&pool, &format!("p368pow-{suffix}-v")).await?;
    let (device_hidden, _) = common::seed_device(&pool, &format!("p368pow-{suffix}-h")).await?;
    let module_visible = seed_module(&pool, device_visible, &format!("p368pow-{suffix}")).await?;
    let port_visible =
        seed_power_port(&pool, device_visible, &format!("p368pow-{suffix}-p1")).await?;
    // The second port belongs to the readable Device: only the missing Read grant
    // makes it an unreadable reference.
    let port_hidden =
        seed_power_port(&pool, device_visible, &format!("p368pow-{suffix}-p2")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-pow").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 pow actions {writer}"),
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
            &format!("pip368 pow refs {writer}"),
            &[device_visible, module_visible, port_visible],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    // The second writer holds Update only: an unchanged Power port reference needs
    // no read right of its own.
    let (updater, updater_name) = seed_restricted_user(&pool, "pip368-pow-upd").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            updater,
            &format!("pip368 pow update {updater}"),
            &["UPDATE"],
            &[],
        ),
    )
    .await?;
    let updater_cookie = login(&harness.app, &updater_name).await?;

    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-pow-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;

    let namespace = format!("pip368w_power_outlet-{suffix}");
    let row_update = seed_power_outlet(
        &pool,
        device_visible,
        Some(module_visible),
        &format!("{namespace}-upd"),
        None,
        Some("L1"),
        Some(port_visible),
        false,
    )
    .await?;
    let row_delete = seed_power_outlet(
        &pool,
        device_visible,
        None,
        &format!("{namespace}-del"),
        None,
        None,
        Some(port_visible),
        false,
    )
    .await?;

    // An unreadable Device, Module or Power port each refuse the create and store
    // nothing.
    let hidden_device_name = format!("{namespace}-hidden-device");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        POWER_OUTLETS,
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
    assert_eq!(outlet_count_named(&pool, &hidden_device_name).await?, 0);

    let hidden_port_name = format!("{namespace}-hidden-port");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        POWER_OUTLETS,
        Some(json!({
            "device_id": device_visible.to_string(),
            "module_id": module_visible.to_string(),
            "power_port_id": port_hidden.to_string(),
            "name": hidden_port_name,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Power port refuses the create"
    );
    assert_eq!(outlet_count_named(&pool, &hidden_port_name).await?, 0);

    // Authorized create with every reference attached: the stored echo, defaults
    // and no extra fields.
    let created_name = format!("{namespace}-new");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        POWER_OUTLETS,
        Some(json!({
            "device_id": device_visible.to_string(),
            "module_id": module_visible.to_string(),
            "name": created_name,
            "label": "",
            "description": "created",
            "type_": "iec-60320-c13",
            "feed_leg": "L2",
            "power_port_id": port_visible.to_string(),
            "mark_connected": true,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert_eq!(response_keys(&created), sorted_keys());
    assert_eq!(created["device_id"], json!(device_visible.to_string()));
    assert_eq!(created["module_id"], json!(module_visible.to_string()));
    assert_eq!(created["type_"], json!("iec-60320-c13"));
    assert_eq!(created["feed_leg"], json!("L2"));
    assert_eq!(created["power_port_id"], json!(port_visible.to_string()));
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
    assert_eq!(
        outlet_power_port(&pool, created_id).await?,
        Some(port_visible)
    );

    // The stored echo is the GET payload.
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{POWER_OUTLETS}/{created_id}"),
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
        &format!("{POWER_OUTLETS}/{row_update}"),
        Some(json!({
            "name": renamed,
            "label": "renamed-label",
            "description": "renamed-description",
            "type_": "iec-60320-c19",
            "feed_leg": "L3",
            "mark_connected": true,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update: {updated}");
    assert_eq!(response_keys(&updated), sorted_keys());
    assert_eq!(updated["name"], json!(renamed.as_str()));
    assert_eq!(updated["label"], json!("renamed-label"));
    assert_eq!(updated["description"], json!("renamed-description"));
    assert_eq!(updated["type_"], json!("iec-60320-c19"));
    assert_eq!(updated["feed_leg"], json!("L3"));
    assert_eq!(updated["mark_connected"], json!(true));
    assert_eq!(
        updated["power_port_id"],
        json!(port_visible.to_string()),
        "an omitted reference keeps the preimage"
    );
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{POWER_OUTLETS}/{row_update}"),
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

    // Re-sending the unchanged Power port takes no second reference Read: the
    // writer below holds no read right on any reference.
    let (status, unchanged) = request(
        &harness.app,
        &updater_cookie,
        "PUT",
        &format!("{POWER_OUTLETS}/{row_update}"),
        Some(json!({
            "description": "second-writer",
            "power_port_id": port_visible.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged reference needs no second reference Read: {unchanged}"
    );
    assert_eq!(unchanged["description"], json!("second-writer"));
    assert_eq!(unchanged["power_port_id"], json!(port_visible.to_string()));

    // A new, unreadable Power port is refused and the stored reference is
    // untouched.
    let (status, refused) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{POWER_OUTLETS}/{row_update}"),
        Some(json!({"power_port_id": port_hidden.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a new unreadable reference is refused: {refused}"
    );
    assert_eq!(
        outlet_power_port(&pool, row_update).await?,
        Some(port_visible),
        "the refused reference change stored nothing"
    );

    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{POWER_OUTLETS}/{}", Uuid::now_v7()),
        Some(json!({"name": "missing"})),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "a missing row is a 404");

    // A caller without Update is refused and stores nothing.
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "PUT",
        &format!("{POWER_OUTLETS}/{row_update}"),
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

    // Delete is its own decision; a missing row keeps the idempotent 204. No table
    // references `dcim_poweroutlet` (an outlet is the child of a power port, never
    // its parent), so the guard has no inbound blocker for this family: the
    // blocked-delete contract is exercised from the power-port side in
    // `integration_inventory_power_port_policies`.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{POWER_OUTLETS}/{row_delete}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "a delete with a referenced parent row proceeds"
    );
    assert_eq!(outlet_count_id(&pool, row_delete).await?, 0);
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{POWER_OUTLETS}/{row_delete}"),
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
        &format!("{POWER_OUTLETS}/{row_update}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");
    assert_eq!(outlet_count_id(&pool, row_update).await?, 1);

    // An active personal token narrowed while it really waits on the owning
    // graph lock: the current decision refuses and nothing is stored.
    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 pow wait token {suffix}"),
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
        .uri(format!("{POWER_OUTLETS}/{row_update}"))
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
async fn power_outlets_bulk_partial_success_and_no_write() -> TestResult {
    let harness = isolated_app::harness("pip368_power_outlet_b", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_visible, _) = common::seed_device(&pool, &format!("p368pob-{suffix}-v")).await?;
    let (device_hidden, _) = common::seed_device(&pool, &format!("p368pob-{suffix}-h")).await?;
    let module_visible = seed_module(&pool, device_visible, &format!("p368pob-{suffix}")).await?;
    let port_visible =
        seed_power_port(&pool, device_visible, &format!("p368pob-{suffix}-p1")).await?;
    let port_hidden =
        seed_power_port(&pool, device_visible, &format!("p368pob-{suffix}-p2")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-pob").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 pob actions {writer}"),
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
            &format!("pip368 pob refs {writer}"),
            &[device_visible, module_visible, port_visible],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-pob-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;

    // One refused item (an unreadable Device), one refused reference (an
    // unreadable Power port) and one real constraint failure (the duplicated
    // `(device_id, name)` of an earlier item) roll back alone while the allowed
    // items commit.
    let bulk_prefix = format!("pip368bulk_power_outlet-{suffix}");
    let bulk_ok_1 = format!("{bulk_prefix}-1");
    let bulk_conflict = bulk_ok_1.clone();
    let bulk_denied = format!("{bulk_prefix}-denied");
    let bulk_bad_port = format!("{bulk_prefix}-bad-port");
    let bulk_ok_2 = format!("{bulk_prefix}-2");
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{POWER_OUTLETS}/bulk"),
        Some(json!({
            "items": [
                {"device_id": device_visible.to_string(), "name": bulk_ok_1},
                {"device_id": device_visible.to_string(), "name": bulk_conflict},
                {"device_id": device_hidden.to_string(), "name": bulk_denied},
                {"device_id": device_visible.to_string(),
                 "power_port_id": port_hidden.to_string(), "name": bulk_bad_port},
                {"device_id": device_visible.to_string(),
                 "module_id": module_visible.to_string(),
                 "power_port_id": port_visible.to_string(), "name": bulk_ok_2,
                 "feed_leg": "L2"},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(2));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(3));
    let created = bulk["created"].as_array().ok_or("created array")?;
    for item in created {
        assert_eq!(response_keys(item), sorted_keys());
    }
    assert_eq!(outlet_count_named(&pool, &bulk_ok_1).await?, 1);
    assert_eq!(outlet_count_named(&pool, &bulk_ok_2).await?, 1);
    assert_eq!(
        outlet_count_named(&pool, &bulk_denied).await?,
        0,
        "a refused item leaves no partial row"
    );
    assert_eq!(
        outlet_count_named(&pool, &bulk_bad_port).await?,
        0,
        "a refused reference leaves no partial row"
    );
    assert_eq!(
        outlet_count_prefix(&pool, &bulk_prefix).await?,
        2,
        "only the two allowed items persisted"
    );

    // A caller without Create writes no row: the batch keeps its per-item
    // envelope instead of answering a collection status.
    let no_create_prefix = format!("pip368nobulk_power_outlet-{suffix}");
    let (status, no_create_bulk) = request(
        &harness.app,
        &outsider_cookie,
        "POST",
        &format!("{POWER_OUTLETS}/bulk"),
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
        outlet_count_prefix(&pool, &no_create_prefix).await?,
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
            "name": format!("pip368 pob bulk token {suffix}"),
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
    let narrowed_prefix = format!("pip368narrowbulk_power_outlet-{suffix}");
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
        .uri(format!("{POWER_OUTLETS}/bulk"))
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
        outlet_count_prefix(&pool, &narrowed_prefix).await?,
        0,
        "the narrowed batch committed no row"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The earlier items of a batch complete their own replay before a later item
/// waits on its reference lock. The batch re-decides every inserted candidate
/// immediately before the owning commit: a policy or token authority narrowed
/// during that wait must roll the whole transaction back.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn power_outlets_bulk_replays_earlier_candidates_before_commit() -> TestResult {
    let harness = isolated_app::harness("pip368_power_outlet_late", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, _) = common::seed_device(&pool, &format!("p368polate-{suffix}-a")).await?;
    let (device_b, _) = common::seed_device(&pool, &format!("p368polate-{suffix}-b")).await?;
    let port_a = seed_power_port(&pool, device_a, &format!("p368polate-{suffix}-pa")).await?;
    let port_b = seed_power_port(&pool, device_b, &format!("p368polate-{suffix}-pb")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-polte").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 polte create {writer}"),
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
            &format!("pip368 polte refs {writer}"),
            &[device_a, device_b, port_a, port_b],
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
            "name": format!("pip368 polte token {suffix}"),
            "scopes": [
                {"action": "create", "resource_type": "inventory"},
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{device_a}")},
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{device_b}")},
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{port_a}")},
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{port_b}")},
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

    let prefix = format!("p368polate-{suffix}");
    let first = format!("{prefix}-1");
    let second = format!("{prefix}-2");

    // Hold power port B so the second item blocks on its reference `FOR SHARE`
    // after the first item's insert already happened.
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT id FROM dcim_powerport WHERE id = $1 FOR UPDATE")
        .bind(port_b)
        .fetch_one(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;

    let pending_body = json!({"items": [
        {"device_id": device_a.to_string(), "name": first,
         "power_port_id": port_a.to_string()},
        {"device_id": device_b.to_string(), "name": second,
         "power_port_id": port_b.to_string()},
    ]})
    .to_string();
    let pending = axum::http::Request::builder()
        .method("POST")
        .uri(format!("{POWER_OUTLETS}/bulk"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(axum::body::Body::from(pending_body))
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let app: Router = harness.app.clone();
    let waiting = tokio::spawn(async move { app.oneshot(pending).await });

    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            sqlx::query("SELECT pg_stat_clear_snapshot()")
                .execute(&mut *holder)
                .await?;
            let pid: Option<i32> = sqlx::query_scalar(
                "SELECT a.pid FROM pg_stat_activity a \
                 WHERE a.state = 'active' AND a.wait_event_type = 'Lock' \
                   AND a.query LIKE '%FROM dcim_powerport t%FOR SHARE%' \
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
                       AND l.relation = 'dcim_poweroutlet'::regclass)",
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

    // Remove only the active token's device-A read. The second item's device-B
    // and power-port references still pass, so the denial is attributable to the
    // already-inserted first item's batch replay.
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
        outlet_count_prefix(&pool, &prefix).await?,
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
