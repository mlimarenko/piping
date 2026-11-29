//! PIP-368: module bays, modules and module bay templates (`dcim.modulebay`,
//! `dcim.module`, `dcim.modulebaytemplate`) are read through the caller's typed
//! Inventory row predicate and written through the transaction-bound mutation
//! port.
//!
//! All three classes are registered coarse public types: the closed projection is
//! the `object_type` discriminator plus the row identity. The module payload keeps
//! structural ids only, so a reference needs its coarse Inventory `Read` and no
//! label projection exists here.
//!
//! Writers take the canonical `MutationAccess` decision on the writer's own
//! transaction: candidate Create plus the newly attached references, locked
//! Update/Delete, a post-replay stored echo, and the batch/savepoint bulk
//! contract. A supplied `module_bay_types` array equal to the locked preimage is
//! not a change and re-reads nothing.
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
const MODULE_BAYS: &str = "/api/v1/inventory/module-bays";
const MODULES: &str = "/api/v1/inventory/modules";
const TEMPLATES: &str = "/api/v1/inventory/module-bay-templates";

/// The exact single-object payloads. There is no label projection, no custom
/// field and no owner.
const MODULE_BAY_KEYS: [&str; 13] = [
    "description",
    "device_id",
    "enabled",
    "id",
    "installed_module",
    "is_module_compatible",
    "label",
    "module_bay_types",
    "module_id",
    "name",
    "occupied",
    "parent_id",
    "position",
];
const MODULE_KEYS: [&str; 11] = [
    "asset_tag",
    "description",
    "device_id",
    "id",
    "is_bay_compatible",
    "module_bay_id",
    "module_bay_name",
    "module_type_id",
    "module_type_name",
    "serial",
    "status",
];
const TEMPLATE_KEYS: [&str; 9] = [
    "description",
    "device_type_id",
    "enabled",
    "id",
    "label",
    "module_bay_types",
    "module_type_id",
    "name",
    "position",
];
const LIST_KEYS: [&str; 4] = ["items", "limit", "offset", "total"];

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

fn expected_keys<const N: usize>(keys: [&str; N]) -> Vec<String> {
    let mut keys = keys.map(str::to_string).to_vec();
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

async fn seed_manufacturer(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-mfr-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_manufacturer (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_module_type(pool: &PgPool, manufacturer: Uuid, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_moduletype \
         (id, custom_field_data, model, part_number, comments, manufacturer_id, description, module_count) \
         VALUES ($1, '{}'::jsonb, $2, '', '', $3, '', 0)",
    )
    .bind(id)
    .bind(format!("{prefix}-mt-{}", unique_suffix()))
    .bind(manufacturer)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_device_type(pool: &PgPool, manufacturer: Uuid, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let model = format!("{prefix}-dt-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_devicetype \
         (id, model, slug, part_number, u_height, is_full_depth, front_image, rear_image, comments, \
          manufacturer_id, description, console_port_template_count, console_server_port_template_count, \
          power_port_template_count, power_outlet_template_count, interface_template_count, \
          front_port_template_count, rear_port_template_count, device_bay_template_count, \
          module_bay_template_count, inventory_item_template_count, exclude_from_utilization, \
          device_count, custom_field_data) \
         VALUES ($1,$2,$2,'',1,true,'','','',$3,'',0,0,0,0,0,0,0,0,0,0,false,0,'{}')",
    )
    .bind(id)
    .bind(model)
    .bind(manufacturer)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_bay_type(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-bt-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_modulebaytype (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real native Tag. Stored tag ids must be canonical UUID strings of existing
/// tags; the production membership guard is not bypassed by the fixture.
async fn seed_tag(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-tag-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO inventory_tag (id, name, slug, color, description, weight) \
         VALUES ($1, $2, $3, '9e9e9e', '', 0)",
    )
    .bind(id)
    .bind(&name)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real module bay with a stored custom-field document and stored tags the
/// public payload can never carry.
async fn seed_bay(
    pool: &PgPool,
    device: Uuid,
    module_id: Option<Uuid>,
    name: &str,
    document: &Value,
    tags: &[&str],
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let tags: Vec<String> = tags.iter().map(|tag| (*tag).to_string()).collect();
    sqlx::query(
        "INSERT INTO dcim_modulebay \
         (id, custom_field_data, device_id, module_id, name, label, \"position\", description, \
          level, lft, rght, tree_id, enabled, tags) \
         VALUES ($1,$2::jsonb,$3,$4,$5,'','','',0,1,2,1,true,$6)",
    )
    .bind(id)
    .bind(document.to_string())
    .bind(device)
    .bind(module_id)
    .bind(name)
    .bind(&tags)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_bay_types(pool: &PgPool, bay: Uuid, categories: &[Uuid]) -> TestResult<()> {
    for category in categories {
        sqlx::query(
            "INSERT INTO dcim_modulebay_module_bay_types (modulebay_id, modulebaytype_id) \
             VALUES ($1,$2)",
        )
        .bind(bay)
        .bind(category)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// A real module installed in a bay of the same device.
async fn seed_installed_module(
    pool: &PgPool,
    device: Uuid,
    bay: Uuid,
    module_type: Uuid,
    serial: &str,
    document: &Value,
    tags: &[&str],
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let tags: Vec<String> = tags.iter().map(|tag| (*tag).to_string()).collect();
    sqlx::query(
        "INSERT INTO dcim_module \
         (id, custom_field_data, serial, asset_tag, comments, device_id, module_bay_id, \
          module_type_id, description, status, tags) \
         VALUES ($1,$2::jsonb,$3,NULL,'',$4,$5,$6,'','active',$7)",
    )
    .bind(id)
    .bind(document.to_string())
    .bind(serial)
    .bind(device)
    .bind(bay)
    .bind(module_type)
    .bind(&tags)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_template(
    pool: &PgPool,
    device_type_id: Option<Uuid>,
    module_type_id: Option<Uuid>,
    name: &str,
    categories: &[Uuid],
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_modulebaytemplate \
         (id, name, label, \"position\", enabled, description, device_type_id, module_type_id) \
         VALUES ($1,$2,'','',true,'',$3,$4)",
    )
    .bind(id)
    .bind(name)
    .bind(device_type_id)
    .bind(module_type_id)
    .execute(pool)
    .await?;
    for category in categories {
        sqlx::query(
            "INSERT INTO dcim_modulebaytemplate_module_bay_types \
             (modulebaytemplate_id, modulebaytype_id) VALUES ($1,$2)",
        )
        .bind(id)
        .bind(category)
        .execute(pool)
        .await?;
    }
    Ok(id)
}

/// `table` is one of the trusted compile-time constants in this file, never
/// request input, so the audited dynamic SQL is safe.
fn family_sql(sql: String) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(sql)
}

async fn count_named(pool: &PgPool, table: &'static str, name: &str) -> TestResult<i64> {
    let sql = format!("SELECT count(*) FROM {table} WHERE name = $1");
    Ok(sqlx::query_scalar(family_sql(sql))
        .bind(name)
        .fetch_one(pool)
        .await?)
}

async fn bay_type_edges(pool: &PgPool, bay: Uuid) -> TestResult<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT modulebaytype_id FROM dcim_modulebay_module_bay_types \
         WHERE modulebay_id = $1 ORDER BY modulebaytype_id",
    )
    .bind(bay)
    .fetch_all(pool)
    .await?)
}

async fn stored_document(pool: &PgPool, table: &'static str, id: Uuid) -> TestResult<Value> {
    let sql = format!("SELECT custom_field_data FROM {table} WHERE id = $1");
    Ok(sqlx::query_scalar(family_sql(sql))
        .bind(id)
        .fetch_one(pool)
        .await?)
}

async fn stored_tags(pool: &PgPool, table: &'static str, id: Uuid) -> TestResult<Vec<String>> {
    let sql = format!("SELECT tags FROM {table} WHERE id = $1");
    Ok(sqlx::query_scalar(family_sql(sql))
        .bind(id)
        .fetch_one(pool)
        .await?)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn module_instance_read_scope_search_filter_sort_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_modinstance", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, _) = common::seed_device(&pool, &format!("p368mi-{suffix}-a")).await?;
    let (device_b, _) = common::seed_device(&pool, &format!("p368mi-{suffix}-b")).await?;
    let manufacturer = seed_manufacturer(&pool, &format!("p368mi-{suffix}")).await?;
    let module_type = seed_module_type(&pool, manufacturer, &format!("p368mi-{suffix}")).await?;
    let module_type_hidden =
        seed_module_type(&pool, manufacturer, &format!("p368mi-{suffix}-hidden")).await?;
    let device_type = seed_device_type(&pool, manufacturer, &format!("p368mi-{suffix}")).await?;
    let device_type_hidden =
        seed_device_type(&pool, manufacturer, &format!("p368mi-{suffix}-hidden")).await?;

    let bay_namespace = format!("pip368mibay-{suffix}");
    let bay_a = seed_bay(
        &pool,
        device_a,
        None,
        &format!("{bay_namespace}-a"),
        &json!({}),
        &[],
    )
    .await?;
    let bay_b = seed_bay(
        &pool,
        device_a,
        None,
        &format!("{bay_namespace}-b"),
        &json!({}),
        &[],
    )
    .await?;
    let bay_c = seed_bay(
        &pool,
        device_b,
        None,
        &format!("{bay_namespace}-c"),
        &json!({}),
        &[],
    )
    .await?;
    let bay_hidden = seed_bay(
        &pool,
        device_a,
        None,
        &format!("{bay_namespace}-hidden"),
        &json!({}),
        &[],
    )
    .await?;

    let module_namespace = format!("pip368mimod-{suffix}");
    let module_a = seed_installed_module(
        &pool,
        device_a,
        bay_a,
        module_type,
        &format!("{module_namespace}-a"),
        &json!({}),
        &[],
    )
    .await?;
    let module_b = seed_installed_module(
        &pool,
        device_a,
        bay_b,
        module_type,
        &format!("{module_namespace}-b"),
        &json!({}),
        &[],
    )
    .await?;
    let module_c = seed_installed_module(
        &pool,
        device_b,
        bay_c,
        module_type,
        &format!("{module_namespace}-c"),
        &json!({}),
        &[],
    )
    .await?;
    let module_hidden = seed_installed_module(
        &pool,
        device_a,
        bay_hidden,
        module_type_hidden,
        &format!("{module_namespace}-hidden"),
        &json!({}),
        &[],
    )
    .await?;

    let template_namespace = format!("pip368mitpl-{suffix}");
    let template_a = seed_template(
        &pool,
        Some(device_type),
        None,
        &format!("{template_namespace}-a"),
        &[],
    )
    .await?;
    let template_b = seed_template(
        &pool,
        Some(device_type),
        None,
        &format!("{template_namespace}-b"),
        &[],
    )
    .await?;
    let template_c = seed_template(
        &pool,
        Some(device_type),
        None,
        &format!("{template_namespace}-c"),
        &[],
    )
    .await?;
    let template_hidden = seed_template(
        &pool,
        Some(device_type_hidden),
        None,
        &format!("{template_namespace}-hidden"),
        &[],
    )
    .await?;

    let granted_ids = [
        bay_a, bay_b, bay_c, module_a, module_b, module_c, template_a, template_b, template_c,
    ];
    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-mi-read").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(reader, &format!("pip368 mi rows {reader}"), &granted_ids),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    let bay_ids = || vec![bay_a.to_string(), bay_b.to_string(), bay_c.to_string()];
    let module_ids = || {
        vec![
            module_a.to_string(),
            module_b.to_string(),
            module_c.to_string(),
        ]
    };
    let template_ids = || {
        vec![
            template_a.to_string(),
            template_b.to_string(),
            template_c.to_string(),
        ]
    };

    // ---- module bays ---------------------------------------------------------
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MODULE_BAYS}?limit=100&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(expected_keys(LIST_KEYS), response_keys(&page));
    assert_eq!(total(&page), 3, "only the granted bays count: {page}");
    assert_eq!(item_ids(&page), bay_ids());
    assert!(
        !item_ids(&page).contains(&bay_hidden.to_string()),
        "a bay outside the predicate is absent"
    );

    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MODULE_BAYS}?limit=100&search={bay_namespace}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&searched), 3, "a hidden bay is not searchable");

    let (status, by_device) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MODULE_BAYS}?limit=100&device_id={device_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_device), 2);
    assert_eq!(
        item_ids(&by_device),
        vec![bay_a.to_string(), bay_b.to_string()]
    );

    let (status, first) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MODULE_BAYS}?limit=1&offset=0&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&first), vec![bay_a.to_string()]);
    let (status, empty_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MODULE_BAYS}?limit=3&offset=3&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty_page["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        total(&empty_page),
        3,
        "the empty-offset fallback keeps the scoped total"
    );

    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MODULE_BAYS}/{bay_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response_keys(&detail), expected_keys(MODULE_BAY_KEYS));
    assert_eq!(detail["device_id"], json!(device_a.to_string()));
    assert_eq!(detail["module_id"], Value::Null);
    assert_eq!(detail["parent_id"], Value::Null);
    assert_eq!(detail["enabled"], json!(true));
    assert_eq!(detail["module_bay_types"], json!([]));
    assert_eq!(detail["occupied"], json!(true));
    assert_eq!(
        detail["installed_module"]["id"],
        json!(module_a.to_string())
    );
    assert_eq!(detail["is_module_compatible"], json!(true));
    assert_eq!(detail["label"], json!(""));
    assert_eq!(detail["position"], json!(""));
    assert_eq!(detail["description"], json!(""));
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MODULE_BAYS}/{bay_hidden}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a hidden bay is indistinguishable from a missing one"
    );

    // ---- modules -------------------------------------------------------------
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MODULES}?limit=100&sort=serial&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(expected_keys(LIST_KEYS), response_keys(&page));
    assert_eq!(total(&page), 3, "only the granted modules count: {page}");
    assert_eq!(item_ids(&page), module_ids());
    assert!(
        !item_ids(&page).contains(&module_hidden.to_string()),
        "a module outside the predicate is absent"
    );

    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MODULES}?limit=100&search={module_namespace}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&searched), 3);

    let (status, by_status) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MODULES}?limit=100&status=active"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_status), 3);

    let (status, by_bay) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MODULES}?limit=100&module_bay_id={bay_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_bay), 1);
    assert_eq!(item_ids(&by_bay), vec![module_a.to_string()]);

    let (status, first) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MODULES}?limit=1&offset=0&sort=serial&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&first), vec![module_a.to_string()]);
    let (status, empty_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MODULES}?limit=3&offset=3&sort=serial&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty_page["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(total(&empty_page), 3);

    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MODULES}/{module_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response_keys(&detail), expected_keys(MODULE_KEYS));
    assert_eq!(detail["device_id"], json!(device_a.to_string()));
    assert_eq!(detail["module_bay_id"], json!(bay_a.to_string()));
    assert_eq!(detail["module_bay_name"], Value::Null);
    assert_eq!(detail["module_type_id"], json!(module_type.to_string()));
    assert_eq!(detail["module_type_name"], Value::Null);
    assert_eq!(detail["status"], json!("active"));
    assert_eq!(detail["serial"], json!(format!("{module_namespace}-a")));
    assert_eq!(detail["asset_tag"], Value::Null);
    assert_eq!(detail["description"], json!(""));
    assert_eq!(detail["is_bay_compatible"], json!(true));
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{MODULES}/{module_hidden}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // ---- module bay templates ------------------------------------------------
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TEMPLATES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(expected_keys(LIST_KEYS), response_keys(&page));
    assert_eq!(total(&page), 3, "only the granted templates count: {page}");
    assert_eq!(item_ids(&page), template_ids());

    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TEMPLATES}?limit=100&search={template_namespace}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&searched), 3);

    let (status, by_parent) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TEMPLATES}?limit=100&device_type_id={device_type}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_parent), 3);
    assert!(!item_ids(&by_parent).contains(&template_hidden.to_string()));

    let (status, first) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TEMPLATES}?limit=1&offset=0"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&first), vec![template_a.to_string()]);
    let (status, empty_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TEMPLATES}?limit=3&offset=3"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty_page["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(total(&empty_page), 3);

    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TEMPLATES}/{template_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response_keys(&detail), expected_keys(TEMPLATE_KEYS));
    assert_eq!(detail["device_type_id"], json!(device_type.to_string()));
    assert_eq!(detail["module_type_id"], Value::Null);
    assert_eq!(detail["module_bay_types"], json!([]));
    assert_eq!(detail["enabled"], json!(true));
    assert_eq!(detail["label"], json!(""));
    assert_eq!(detail["position"], json!(""));
    assert_eq!(detail["description"], json!(""));
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TEMPLATES}/{template_hidden}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // No applicable read grant is a refusal; a granted-but-empty scope is an
    // empty page.
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-mi-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    for path in [
        format!("{MODULE_BAYS}?limit=10"),
        format!("{MODULES}?limit=10"),
        format!("{TEMPLATES}?limit=10"),
    ] {
        let (status, _) = request(&harness.app, &outsider_cookie, "GET", &path, None).await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "no Inventory read grant: {path}"
        );
    }
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{MODULE_BAYS}/{bay_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-mi-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 mi empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    for path in [MODULE_BAYS, MODULES, TEMPLATES] {
        let (status, empty_page) = request(
            &harness.app,
            &empty_cookie,
            "GET",
            &format!("{path}?limit=10"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(total(&empty_page), 0);
        assert_eq!(item_ids(&empty_page), Vec::<String>::new());
    }
    let (status, _) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{MODULES}/{module_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A personal token narrows the rows of its active scope.
    for (path, granted, other) in [
        (MODULE_BAYS, bay_a, bay_b),
        (MODULES, module_a, module_b),
        (TEMPLATES, template_a, template_b),
    ] {
        let (status, token_body) = request(
            &harness.app,
            &reader_cookie,
            "POST",
            "/api/v1/user/settings/api-tokens",
            Some(json!({
                "name": format!("pip368 mi token {path} {suffix}"),
                "scopes": [
                    {"action": "read", "resource_type": "inventory",
                     "resource_pattern": format!("inventory:{granted}")},
                ],
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "token created for {path}");
        let bearer = token_body["token_value"]
            .as_str()
            .ok_or("token value")?
            .to_owned();
        let (status, bytes) = common::request_with_auth(
            &harness.app,
            "GET",
            &format!("{path}?limit=100"),
            None,
            None,
            Some(bearer.as_str()),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let scoped: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(total(&scoped), 1, "the token ceiling selects one row");
        assert_eq!(item_ids(&scoped), vec![granted.to_string()]);
        let (status, _) = common::request_with_auth(
            &harness.app,
            "GET",
            &format!("{path}/{other}"),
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
    }

    // A token that carries no Inventory read scope reaches no row.
    let (mutator, mutator_name) = seed_restricted_user(&pool, "pip368-mi-mut").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            mutator,
            &format!("pip368 mi update {mutator}"),
            &["UPDATE"],
            &[],
        ),
    )
    .await?;
    let mutator_cookie = login(&harness.app, &mutator_name).await?;
    let (status, token_body) = request(
        &harness.app,
        &mutator_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 mi update-only {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{bay_a}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "update-only token created");
    let update_bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{MODULE_BAYS}?limit=10"),
        None,
        None,
        Some(update_bearer.as_str()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a token without an Inventory read scope reaches no row"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn module_instance_mutation_authority_reference_reads_and_bulk() -> TestResult {
    let harness = isolated_app::harness("pip368_modinstance_m", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_visible, _) = common::seed_device(&pool, &format!("p368mm-{suffix}-v")).await?;
    let (device_hidden, _) = common::seed_device(&pool, &format!("p368mm-{suffix}-h")).await?;
    let manufacturer = seed_manufacturer(&pool, &format!("p368mm-{suffix}")).await?;
    let module_type_visible =
        seed_module_type(&pool, manufacturer, &format!("p368mm-{suffix}")).await?;
    let module_type_hidden =
        seed_module_type(&pool, manufacturer, &format!("p368mm-{suffix}-hidden")).await?;
    let device_type_visible =
        seed_device_type(&pool, manufacturer, &format!("p368mm-{suffix}")).await?;
    let device_type_hidden =
        seed_device_type(&pool, manufacturer, &format!("p368mm-{suffix}-hidden")).await?;
    let bay_type_allowed = seed_bay_type(&pool, &format!("p368mm-{suffix}-ok")).await?;
    let bay_type_denied = seed_bay_type(&pool, &format!("p368mm-{suffix}-no")).await?;

    let namespace = format!("pip368mm-{suffix}");
    let keep_tag = seed_tag(&pool, &namespace).await?;
    let keep_tag_text = keep_tag.to_string();
    let bay_free = seed_bay(
        &pool,
        device_visible,
        None,
        &format!("{namespace}-free"),
        &json!({}),
        &[],
    )
    .await?;
    let bay_free_2 = seed_bay(
        &pool,
        device_visible,
        None,
        &format!("{namespace}-free2"),
        &json!({}),
        &[],
    )
    .await?;
    let bay_hidden = seed_bay(
        &pool,
        device_hidden,
        None,
        &format!("{namespace}-hidden-bay"),
        &json!({}),
        &[],
    )
    .await?;
    let bay_update = seed_bay(
        &pool,
        device_visible,
        None,
        &format!("{namespace}-update"),
        &json!({"pip368": "keep-me"}),
        &[keep_tag_text.as_str()],
    )
    .await?;
    seed_bay_types(&pool, bay_update, &[bay_type_allowed]).await?;
    // A bay whose only category the writer may not read: re-sending the same
    // array must not re-read it.
    let bay_locked = seed_bay(
        &pool,
        device_visible,
        None,
        &format!("{namespace}-locked"),
        &json!({}),
        &[],
    )
    .await?;
    seed_bay_types(&pool, bay_locked, &[bay_type_denied]).await?;

    let module_update = seed_installed_module(
        &pool,
        device_visible,
        bay_update,
        module_type_visible,
        &format!("{namespace}-module-update"),
        &json!({"pip368": "keep-me"}),
        &[keep_tag_text.as_str()],
    )
    .await?;
    let module_delete_bay = seed_bay(
        &pool,
        device_visible,
        None,
        &format!("{namespace}-delete-bay"),
        &json!({}),
        &[],
    )
    .await?;
    let module_delete = seed_installed_module(
        &pool,
        device_visible,
        module_delete_bay,
        module_type_visible,
        &format!("{namespace}-module-delete"),
        &json!({}),
        &[],
    )
    .await?;

    let template_update = seed_template(
        &pool,
        Some(device_type_visible),
        None,
        &format!("{namespace}-template-update"),
        &[bay_type_allowed],
    )
    .await?;
    let template_delete = seed_template(
        &pool,
        Some(device_type_visible),
        None,
        &format!("{namespace}-template-delete"),
        &[],
    )
    .await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-mm-w").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 mm actions {writer}"),
            &["CREATE", "UPDATE", "DELETE"],
            &[],
        ),
    )
    .await?;
    // Only the references the writer is expected to attach are readable: three
    // module bay rows are granted as create/update references, everything else is
    // hidden. Update and delete still prove their own action authority.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 mm refs {writer}"),
            &[
                device_visible,
                bay_free,
                bay_free_2,
                module_type_visible,
                device_type_visible,
                bay_type_allowed,
                bay_update,
                module_update,
                template_update,
            ],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-mm-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;

    // The writer's read grant covers exactly the three bay references it attaches,
    // so the collection shows those rows and hides every other bay.
    let (status, page) = request(
        &harness.app,
        &writer_cookie,
        "GET",
        &format!("{MODULE_BAYS}?limit=10&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&page),
        3,
        "only the three granted bays are visible: {page}"
    );
    let mut visible = item_ids(&page);
    visible.sort();
    let mut expected = vec![
        bay_free.to_string(),
        bay_free_2.to_string(),
        bay_update.to_string(),
    ];
    expected.sort();
    assert_eq!(visible, expected, "the granted bay set is exact");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "GET",
        &format!("{MODULE_BAYS}/{bay_hidden}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a bay outside the caller's read predicate is hidden"
    );

    // An unreadable Device or containing Module refuses the bay create and stores
    // nothing.
    let denied_bay_name = format!("{namespace}-denied-device");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        MODULE_BAYS,
        Some(json!({
            "device_id": device_hidden.to_string(),
            "name": denied_bay_name,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Device refuses the bay create"
    );
    assert_eq!(
        count_named(&pool, "dcim_modulebay", &denied_bay_name).await?,
        0
    );

    let denied_module_ref = format!("{namespace}-denied-module");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        MODULE_BAYS,
        Some(json!({
            "device_id": device_visible.to_string(),
            "module_id": module_delete.to_string(),
            "name": denied_module_ref,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable containing Module refuses the bay create"
    );
    assert_eq!(
        count_named(&pool, "dcim_modulebay", &denied_module_ref).await?,
        0
    );

    // Authorized create with the base payload: stored echo, structural ids only.
    let created_bay_name = format!("{namespace}-new");
    let (status, created_bay) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        MODULE_BAYS,
        Some(json!({
            "device_id": device_visible.to_string(),
            "name": created_bay_name,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "authorized bay create: {created_bay}"
    );
    assert_eq!(response_keys(&created_bay), expected_keys(MODULE_BAY_KEYS));
    assert_eq!(created_bay["device_id"], json!(device_visible.to_string()));
    assert_eq!(created_bay["module_id"], Value::Null);
    assert_eq!(created_bay["module_bay_types"], json!([]));
    assert_eq!(created_bay["occupied"], json!(false));
    assert_eq!(created_bay["installed_module"], Value::Null);
    assert_eq!(created_bay["enabled"], json!(true));
    assert_eq!(created_bay["label"], json!(""));
    assert_eq!(created_bay["position"], json!(""));
    assert_eq!(created_bay["description"], json!(""));
    let created_bay_id = Uuid::parse_str(created_bay["id"].as_str().ok_or("bay id")?)?;
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{MODULE_BAYS}/{created_bay_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        detail, created_bay,
        "the writer echo equals the stored detail"
    );
    assert_eq!(
        stored_document(&pool, "dcim_modulebay", created_bay_id).await?,
        json!({}),
        "the public payload writes no custom fields"
    );
    assert_eq!(
        stored_tags(&pool, "dcim_modulebay", created_bay_id).await?,
        Vec::<String>::new()
    );

    // Module create needs Read on the Device, the bay and the module type.
    let denied_module_name = format!("{namespace}-module-denied-bay");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        MODULES,
        Some(json!({
            "device_id": device_visible.to_string(),
            "module_bay_id": bay_hidden.to_string(),
            "module_type_id": module_type_visible.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable module bay refuses the module create"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM dcim_module WHERE module_bay_id = $1 AND serial = $2",
        )
        .bind(bay_hidden)
        .bind(&denied_module_name)
        .fetch_one(&pool)
        .await?,
        0
    );

    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        MODULES,
        Some(json!({
            "device_id": device_visible.to_string(),
            "module_bay_id": bay_free.to_string(),
            "module_type_id": module_type_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable module type refuses the module create"
    );

    let (status, created_module) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        MODULES,
        Some(json!({
            "device_id": device_visible.to_string(),
            "module_bay_id": bay_free_2.to_string(),
            "module_type_id": module_type_visible.to_string(),
            "serial": format!("{namespace}-module-new"),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "authorized module create: {created_module}"
    );
    assert_eq!(response_keys(&created_module), expected_keys(MODULE_KEYS));
    assert_eq!(
        created_module["device_id"],
        json!(device_visible.to_string())
    );
    assert_eq!(
        created_module["module_bay_id"],
        json!(bay_free_2.to_string())
    );
    assert_eq!(created_module["module_bay_name"], Value::Null);
    assert_eq!(
        created_module["module_type_id"],
        json!(module_type_visible.to_string())
    );
    assert_eq!(created_module["module_type_name"], Value::Null);
    assert_eq!(created_module["status"], json!("active"));
    assert_eq!(created_module["asset_tag"], Value::Null);
    let created_module_id = Uuid::parse_str(created_module["id"].as_str().ok_or("module id")?)?;
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{MODULES}/{created_module_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        detail, created_module,
        "the module writer echo equals the stored detail"
    );
    assert_eq!(
        stored_document(&pool, "dcim_module", created_module_id).await?,
        json!({})
    );
    assert_eq!(
        stored_tags(&pool, "dcim_module", created_module_id).await?,
        Vec::<String>::new()
    );

    // Template create needs Read on its hardware template parent.
    let denied_template_name = format!("{namespace}-template-denied");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        TEMPLATES,
        Some(json!({
            "name": denied_template_name,
            "device_type_id": device_type_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable device type refuses the template create"
    );
    assert_eq!(
        count_named(&pool, "dcim_modulebaytemplate", &denied_template_name).await?,
        0
    );

    let created_template_name = format!("{namespace}-template-new");
    let (status, created_template) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        TEMPLATES,
        Some(json!({
            "name": created_template_name,
            "device_type_id": device_type_visible.to_string(),
            "module_bay_types": [bay_type_allowed.to_string()],
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "authorized template create: {created_template}"
    );
    assert_eq!(
        response_keys(&created_template),
        expected_keys(TEMPLATE_KEYS)
    );
    assert_eq!(
        created_template["device_type_id"],
        json!(device_type_visible.to_string())
    );
    assert_eq!(created_template["module_type_id"], Value::Null);
    assert_eq!(
        created_template["module_bay_types"],
        json!([bay_type_allowed.to_string()])
    );
    let created_template_id =
        Uuid::parse_str(created_template["id"].as_str().ok_or("template id")?)?;
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{TEMPLATES}/{created_template_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        detail, created_template,
        "the template writer echo equals the stored detail"
    );

    // Only changed references are read: a metadata patch leaves the stored
    // categories and the stored custom fields alone.
    let (status, updated_bay) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{MODULE_BAYS}/{bay_update}"),
        Some(json!({"position": "42", "label": "renamed-bay"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "mutation-only bay update: {updated_bay}"
    );
    assert_eq!(updated_bay["position"], json!("42"));
    assert_eq!(updated_bay["label"], json!("renamed-bay"));
    assert_eq!(
        updated_bay["module_bay_types"],
        json!([bay_type_allowed.to_string()])
    );
    assert_eq!(
        stored_document(&pool, "dcim_modulebay", bay_update).await?,
        json!({"pip368": "keep-me"}),
        "an update never rewrites the stored custom fields"
    );
    assert_eq!(
        stored_tags(&pool, "dcim_modulebay", bay_update).await?,
        vec![keep_tag_text.clone()]
    );

    // Re-sending the preimage's own categories is not a change: the writer has no
    // Read grant for that category.
    let (status, locked_bay) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{MODULE_BAYS}/{bay_locked}"),
        Some(json!({"module_bay_types": [bay_type_denied.to_string()]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged category array is not re-read: {locked_bay}"
    );
    assert_eq!(
        bay_type_edges(&pool, bay_locked).await?,
        vec![bay_type_denied]
    );

    // A newly attached category the caller may not read refuses the update and
    // leaves the edges unchanged.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{MODULE_BAYS}/{bay_update}"),
        Some(json!({"module_bay_types": [bay_type_denied.to_string()]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable category refuses the bay update"
    );
    assert_eq!(
        bay_type_edges(&pool, bay_update).await?,
        vec![bay_type_allowed]
    );

    let (status, updated_module) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{MODULES}/{module_update}"),
        Some(json!({"description": "renamed-module"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "mutation-only module update: {updated_module}"
    );
    assert_eq!(updated_module["description"], json!("renamed-module"));
    assert_eq!(updated_module["status"], json!("active"));
    assert_eq!(
        stored_document(&pool, "dcim_module", module_update).await?,
        json!({"pip368": "keep-me"})
    );
    assert_eq!(
        stored_tags(&pool, "dcim_module", module_update).await?,
        vec![keep_tag_text.clone()]
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{MODULES}/{}", Uuid::now_v7()),
        Some(json!({"description": "missing"})),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, updated_template) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{TEMPLATES}/{template_update}"),
        Some(json!({"label": "renamed-template"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged template parent is not re-read: {updated_template}"
    );
    assert_eq!(updated_template["label"], json!("renamed-template"));
    assert_eq!(
        updated_template["device_type_id"],
        json!(device_type_visible.to_string())
    );

    // Switching the template parent to an unreadable module type refuses the
    // update and leaves both parents unchanged.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{TEMPLATES}/{template_update}"),
        Some(json!({
            "device_type_id": Value::Null,
            "module_type_id": module_type_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable template parent refuses the update"
    );
    let stored_parents: (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT device_type_id, module_type_id FROM dcim_modulebaytemplate WHERE id = $1",
    )
    .bind(template_update)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored_parents,
        (Some(device_type_visible), None),
        "the refused update changed no parent"
    );

    // Delete is its own decision; a missing bay stays idempotent, a missing
    // template keeps its 404.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{MODULES}/{module_delete}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized module delete");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{MODULES}/{module_delete}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "a missing module stays idempotent"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{TEMPLATES}/{template_delete}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized template delete");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{TEMPLATES}/{}", Uuid::now_v7()),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a missing template keeps its 404"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{MODULE_BAYS}/{bay_locked}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized bay delete");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "DELETE",
        &format!("{MODULE_BAYS}/{bay_update}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");

    // Bulk bays and modules keep the batch/savepoint contract: one refused item
    // rolls back alone while the allowed items commit.
    let bulk_prefix = format!("{namespace}-bulk");
    let bulk_ok_1 = format!("{bulk_prefix}-1");
    let bulk_denied = format!("{bulk_prefix}-denied");
    let bulk_ok_2 = format!("{bulk_prefix}-2");
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{MODULE_BAYS}/bulk"),
        Some(json!({
            "items": [
                {"device_id": device_visible.to_string(), "name": bulk_ok_1},
                {"device_id": device_hidden.to_string(), "name": bulk_denied},
                {"device_id": device_visible.to_string(), "name": bulk_ok_2},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk bay envelope: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(2));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(1));
    assert_eq!(count_named(&pool, "dcim_modulebay", &bulk_ok_1).await?, 1);
    assert_eq!(count_named(&pool, "dcim_modulebay", &bulk_ok_2).await?, 1);
    assert_eq!(
        count_named(&pool, "dcim_modulebay", &bulk_denied).await?,
        0,
        "a refused item leaves no partial row"
    );

    let bulk_bay_1 = seed_bay(
        &pool,
        device_visible,
        None,
        &format!("{bulk_prefix}-m1"),
        &json!({}),
        &[],
    )
    .await?;
    let bulk_bay_2 = seed_bay(
        &pool,
        device_visible,
        None,
        &format!("{bulk_prefix}-m2"),
        &json!({}),
        &[],
    )
    .await?;
    // The two fresh bays are created by the test, so the writer needs their Read
    // before it may attach them.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 mm bulk bays {writer}"),
            &[bulk_bay_1, bulk_bay_2],
        ),
    )
    .await?;
    let (status, module_bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{MODULES}/bulk"),
        Some(json!({
            "items": [
                {"device_id": device_visible.to_string(), "module_bay_id": bulk_bay_1.to_string(),
                 "module_type_id": module_type_visible.to_string()},
                {"device_id": device_visible.to_string(), "module_bay_id": bay_hidden.to_string(),
                 "module_type_id": module_type_visible.to_string()},
                {"device_id": device_visible.to_string(), "module_bay_id": bulk_bay_2.to_string(),
                 "module_type_id": module_type_visible.to_string()},
            ],
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "bulk module envelope: {module_bulk}"
    );
    assert_eq!(module_bulk["created"].as_array().map(Vec::len), Some(2));
    assert_eq!(module_bulk["errors"].as_array().map(Vec::len), Some(1));
    let installed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_module WHERE module_bay_id = ANY($1)")
            .bind(vec![bulk_bay_1, bulk_bay_2])
            .fetch_one(&pool)
            .await?;
    assert_eq!(installed, 2, "only the two allowed items persisted");

    // A caller without Create authority writes nothing and keeps the per-item
    // envelope.
    let no_create_bay = format!("{namespace}-no-create");
    let (status, no_create_bulk) = request(
        &harness.app,
        &outsider_cookie,
        "POST",
        &format!("{MODULE_BAYS}/bulk"),
        Some(json!({
            "items": [
                {"device_id": device_visible.to_string(), "name": no_create_bay},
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
    assert_eq!(no_create_bulk["errors"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        count_named(&pool, "dcim_modulebay", &no_create_bay).await?,
        0,
        "a no-Create bulk caller writes no row"
    );

    // An active personal token narrowed while it really waits on the owning graph
    // lock: the current decision refuses and nothing is stored.
    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 mm wait token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{bay_update}")},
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
    let label_before: String = sqlx::query_scalar("SELECT label FROM dcim_modulebay WHERE id = $1")
        .bind(bay_update)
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
        .uri(format!("{MODULE_BAYS}/{bay_update}"))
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
    let label_after: String = sqlx::query_scalar("SELECT label FROM dcim_modulebay WHERE id = $1")
        .bind(bay_update)
        .fetch_one(&pool)
        .await?;
    assert_eq!(label_after, label_before, "the denied write stored nothing");
    let description_after: String =
        sqlx::query_scalar("SELECT description FROM dcim_modulebay WHERE id = $1")
            .bind(bay_update)
            .fetch_one(&pool)
            .await?;
    assert!(
        !description_after.starts_with("must-not-persist"),
        "the denied write stored nothing"
    );

    // An Update+Delete caller with no Read and no Create keeps exactly that
    // authority on every module family.
    let (editor, editor_name) = seed_restricted_user(&pool, "pip368-mm-edit").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            editor,
            &format!("pip368 mm editor {editor}"),
            &["UPDATE", "DELETE"],
            &[],
        ),
    )
    .await?;
    let editor_cookie = login(&harness.app, &editor_name).await?;
    let (status, _) = request(
        &harness.app,
        &editor_cookie,
        "GET",
        &format!("{MODULES}/{module_update}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "an editor has no GET");
    let (status, _) = request(
        &harness.app,
        &editor_cookie,
        "GET",
        &format!("{MODULE_BAYS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an editor has no collection GET either"
    );
    let (status, _) = request(
        &harness.app,
        &editor_cookie,
        "POST",
        MODULE_BAYS,
        Some(json!({
            "device_id": device_visible.to_string(),
            "name": format!("{namespace}-editor-denied"),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "an editor has no Create");
    let (status, edited_module) = request(
        &harness.app,
        &editor_cookie,
        "PUT",
        &format!("{MODULES}/{module_update}"),
        Some(json!({"serial": format!("{namespace}-editor-serial")})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an editor may update: {edited_module}"
    );
    assert_eq!(
        edited_module["serial"],
        json!(format!("{namespace}-editor-serial"))
    );
    let (status, edited_template) = request(
        &harness.app,
        &editor_cookie,
        "PUT",
        &format!("{TEMPLATES}/{template_update}"),
        Some(json!({"description": "editor-description"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "an editor may update a template");
    assert_eq!(edited_template["description"], json!("editor-description"));
    let (status, _) = request(
        &harness.app,
        &editor_cookie,
        "DELETE",
        &format!("{MODULE_BAYS}/{created_bay_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "an editor may delete");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_modulebay WHERE id = $1")
        .bind(created_bay_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "the stored row is removed");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A category replacement authorizes only the ids it newly attaches: a retained
/// id and a removed id are never read, so a caller that may read one new category
/// can replace a stored pair it cannot read while a second new unreadable category
/// still refuses the whole write.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn module_bay_category_delta_reads_only_new_references() -> TestResult {
    let harness = isolated_app::harness("pip368_modinstance_delta", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device, _) = common::seed_device(&pool, &format!("p368md-{suffix}")).await?;
    let category_a = seed_bay_type(&pool, &format!("p368md-{suffix}-a")).await?;
    let category_b = seed_bay_type(&pool, &format!("p368md-{suffix}-b")).await?;
    let category_c = seed_bay_type(&pool, &format!("p368md-{suffix}-c")).await?;
    let category_d = seed_bay_type(&pool, &format!("p368md-{suffix}-d")).await?;

    let namespace = format!("pip368md-{suffix}");
    let bay_mixed = seed_bay(
        &pool,
        device,
        None,
        &format!("{namespace}-mixed"),
        &json!({}),
        &[],
    )
    .await?;
    seed_bay_types(&pool, bay_mixed, &[category_a, category_b]).await?;
    let bay_removal = seed_bay(
        &pool,
        device,
        None,
        &format!("{namespace}-removal"),
        &json!({}),
        &[],
    )
    .await?;
    seed_bay_types(&pool, bay_removal, &[category_a, category_b]).await?;

    let (caller, caller_name) = seed_restricted_user(&pool, "pip368-md").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            caller,
            &format!("pip368 md update {caller}"),
            &["UPDATE"],
            &[bay_mixed, bay_removal],
        ),
    )
    .await?;
    // Only the one newly attached category is readable; A, B and D stay
    // unreadable for the whole test.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            caller,
            &format!("pip368 md category c {caller}"),
            &[category_c],
        ),
    )
    .await?;
    let caller_cookie = login(&harness.app, &caller_name).await?;

    let sorted = |mut ids: Vec<Uuid>| {
        ids.sort_unstable();
        ids
    };

    // The stored preimage is the pair the caller cannot read.
    assert_eq!(
        bay_type_edges(&pool, bay_mixed).await?,
        sorted(vec![category_a, category_b])
    );

    // Mixed replacement: A is retained and never read, only C is newly attached.
    let (status, updated) = request(
        &harness.app,
        &caller_cookie,
        "PUT",
        &format!("{MODULE_BAYS}/{bay_mixed}"),
        Some(json!({
            "module_bay_types": [category_a.to_string(), category_c.to_string()],
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a retained unreadable category is not re-read: {updated}"
    );
    let expected = sorted(vec![category_a, category_c]);
    assert_eq!(
        updated["module_bay_types"],
        json!(expected.iter().map(|id| id.to_string()).collect::<Vec<_>>()),
        "the echo carries the stored ids"
    );
    assert_eq!(
        bay_type_edges(&pool, bay_mixed).await?,
        expected,
        "A was retained without any category Read and only C was added"
    );

    // The caller holds no Bay Read, but a category Read grant is itself an
    // Inventory Read grant: the predicate covers category C, not the bay, so the
    // detail is hidden and the collection counts no bay.
    let (status, _) = request(
        &harness.app,
        &caller_cookie,
        "GET",
        &format!("{MODULE_BAYS}/{bay_mixed}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the category grant does not reveal the bay"
    );
    let (status, page) = request(
        &harness.app,
        &caller_cookie,
        "GET",
        &format!("{MODULE_BAYS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&page), 0, "no bay is inside the category predicate");

    // A second new unreadable category refuses the whole replacement: no partial
    // write and the stored pair stays exactly {A, C}.
    let (status, _) = request(
        &harness.app,
        &caller_cookie,
        "PUT",
        &format!("{MODULE_BAYS}/{bay_mixed}"),
        Some(json!({
            "module_bay_types": [
                category_a.to_string(),
                category_c.to_string(),
                category_d.to_string(),
            ],
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a newly attached category without Read refuses the update"
    );
    assert_eq!(
        bay_type_edges(&pool, bay_mixed).await?,
        sorted(vec![category_a, category_c]),
        "the refused replacement stored nothing"
    );

    // Removal-only replacement of the pair {A, B}: the added set is empty, so no
    // category is read even though both retained and removed ids are unreadable.
    assert_eq!(
        bay_type_edges(&pool, bay_removal).await?,
        sorted(vec![category_a, category_b])
    );
    let (status, shrunk) = request(
        &harness.app,
        &caller_cookie,
        "PUT",
        &format!("{MODULE_BAYS}/{bay_removal}"),
        Some(json!({"module_bay_types": [category_a.to_string()]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a removal-only replacement reads no category: {shrunk}"
    );
    assert_eq!(
        bay_type_edges(&pool, bay_removal).await?,
        vec![category_a],
        "exactly the retained id remains"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
