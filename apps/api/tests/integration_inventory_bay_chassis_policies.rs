//! PIP-368: device bays (`dcim.devicebay`) and virtual chassis
//! (`dcim.virtualchassis`) are read through the caller's typed Inventory row
//! predicate and written through the transaction-bound mutation port.
//!
//! Both classes are registered coarse public types: the closed projection is the
//! `object_type` discriminator plus the row identity. Neither response exposes a
//! Device name, so a reference needs only its coarse Inventory `Read` and no
//! connection-target ceiling exists here. A virtual chassis `owner_name` is the
//! stored `users_owner` name of `owner_id` (no `users.owner` policy leg).
//!
//! Writers take the canonical `MutationAccess` decision on the writer's own
//! transaction: candidate Create plus the newly attached reference, locked
//! Update/Delete, the post-update stored echo, and the batch/savepoint bulk
//! contract. The device-bay `installed_device_id` keeps the three-state contract
//! (absent keeps, `null` clears, an id sets). The virtual-chassis `master_id`
//! keeps its established two-state contract (absent or `null` keeps, an id
//! sets): its DTO has no nullable-patch deserializer.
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
use piping_inventory_domain::secrets::application::INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// The two families share one contract but not one schema. `table` is a trusted
/// compile-time constant selected from this list, never caller input.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    DeviceBay,
    VirtualChassis,
}

#[derive(Clone, Copy)]
struct Family {
    kind: Kind,
    path: &'static str,
    table: &'static str,
    name_label: &'static str,
}

const DEVICE_BAYS: Family = Family {
    kind: Kind::DeviceBay,
    path: "/api/v1/inventory/device-bays",
    table: "dcim_devicebay",
    name_label: "device_bay",
};

const VIRTUAL_CHASSIS: Family = Family {
    kind: Kind::VirtualChassis,
    path: "/api/v1/inventory/virtual-chassis",
    table: "dcim_virtualchassis",
    name_label: "virtual_chassis",
};

/// `family.table` is one of the trusted constants above, never request input, so
/// the audited dynamic SQL is safe.
fn family_sql(sql: String) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(sql)
}

/// The exact device-bay payload shape.
const DEVICE_BAY_KEYS: [&str; 8] = [
    "description",
    "device_id",
    "enabled",
    "id",
    "installed_device_id",
    "label",
    "name",
    "occupied",
];

/// The exact virtual-chassis payload shape.
const VIRTUAL_CHASSIS_KEYS: [&str; 10] = [
    "comments",
    "custom_fields",
    "description",
    "domain",
    "id",
    "master_id",
    "member_count",
    "name",
    "owner_id",
    "owner_name",
];

fn expected_keys(family: Family) -> Vec<String> {
    let mut keys: Vec<String> = match family.kind {
        Kind::DeviceBay => DEVICE_BAY_KEYS.map(str::to_string).to_vec(),
        Kind::VirtualChassis => VIRTUAL_CHASSIS_KEYS.map(str::to_string).to_vec(),
    };
    keys.sort();
    keys
}

/// The authorable reference column of the family. Its payload key is the same.
fn reference_column(family: Family) -> &'static str {
    match family.kind {
        Kind::DeviceBay => "installed_device_id",
        Kind::VirtualChassis => "master_id",
    }
}

/// A real custom-field definition scoped to the virtual-chassis content type,
/// created through the production definition service.
async fn create_virtual_chassis_field(
    harness: &isolated_app::Harness,
    field: &str,
    is_secret: bool,
) -> TestResult {
    let pool = harness.state.db_pool.clone();
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'virtualchassis'",
    )
    .fetch_one(&pool)
    .await?;
    harness
        .state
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

/// A real `users_owner` row: the canonical virtual-chassis owner label model.
async fn seed_owner(pool: &PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-owner-{}", unique_suffix());
    sqlx::query("INSERT INTO users_owner (id,name,description,group_id) VALUES ($1,$2,'',NULL)")
        .bind(id)
        .bind(&name)
        .execute(pool)
        .await?;
    Ok((id, name))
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

/// Seed one row of the family directly, bypassing the writer. `reference` is the
/// stored `installed_device_id` (bays) or `master_id` (chassis); `owner` is only
/// representable on a chassis.
async fn seed_row(
    pool: &PgPool,
    family: Family,
    device: Uuid,
    reference: Option<Uuid>,
    owner: Option<Uuid>,
    name: &str,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let sql = match family.kind {
        Kind::DeviceBay => format!(
            "INSERT INTO {} \
             (id, custom_field_data, device_id, name, label, description, installed_device_id, enabled, tags) \
             VALUES ($1, '{{}}'::jsonb, $2, $3, '', '', $4, true, ARRAY[]::text[])",
            family.table
        ),
        Kind::VirtualChassis => format!(
            "INSERT INTO {} \
             (id, custom_field_data, name, domain, master_id, description, comments, member_count, owner_id, tags) \
             VALUES ($1, '{{}}'::jsonb, $2, '', $3, '', '', 0, $4, ARRAY[]::text[])",
            family.table
        ),
    };
    let mut query = sqlx::query(family_sql(sql)).bind(id);
    match family.kind {
        Kind::DeviceBay => {
            query = query.bind(device).bind(name).bind(reference);
        }
        Kind::VirtualChassis => {
            query = query.bind(name).bind(reference).bind(owner);
        }
    }
    query.execute(pool).await?;
    Ok(id)
}

async fn row_count_named(pool: &PgPool, family: Family, name: &str) -> TestResult<i64> {
    let sql = format!("SELECT count(*) FROM {} WHERE name = $1", family.table);
    Ok(sqlx::query_scalar(family_sql(sql))
        .bind(name)
        .fetch_one(pool)
        .await?)
}

async fn row_count_prefix(pool: &PgPool, family: Family, prefix: &str) -> TestResult<i64> {
    let sql = format!("SELECT count(*) FROM {} WHERE name LIKE $1", family.table);
    Ok(sqlx::query_scalar(family_sql(sql))
        .bind(format!("{prefix}%"))
        .fetch_one(pool)
        .await?)
}

async fn stored_reference(pool: &PgPool, family: Family, id: Uuid) -> TestResult<Option<Uuid>> {
    let sql = format!(
        "SELECT {} FROM {} WHERE id = $1",
        reference_column(family),
        family.table
    );
    Ok(sqlx::query_scalar(family_sql(sql))
        .bind(id)
        .fetch_one(pool)
        .await?)
}

async fn stored_text(pool: &PgPool, family: Family, id: Uuid, column: &str) -> TestResult<String> {
    let sql = format!("SELECT {column} FROM {} WHERE id = $1", family.table);
    Ok(sqlx::query_scalar(family_sql(sql))
        .bind(id)
        .fetch_one(pool)
        .await?)
}

fn create_payload(family: Family, device: Uuid, reference: Option<Uuid>, name: &str) -> Value {
    match family.kind {
        Kind::DeviceBay => json!({
            "device_id": device.to_string(),
            "name": name,
            "installed_device_id": reference.map(|id| id.to_string()),
        }),
        Kind::VirtualChassis => json!({
            "name": name,
            "domain": "",
            "master_id": reference.map(|id| id.to_string()),
        }),
    }
}

async fn run_read_scope(family: Family, prefix: &str) -> TestResult {
    let harness = isolated_app::harness(prefix, 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, _) = common::seed_device(&pool, &format!("{prefix}-{suffix}-a")).await?;
    let (device_b, _) = common::seed_device(&pool, &format!("{prefix}-{suffix}-b")).await?;
    let (device_installed, _) = common::seed_device(&pool, &format!("{prefix}-{suffix}-i")).await?;
    let (owner, owner_name) = seed_owner(&pool, prefix).await?;

    let namespace = format!("pip368{}-{suffix}", family.name_label);
    // A device bay's own Device is its host column; a virtual chassis has no host
    // column, so `master_id` is the reference its family filter exercises.
    let row_a_reference = (family.kind == Kind::VirtualChassis).then_some(device_a);
    let row_a = seed_row(
        &pool,
        family,
        device_a,
        row_a_reference,
        (family.kind == Kind::VirtualChassis).then_some(owner),
        &format!("{namespace}-a"),
    )
    .await?;
    let row_b_reference = (family.kind == Kind::DeviceBay).then_some(device_installed);
    let row_b = seed_row(
        &pool,
        family,
        device_b,
        row_b_reference,
        None,
        &format!("{namespace}-b"),
    )
    .await?;
    let row_hidden = seed_row(
        &pool,
        family,
        device_b,
        None,
        None,
        &format!("{namespace}-hidden"),
    )
    .await?;

    let (reader, reader_name) = seed_restricted_user(&pool, &format!("{prefix}-reader")).await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 {prefix} rows {reader}"),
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
    for item in page["items"].as_array().ok_or("page items")? {
        assert_eq!(
            response_keys(item),
            expected_keys(family),
            "{}: the page renders the exact payload shape",
            family.name_label
        );
    }

    // Search stays inside the visible set.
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

    // Family filter stays inside the same visible set.
    let (status, filtered) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!(
            "{}?limit=100&{}={device_a}",
            family.path,
            match family.kind {
                Kind::DeviceBay => "device_id".to_string(),
                Kind::VirtualChassis => "master_id".to_string(),
            },
        ),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&filtered),
        1,
        "{}: filter: {filtered}",
        family.name_label
    );
    assert_eq!(item_ids(&filtered), vec![row_a.to_string()]);
    if family.kind == Kind::DeviceBay {
        let (status, by_installed) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!(
                "{}?limit=100&installed_device_id={device_installed}",
                family.path
            ),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(total(&by_installed), 1);
        assert_eq!(item_ids(&by_installed), vec![row_b.to_string()]);
    } else {
        let (status, by_owner) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=100&owner_id={owner}", family.path),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(total(&by_owner), 1);
        assert_eq!(item_ids(&by_owner), vec![row_a.to_string()]);
        assert_eq!(
            by_owner["items"][0]["owner_name"],
            json!(owner_name.as_str()),
            "the owner label is the stored users_owner name"
        );
    }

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

    // Detail: exact payload shape and stored columns.
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{}/{}", family.path, row_a),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response_keys(&detail), expected_keys(family));
    match family.kind {
        Kind::DeviceBay => {
            assert_eq!(detail["device_id"], json!(device_a.to_string()));
            assert_eq!(detail["label"], json!(""));
            assert_eq!(detail["enabled"], json!(true));
            assert_eq!(detail["occupied"], json!(false));
            assert_eq!(detail["installed_device_id"], Value::Null);
        }
        Kind::VirtualChassis => {
            assert_eq!(detail["domain"], json!(""));
            assert_eq!(detail["comments"], json!(""));
            assert_eq!(detail["member_count"], json!(0));
            assert_eq!(detail["owner_id"], json!(owner.to_string()));
            assert_eq!(
                detail["owner_name"],
                json!(owner_name.as_str()),
                "the detail owner label is the stored users_owner name"
            );
            assert_eq!(detail["master_id"], json!(device_a.to_string()));
        }
    }
    let (status, hidden_detail) = request(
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
    assert_eq!(hidden_detail["code"], json!("NOT_FOUND"));

    // No applicable read grant is a refusal; a grant matching no row is an empty
    // page.
    let (_outsider, outsider_name) =
        seed_restricted_user(&pool, &format!("{prefix}-outsider")).await?;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{}?limit=10", family.path),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{}/{}", family.path, row_a),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_name) = seed_restricted_user(&pool, &format!("{prefix}-empty")).await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 {prefix} empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_body) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{}?limit=10", family.path),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&empty_body), 0);
    assert_eq!(item_ids(&empty_body), Vec::<String>::new());
    let (status, _) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{}/{}", family.path, row_a),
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
            "name": format!("pip368 {prefix} token {suffix}"),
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
    let (status, _) = common::request_with_auth(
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

    isolated_app::shutdown(harness).await?;
    Ok(())
}

async fn run_writers(family: Family, prefix: &str) -> TestResult {
    let harness = isolated_app::harness(prefix, 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let reference = reference_column(family);

    let (device_visible, _) = common::seed_device(&pool, &format!("{prefix}-{suffix}-v")).await?;
    let (device_installed, _) = common::seed_device(&pool, &format!("{prefix}-{suffix}-i")).await?;
    let (device_replace, _) = common::seed_device(&pool, &format!("{prefix}-{suffix}-r")).await?;
    let (device_stored, _) = common::seed_device(&pool, &format!("{prefix}-{suffix}-s")).await?;
    let (device_hidden, _) = common::seed_device(&pool, &format!("{prefix}-{suffix}-h")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, &format!("{prefix}-writer")).await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 {prefix} actions {writer}"),
            &["CREATE", "UPDATE", "DELETE"],
            &[],
        ),
    )
    .await?;
    // Only the two readable Devices are granted: the stored reference below stays
    // unreadable, so an unchanged reference must need no second Device read.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 {prefix} refs {writer}"),
            &[device_visible, device_installed, device_replace],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let (_outsider, outsider_name) =
        seed_restricted_user(&pool, &format!("{prefix}-outsider")).await?;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;

    let namespace = format!("pip368w{}-{suffix}", family.name_label);
    let row_update = seed_row(
        &pool,
        family,
        device_visible,
        Some(device_stored),
        None,
        &format!("{namespace}-upd"),
    )
    .await?;
    let row_delete = seed_row(
        &pool,
        family,
        device_visible,
        None,
        None,
        &format!("{namespace}-del"),
    )
    .await?;

    // Required owning Device / master: an unreadable new reference refuses the
    // create and stores nothing.
    let hidden_reference_name = format!("{namespace}-hidden-reference");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        family.path,
        Some(create_payload(
            family,
            device_visible,
            Some(device_hidden),
            &hidden_reference_name,
        )),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "{}: an unreadable reference refuses the create",
        family.name_label
    );
    assert_eq!(
        row_count_named(&pool, family, &hidden_reference_name).await?,
        0
    );
    if family.kind == Kind::DeviceBay {
        let hidden_owner_name = format!("{namespace}-hidden-owner");
        let (status, _) = request(
            &harness.app,
            &writer_cookie,
            "POST",
            family.path,
            Some(create_payload(
                family,
                device_hidden,
                None,
                &hidden_owner_name,
            )),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "an unreadable owning Device refuses the create"
        );
        assert_eq!(row_count_named(&pool, family, &hidden_owner_name).await?, 0);
    }

    // Authorized create: the stored echo, no extra fields, no owner and no
    // membership count written by the payload.
    let created_name = format!("{namespace}-new");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        family.path,
        Some(create_payload(
            family,
            device_visible,
            Some(device_installed),
            &created_name,
        )),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}: authorized create: {created}",
        family.name_label
    );
    assert_eq!(response_keys(&created), expected_keys(family));
    assert_eq!(created["name"], json!(created_name.as_str()));
    assert_eq!(
        created[reference],
        json!(device_installed.to_string()),
        "{}: the created reference is the requested Device",
        family.name_label
    );
    if family.kind == Kind::DeviceBay {
        assert_eq!(created["device_id"], json!(device_visible.to_string()));
        assert_eq!(created["enabled"], json!(true));
        assert_eq!(created["occupied"], json!(true));
    } else {
        assert_eq!(created["member_count"], json!(0));
        assert_eq!(created["owner_id"], Value::Null);
        assert_eq!(created["owner_name"], Value::Null);
    }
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
    if family.kind == Kind::VirtualChassis {
        let stored: (i64, Option<Uuid>) = sqlx::query_as(family_sql(format!(
            "SELECT member_count, owner_id FROM {} WHERE id = $1",
            family.table
        )))
        .bind(created_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(stored, (0, None), "create always stores owner_id NULL");
    }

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

    // The reference contract, decided from the locked preimage. A device bay has
    // the three-state payload; a virtual chassis keeps its established two-state
    // payload (absent or `null` keeps, an id sets).
    let renamed = format!("{namespace}-renamed");
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{}/{}", family.path, row_update),
        Some(json!({"name": renamed})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}: an absent reference keeps the unreadable stored value: {updated}",
        family.name_label
    );
    assert_eq!(updated["name"], json!(renamed.as_str()));
    assert_eq!(
        stored_reference(&pool, family, row_update).await?,
        Some(device_stored),
        "{}: an omission keeps the stored reference",
        family.name_label
    );

    let (status, same) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{}/{}", family.path, row_update),
        Some(json!({(reference): device_stored.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}: re-stating the same unreadable reference needs no second read: {same}",
        family.name_label
    );
    assert_eq!(
        stored_reference(&pool, family, row_update).await?,
        Some(device_stored)
    );

    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{}/{}", family.path, row_update),
        Some(json!({(reference): device_hidden.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "{}: a changed reference to an unreadable Device is refused",
        family.name_label
    );
    assert_eq!(
        stored_reference(&pool, family, row_update).await?,
        Some(device_stored),
        "the refused update stored nothing"
    );

    let (status, cleared) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{}/{}", family.path, row_update),
        Some(json!({(reference): Value::Null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    match family.kind {
        Kind::DeviceBay => {
            assert_eq!(
                cleared[reference],
                Value::Null,
                "{}: an explicit null clears the reference",
                family.name_label
            );
            assert_eq!(stored_reference(&pool, family, row_update).await?, None);
        }
        Kind::VirtualChassis => {
            assert_eq!(
                stored_reference(&pool, family, row_update).await?,
                Some(device_stored),
                "the chassis payload has no nullable-patch deserializer: null keeps"
            );
        }
    }

    let (status, replaced) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{}/{}", family.path, row_update),
        Some(json!({(reference): device_replace.to_string()})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        replaced[reference],
        json!(device_replace.to_string()),
        "{}: an id sets the reference",
        family.name_label
    );
    assert_eq!(
        stored_reference(&pool, family, row_update).await?,
        Some(device_replace)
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
        json!({}),
        "{}: an update never rewrites the stored custom fields",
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
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "{}: a missing row keeps the 404 contract",
        family.name_label
    );

    // Update and Delete are their own decisions.
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "PUT",
        &format!("{}/{}", family.path, row_update),
        Some(json!({"description": "must-not-persist"})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Update grant is refused");
    assert!(
        !stored_text(&pool, family, row_update, "description")
            .await?
            .starts_with("must-not-persist")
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
    assert_eq!(
        row_count_named(&pool, family, &renamed).await?,
        1,
        "the refused delete kept the row"
    );

    // Delete is its own decision; a missing row keeps the idempotent 204.
    // Neither table has an inbound foreign key, so the shared guard cannot be
    // blocked here; the idempotent contract is the reachable removal behaviour.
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

    // Bulk create keeps the batch/savepoint contract: one real constraint failure
    // and one refused reference roll back alone while the allowed items commit.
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
                create_payload(family, device_visible, None, &bulk_ok_1),
                create_payload(family, device_visible, None, &bulk_too_long),
                // A bay's owning Device is its host column; a chassis has no host
                // column, so its refused reference is `master_id`. One trusted
                // family branch keeps the refused item real for both contracts.
                create_payload(
                    family,
                    device_hidden,
                    (family.kind == Kind::VirtualChassis).then_some(device_hidden),
                    &bulk_denied,
                ),
                create_payload(family, device_visible, None, &bulk_ok_2),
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
    for item in bulk["created"].as_array().ok_or("bulk created")? {
        assert_eq!(
            response_keys(item),
            expected_keys(family),
            "{}: a created item renders the exact payload shape",
            family.name_label
        );
    }
    assert_eq!(row_count_named(&pool, family, &bulk_ok_1).await?, 1);
    assert_eq!(row_count_named(&pool, family, &bulk_ok_2).await?, 1);
    assert_eq!(
        row_count_named(&pool, family, &bulk_denied).await?,
        0,
        "a refused item leaves no partial row"
    );
    assert_eq!(
        row_count_prefix(&pool, family, &bulk_prefix).await?,
        2,
        "only the two allowed items persisted"
    );

    // A caller without Create writes nothing; the envelope stays per-item.
    let no_create_item = format!("{namespace}-no-create");
    let (status, no_create_bulk) = request(
        &harness.app,
        &outsider_cookie,
        "POST",
        &format!("{}/bulk", family.path),
        Some(json!({
            "items": [
                create_payload(family, device_visible, None, &no_create_item),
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
        row_count_named(&pool, family, &no_create_item).await?,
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
            "name": format!("pip368 {prefix} wait token {suffix}"),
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
    let name_before = stored_text(&pool, family, row_update, "name").await?;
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
        "{}: the active token lost Update and is refused",
        family.name_label
    );
    assert_eq!(
        denial["code"],
        json!("TOKEN_SCOPE_DENIED"),
        "the canonical scope denial, not an auth or validation failure"
    );
    assert!(
        !stored_text(&pool, family, row_update, "description")
            .await?
            .starts_with("must-not-persist"),
        "the denied write stored nothing"
    );
    assert_eq!(
        stored_text(&pool, family, row_update, "name").await?,
        name_before,
        "the denied write stored nothing"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_bay_read_scope_and_token_ceiling() -> TestResult {
    run_read_scope(DEVICE_BAYS, "pip368_bay_read").await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_chassis_read_scope_and_token_ceiling() -> TestResult {
    run_read_scope(VIRTUAL_CHASSIS, "pip368_chassis_read").await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_bay_writer_authority_echo_and_bulk() -> TestResult {
    run_writers(DEVICE_BAYS, "pip368_bay_write").await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_chassis_writer_authority_echo_and_bulk() -> TestResult {
    run_writers(VIRTUAL_CHASSIS, "pip368_chassis_write").await
}

/// The virtual-chassis response uses the same canonical custom-field masking
/// owner as list/detail/create/update/bulk, under its own `dcim.virtualchassis`
/// token: a real classified secret is masked, a real plain value is exposed, an
/// unknown stored key is not, and the stored document/binding survive.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_chassis_custom_field_masking() -> TestResult {
    let harness = isolated_app::harness("pip368_chassis_cf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let namespace = format!("pip368chassiscf-{suffix}");
    let name = format!("{namespace}-row");

    // `seed_row` ignores the Device argument for the chassis branch.
    let row = seed_row(&pool, VIRTUAL_CHASSIS, Uuid::now_v7(), None, None, &name).await?;

    let secret_field = format!("virtual_chassis_secret_{}", unique_suffix());
    let note_field = format!("virtual_chassis_note_{}", unique_suffix());
    create_virtual_chassis_field(&harness, &secret_field, true).await?;
    create_virtual_chassis_field(&harness, &note_field, false).await?;
    let mut set = Map::new();
    set.insert(secret_field.clone(), json!("virtual-chassis-secret-value"));
    set.insert(note_field.clone(), json!("plain-value"));
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token(
            "dcim.virtualchassis",
            &set,
            piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
                existing_values: json!({"pip368": "keep-me"}),
                entity_id: Some(row),
                ..Default::default()
            },
        )
        .await?;
    sqlx::query("UPDATE dcim_virtualchassis SET custom_field_data = $2 WHERE id = $1")
        .bind(row)
        .bind(outcome.custom_field_data.clone())
        .execute(&pool)
        .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(row, outcome.secret_intents)
        .await?;

    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{}/{}", VIRTUAL_CHASSIS.path, row),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response_keys(&detail), expected_keys(VIRTUAL_CHASSIS));
    assert_eq!(
        detail["custom_fields"][&secret_field],
        json!("****"),
        "the detail uses the canonical masked secret"
    );
    assert_eq!(detail["custom_fields"][&note_field], json!("plain-value"));
    assert!(
        detail["custom_fields"].get("pip368").is_none(),
        "a stored key with no definition is not exposed"
    );

    let (status, page) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{}?limit=100&search={name}", VIRTUAL_CHASSIS.path),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let page_item = page["items"]
        .as_array()
        .ok_or("chassis custom-field page")?
        .iter()
        .find(|item| item["id"] == json!(row.to_string()))
        .ok_or("chassis custom-field row in page")?;
    assert_eq!(page_item["custom_fields"][&secret_field], json!("****"));
    assert_eq!(
        page_item["custom_fields"][&note_field],
        json!("plain-value")
    );

    let (status, updated) = request(
        &harness.app,
        &harness.cookie,
        "PUT",
        &format!("{}/{}", VIRTUAL_CHASSIS.path, row),
        Some(json!({"description": "cf-updated"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["custom_fields"][&secret_field], json!("****"));
    assert_eq!(updated["custom_fields"][&note_field], json!("plain-value"));

    let created_name = format!("{namespace}-created");
    let (status, created) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        VIRTUAL_CHASSIS.path,
        Some(json!({"name": created_name})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        created["custom_fields"],
        json!({(secret_field.clone()): Value::Null, (note_field.clone()): Value::Null}),
        "a new chassis exposes both definitions unset, never a stored secret"
    );

    let bulk_name = format!("{namespace}-bulk");
    let (status, bulk) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{}/bulk", VIRTUAL_CHASSIS.path),
        Some(json!({"items": [{"name": bulk_name}]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let bulk_item = bulk["created"]
        .as_array()
        .and_then(|items| items.first())
        .ok_or("bulk chassis echo")?;
    assert_eq!(
        bulk_item["custom_fields"],
        json!({(secret_field.clone()): Value::Null, (note_field.clone()): Value::Null})
    );

    let (stored, bindings): (Value, i64) = sqlx::query_as(
        "SELECT vc.custom_field_data, \
                (SELECT count(*) FROM secret_usage_binding b \
                 WHERE b.consumer_type = $2 AND b.consumer_id = vc.id AND b.field_key = $3) \
         FROM dcim_virtualchassis vc WHERE vc.id = $1",
    )
    .bind(row)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored["pip368"], json!("keep-me"));
    assert_eq!(stored[&note_field], json!("plain-value"));
    assert!(
        stored.get(&secret_field).is_none(),
        "the secret value never enters the JSONB column"
    );
    assert_eq!(bindings, 1, "the secret binding survives the response path");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The earlier items of a batch complete their own replay before a later item
/// waits on its reference lock. The batch re-decides every inserted candidate
/// immediately before the owning commit: authority narrowed during that wait
/// must roll the whole transaction back, not persist and return stale rows.
async fn run_batch_late_replay(family: Family, prefix: &str) -> TestResult {
    let harness = isolated_app::harness(prefix, 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, _) = common::seed_device(&pool, &format!("{prefix}-{suffix}-a")).await?;
    let (device_b, _) = common::seed_device(&pool, &format!("{prefix}-{suffix}-b")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, &format!("{prefix}-writer")).await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 {prefix} create {writer}"),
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
            &format!("pip368 {prefix} refs {writer}"),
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
            "name": format!("pip368 {prefix} token {suffix}"),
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

    let names = format!("p368late{}-{suffix}", family.name_label);
    let first = format!("{names}-1");
    let second = format!("{names}-2");
    let item = |device: Uuid, name: &str| match family.kind {
        Kind::DeviceBay => json!({
            "device_id": device.to_string(),
            "name": name,
        }),
        Kind::VirtualChassis => json!({
            "name": name,
            "master_id": device.to_string(),
        }),
    };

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

    let pending_body =
        json!({"items": [item(device_a, &first), item(device_b, &second)]}).to_string();
    let pending = axum::http::Request::builder()
        .method("POST")
        .uri(format!("{}/bulk", family.path))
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
                let sql = format!(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                     WHERE l.pid = $1 AND l.granted AND l.mode = 'RowExclusiveLock' \
                       AND l.relation = '{}'::regclass)",
                    family.table
                );
                let inserted: bool = sqlx::query_scalar(family_sql(sql))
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
        row_count_prefix(&pool, family, &names).await?,
        0,
        "the abandoned batch must not commit its earlier item: status={denial_status} created={created:?}"
    );
    assert_eq!(
        denial_status,
        StatusCode::FORBIDDEN,
        "{}: the batch replay must refuse the narrowed first item: {denial}",
        family.name_label
    );
    assert_eq!(
        denial["code"],
        json!("TOKEN_SCOPE_DENIED"),
        "the canonical current-scope denial, not a generic refusal"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_bays_bulk_replays_earlier_candidates_before_commit() -> TestResult {
    run_batch_late_replay(DEVICE_BAYS, "pip368_bay_late").await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_chassis_bulk_replays_earlier_candidates_before_commit() -> TestResult {
    run_batch_late_replay(VIRTUAL_CHASSIS, "pip368_chassis_late").await
}
