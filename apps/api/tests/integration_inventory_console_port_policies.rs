//! PIP-368: console ports and console server ports (`dcim.consoleport`,
//! `dcim.consoleserverport`) are read through the caller's typed Inventory row
//! predicate and written through the transaction-bound mutation port.
//!
//! Both classes are registered coarse public types: the closed projection is the
//! `object_type` discriminator plus the row identity. Neither response exposes a
//! Device or Module name, so a reference needs only its coarse Inventory `Read`
//! and no connection-target ceiling or label masking exists here.
//!
//! Writers take the canonical `MutationAccess` decision on the writer's own
//! transaction: candidate Create plus the newly attached Device and Module Reads,
//! locked Update/Delete, a post-replay stored echo, and the batch/savepoint bulk
//! contract. The update payload has no host or module field.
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

const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// The two component-instance families share one contract. `table` is a trusted
/// compile-time constant selected from this list, never caller input.
#[derive(Clone, Copy)]
struct Family {
    path: &'static str,
    table: &'static str,
    name_label: &'static str,
}

const CONSOLE_PORTS: Family = Family {
    path: "/api/v1/inventory/console-ports",
    table: "dcim_consoleport",
    name_label: "console_port",
};

const CONSOLE_SERVER_PORTS: Family = Family {
    path: "/api/v1/inventory/console-server-ports",
    table: "dcim_consoleserverport",
    name_label: "console_server_port",
};

const FAMILIES: [Family; 2] = [CONSOLE_PORTS, CONSOLE_SERVER_PORTS];

/// `family.table` is one of the trusted constants above, never request input, so
/// the audited dynamic SQL is safe.
fn family_sql(sql: String) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(sql)
}

/// The exact single-object payload: structural ids, the stored row columns and
/// the structural cable id. There is no label, no custom fields and no owner.
const PORT_KEYS: [&str; 10] = [
    "cable_id",
    "description",
    "device_id",
    "id",
    "label",
    "mark_connected",
    "module_id",
    "name",
    "speed",
    "type_",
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

/// A real component-instance row with a stored custom-field document the public
/// payload can never touch.
#[allow(clippy::too_many_arguments)]
async fn seed_port(
    pool: &PgPool,
    family: Family,
    device: Uuid,
    module: Option<Uuid>,
    name: &str,
    type_: Option<&str>,
    speed: Option<i32>,
    mark_connected: bool,
    document: &Value,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let sql = format!(
        "INSERT INTO {} \
         (id, custom_field_data, device_id, module_id, name, label, description, type, speed, mark_connected, tags) \
         VALUES ($1, $2::jsonb, $3, $4, $5, '', '', $6, $7, $8, ARRAY[]::text[])",
        family.table
    );
    sqlx::query(family_sql(sql))
        .bind(id)
        .bind(document.to_string())
        .bind(device)
        .bind(module)
        .bind(name)
        .bind(type_)
        .bind(speed)
        .bind(mark_connected)
        .execute(pool)
        .await?;
    Ok(id)
}

async fn port_count_named(pool: &PgPool, family: Family, name: &str) -> TestResult<i64> {
    let sql = format!("SELECT count(*) FROM {} WHERE name = $1", family.table);
    Ok(sqlx::query_scalar(family_sql(sql))
        .bind(name)
        .fetch_one(pool)
        .await?)
}

async fn port_count_prefix(pool: &PgPool, family: Family, prefix: &str) -> TestResult<i64> {
    let sql = format!("SELECT count(*) FROM {} WHERE name LIKE $1", family.table);
    Ok(sqlx::query_scalar(family_sql(sql))
        .bind(format!("{prefix}%"))
        .fetch_one(pool)
        .await?)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn console_port_families_read_scope_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_cport_r", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, _) = common::seed_device(&pool, &format!("p368cpr-{suffix}-a")).await?;
    let (device_b, _) = common::seed_device(&pool, &format!("p368cpr-{suffix}-b")).await?;
    let module_a = seed_module(&pool, device_a, &format!("p368cpr-{suffix}")).await?;

    let mut rows: Vec<(Family, Uuid, Uuid, Uuid, String)> = Vec::new();
    for family in FAMILIES {
        let namespace = format!("pip368{}-{suffix}", family.name_label);
        let row_a = seed_port(
            &pool,
            family,
            device_a,
            Some(module_a),
            &format!("{namespace}-a"),
            Some("rj45"),
            Some(9600),
            false,
            &json!({"pip368": "keep-me"}),
        )
        .await?;
        let row_b = seed_port(
            &pool,
            family,
            device_b,
            None,
            &format!("{namespace}-b"),
            Some("usb"),
            Some(115200),
            true,
            &json!({}),
        )
        .await?;
        let row_hidden = seed_port(
            &pool,
            family,
            device_a,
            None,
            &format!("{namespace}-hidden"),
            None,
            None,
            false,
            &json!({}),
        )
        .await?;
        rows.push((family, row_a, row_b, row_hidden, namespace));
    }

    let all_rows: Vec<Uuid> = rows.iter().flat_map(|(_, a, b, _, _)| [*a, *b]).collect();
    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-cpr").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(reader, &format!("pip368 cpr rows {reader}"), &all_rows),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    for (family, row_a, row_b, row_hidden, namespace) in &rows {
        // Scoped page and total.
        let (status, page) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=100", family.path),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            total(&page),
            2,
            "{}: only the granted rows count: {page}",
            family.name_label
        );
        let mut ids = item_ids(&page);
        ids.sort();
        let mut expected = vec![row_a.to_string(), row_b.to_string()];
        expected.sort();
        assert_eq!(ids, expected);
        assert!(
            !item_ids(&page)
                .iter()
                .any(|id| id == &row_hidden.to_string()),
            "{}: a row outside the predicate is absent",
            family.name_label
        );

        // Search stays inside the visible set and covers only port columns.
        let (status, searched) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=100&search={namespace}", family.path),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            total(&searched),
            2,
            "{}: a hidden row is not searchable: {searched}",
            family.name_label
        );

        // Filters stay inside the same visible set.
        let (status, by_device) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=100&device_id={device_a}", family.path),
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
            &format!("{}?limit=100&module_id={module_a}", family.path),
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
            &format!("{}?limit=100&type=rj45", family.path),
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
            &format!("{}?limit=100&mark_connected=true", family.path),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(total(&by_connected), 1);
        assert_eq!(item_ids(&by_connected), vec![row_b.to_string()]);

        // Ordering and pagination share the visible set and its total.
        let (status, first_page) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=1&offset=0&sort=name&order=asc", family.path),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(item_ids(&first_page), vec![row_a.to_string()]);
        let (status, second_page) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=1&offset=1&sort=name&order=asc", family.path),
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
            &format!("{}?limit=2&offset=2&sort=name&order=asc", family.path),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(empty_page["items"].as_array().map(Vec::len), Some(0));
        assert_eq!(
            total(&empty_page),
            2,
            "{}: the empty-offset fallback keeps the scoped total: {empty_page}",
            family.name_label
        );

        // Detail: exact payload shape, the stored columns and structural ids.
        let (status, detail) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}/{}", family.path, row_a),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let mut expected_keys = PORT_KEYS.map(str::to_string).to_vec();
        expected_keys.sort();
        assert_eq!(response_keys(&detail), expected_keys);
        assert_eq!(detail["device_id"], json!(device_a.to_string()));
        assert_eq!(detail["module_id"], json!(module_a.to_string()));
        assert_eq!(detail["type_"], json!("rj45"));
        assert_eq!(detail["speed"], json!(9600));
        assert_eq!(detail["mark_connected"], json!(false));
        assert_eq!(detail["cable_id"], Value::Null);
        assert_eq!(detail["label"], json!(""));
        assert_eq!(detail["description"], json!(""));
        let (status, _) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}/{}", family.path, row_hidden),
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{}: a hidden row is indistinguishable from a missing one",
            family.name_label
        );
    }

    // No applicable read grant is a refusal on both families; a granted-but-empty
    // scope is an empty page, not a 403.
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-cpr-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{}?limit=10", CONSOLE_PORTS.path),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{}/{}", CONSOLE_SERVER_PORTS.path, rows[1].1),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-cpr-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 cpr empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    for (family, row_a, _, _, _) in &rows {
        let (status, empty_page) = request(
            &harness.app,
            &empty_cookie,
            "GET",
            &format!("{}?limit=10", family.path),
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
            &format!("{}/{}", family.path, row_a),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    // A personal token narrows the rows of its active scopes.
    for (family, row_a, row_b, _, _) in &rows {
        let (status, token_body) = request(
            &harness.app,
            &reader_cookie,
            "POST",
            "/api/v1/user/settings/api-tokens",
            Some(json!({
                "name": format!("pip368 cpr token {} {suffix}", family.name_label),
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
            &format!("{}?limit=100", family.path),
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
            &format!("{}/{}", family.path, row_b),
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
    }

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn console_port_families_writer_authority_echo_and_bulk() -> TestResult {
    let harness = isolated_app::harness("pip368_cport_w", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_visible, _) = common::seed_device(&pool, &format!("p368cpw-{suffix}-v")).await?;
    let (device_hidden, _) = common::seed_device(&pool, &format!("p368cpw-{suffix}-h")).await?;
    let module_visible = seed_module(&pool, device_visible, &format!("p368cpw-{suffix}")).await?;
    let module_hidden = seed_module(&pool, device_visible, &format!("p368cpw-{suffix}-h")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-cpw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 cpw actions {writer}"),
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
            &format!("pip368 cpw refs {writer}"),
            &[device_visible, module_visible],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-cpw-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;

    let mut per_family: Vec<(Family, Uuid, Uuid, String)> = Vec::new();
    for family in FAMILIES {
        let namespace = format!("pip368w{}-{suffix}", family.name_label);
        let row_update = seed_port(
            &pool,
            family,
            device_visible,
            Some(module_visible),
            &format!("{namespace}-upd"),
            None,
            None,
            false,
            &json!({"pip368": "keep-me"}),
        )
        .await?;
        let row_delete = seed_port(
            &pool,
            family,
            device_visible,
            None,
            &format!("{namespace}-del"),
            None,
            None,
            false,
            &json!({}),
        )
        .await?;
        per_family.push((family, row_update, row_delete, namespace));
    }

    for (family, row_update, row_delete, namespace) in &per_family {
        // Required Device and Module: an unreadable reference refuses the create
        // and stores nothing.
        let hidden_device_name = format!("{namespace}-hidden-device");
        let (status, _) = request(
            &harness.app,
            &writer_cookie,
            "POST",
            family.path,
            Some(json!({
                "device_id": device_hidden.to_string(),
                "name": hidden_device_name,
            })),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{}: an unreadable Device refuses the create",
            family.name_label
        );
        assert_eq!(
            port_count_named(&pool, *family, &hidden_device_name).await?,
            0
        );

        let hidden_module_name = format!("{namespace}-hidden-module");
        let (status, _) = request(
            &harness.app,
            &writer_cookie,
            "POST",
            family.path,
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
            "{}: an unreadable Module refuses the create",
            family.name_label
        );
        assert_eq!(
            port_count_named(&pool, *family, &hidden_module_name).await?,
            0
        );

        // Authorized create: the stored echo and no extra fields.
        let created_name = format!("{namespace}-new");
        let (status, created) = request(
            &harness.app,
            &writer_cookie,
            "POST",
            family.path,
            Some(json!({
                "device_id": device_visible.to_string(),
                "module_id": module_visible.to_string(),
                "name": created_name,
                "label": "",
                "description": "created",
                "speed": 9600,
                "mark_connected": true,
            })),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{}: authorized create: {created}",
            family.name_label
        );
        assert_eq!(created["device_id"], json!(device_visible.to_string()));
        assert_eq!(created["module_id"], json!(module_visible.to_string()));
        assert_eq!(created["description"], json!("created"));
        assert_eq!(created["speed"], json!(9600));
        assert_eq!(created["mark_connected"], json!(true));
        assert_eq!(created["cable_id"], Value::Null);
        let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
        let stored_document: Value = sqlx::query_scalar(family_sql(format!(
            "SELECT custom_field_data FROM {} WHERE id = $1",
            family.table
        )))
        .bind(created_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            stored_document,
            json!({}),
            "{}: the public payload writes no custom fields",
            family.name_label
        );
        let stored_mark: bool = sqlx::query_scalar(family_sql(format!(
            "SELECT mark_connected FROM {} WHERE id = $1",
            family.table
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
            &format!("{}/{}", family.path, created_id),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            detail, created,
            "{}: the writer echo equals the stored detail",
            family.name_label
        );

        // Update needs its own action only and echoes the stored row.
        let renamed = format!("{namespace}-renamed");
        let (status, updated) = request(
            &harness.app,
            &writer_cookie,
            "PUT",
            &format!("{}/{}", family.path, row_update),
            Some(json!({
                "name": renamed,
                "label": "renamed-label",
                "description": "renamed-description",
                "type_": "rj45",
                "speed": 19200,
                "mark_connected": true,
            })),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "{}: mutation-only update: {updated}",
            family.name_label
        );
        assert_eq!(updated["name"], json!(renamed.as_str()));
        assert_eq!(updated["label"], json!("renamed-label"));
        assert_eq!(updated["description"], json!("renamed-description"));
        assert_eq!(updated["type_"], json!("rj45"));
        assert_eq!(updated["speed"], json!(19200));
        assert_eq!(updated["mark_connected"], json!(true));
        let (status, detail) = request(
            &harness.app,
            &harness.cookie,
            "GET",
            &format!("{}/{}", family.path, row_update),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            detail, updated,
            "{}: the update echo equals the stored detail",
            family.name_label
        );
        let stored_document: Value = sqlx::query_scalar(family_sql(format!(
            "SELECT custom_field_data FROM {} WHERE id = $1",
            family.table
        )))
        .bind(row_update)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            stored_document,
            json!({"pip368": "keep-me"}),
            "{}: an update never rewrites the stored custom fields",
            family.name_label
        );
        let stored_host: (Uuid, Option<Uuid>) = sqlx::query_as(family_sql(format!(
            "SELECT device_id, module_id FROM {} WHERE id = $1",
            family.table
        )))
        .bind(row_update)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            stored_host,
            (device_visible, Some(module_visible)),
            "{}: an update cannot move the host or module",
            family.name_label
        );
        let (status, _) = request(
            &harness.app,
            &writer_cookie,
            "PUT",
            &format!("{}/{}", family.path, Uuid::now_v7()),
            Some(json!({"name": "missing"})),
        )
        .await?;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Delete is its own decision; a missing row keeps the idempotent 204.
        let (status, _) = request(
            &harness.app,
            &writer_cookie,
            "DELETE",
            &format!("{}/{}", family.path, row_delete),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
        let remaining: i64 = sqlx::query_scalar(family_sql(format!(
            "SELECT count(*) FROM {} WHERE id = $1",
            family.table
        )))
        .bind(row_delete)
        .fetch_one(&pool)
        .await?;
        assert_eq!(remaining, 0, "the stored row is removed");
        let (status, _) = request(
            &harness.app,
            &writer_cookie,
            "DELETE",
            &format!("{}/{}", family.path, row_delete),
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
            &format!("{}/{}", family.path, row_update),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");

        // Bulk create keeps the batch/savepoint contract: one refused item and one
        // real constraint failure roll back alone while the allowed items commit.
        let bulk_prefix = format!("pip368bulk{}-{suffix}", family.name_label);
        let bulk_ok_1 = format!("{bulk_prefix}-1");
        let bulk_too_long = format!("{bulk_prefix}-{}", "x".repeat(64));
        let bulk_denied = format!("{bulk_prefix}-denied");
        let bulk_ok_2 = format!("{bulk_prefix}-2");
        let (status, bulk) = request(
            &harness.app,
            &writer_cookie,
            "POST",
            &format!("{}/bulk", family.path),
            Some(json!({
                "items": [
                    {"device_id": device_visible.to_string(), "name": bulk_ok_1},
                    {"device_id": device_visible.to_string(), "name": bulk_too_long},
                    {"device_id": device_hidden.to_string(), "name": bulk_denied},
                    {"device_id": device_visible.to_string(),
                     "module_id": module_visible.to_string(), "name": bulk_ok_2},
                ],
            })),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "{}: bulk result: {bulk}",
            family.name_label
        );
        assert_eq!(bulk["created"].as_array().map(Vec::len), Some(2));
        assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(2));
        assert_eq!(port_count_named(&pool, *family, &bulk_ok_1).await?, 1);
        assert_eq!(port_count_named(&pool, *family, &bulk_ok_2).await?, 1);
        assert_eq!(
            port_count_named(&pool, *family, &bulk_denied).await?,
            0,
            "a refused item leaves no partial row"
        );
        assert_eq!(
            port_count_prefix(&pool, *family, &bulk_prefix).await?,
            2,
            "only the two allowed items persisted"
        );

        // A caller without Create writes no row; the envelope stays per-item.
        let no_create_item = format!("{namespace}-no-create");
        let (status, no_create_bulk) = request(
            &harness.app,
            &outsider_cookie,
            "POST",
            &format!("{}/bulk", family.path),
            Some(json!({
                "items": [
                    {"device_id": device_visible.to_string(), "name": no_create_item},
                ],
            })),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "{}: the batch keeps its per-item envelope: {no_create_bulk}",
            family.name_label
        );
        assert_eq!(no_create_bulk["created"].as_array().map(Vec::len), Some(0));
        assert_eq!(no_create_bulk["errors"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            port_count_named(&pool, *family, &no_create_item).await?,
            0,
            "a no-Create bulk caller writes no row"
        );

        // An active personal token narrowed while it really waits on the owning
        // graph lock: the current decision refuses and nothing is stored.
        let (status, token_body) = request(
            &harness.app,
            &writer_cookie,
            "POST",
            "/api/v1/user/settings/api-tokens",
            Some(json!({
                "name": format!("pip368 cpw wait token {} {suffix}", family.name_label),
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
        let waiting_token_id =
            Uuid::parse_str(waiting_bearer.split('_').nth(1).ok_or("token id")?)?;
        let name_before: String = sqlx::query_scalar(family_sql(format!(
            "SELECT name FROM {} WHERE id = $1",
            family.table
        )))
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
            .uri(format!("{}/{}", family.path, row_update))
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
        let response =
            match tokio::time::timeout(std::time::Duration::from_secs(20), waiting).await?? {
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
            "{}: the active token lost Update and is refused",
            family.name_label
        );
        assert_eq!(
            denial["code"],
            json!("TOKEN_SCOPE_DENIED"),
            "the canonical scope denial, not an auth or validation failure"
        );
        let stored_description: String = sqlx::query_scalar(family_sql(format!(
            "SELECT description FROM {} WHERE id = $1",
            family.table
        )))
        .bind(row_update)
        .fetch_one(&pool)
        .await?;
        assert!(
            !stored_description.starts_with("must-not-persist"),
            "the denied write stored nothing"
        );
        let name_after: String = sqlx::query_scalar(family_sql(format!(
            "SELECT name FROM {} WHERE id = $1",
            family.table
        )))
        .bind(row_update)
        .fetch_one(&pool)
        .await?;
        assert_eq!(name_after, name_before, "the denied write stored nothing");
    }

    isolated_app::shutdown(harness).await?;
    Ok(())
}
