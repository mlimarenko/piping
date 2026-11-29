//! PIP-368: contact assignments (`tenancy.contactassignment`) are read through
//! the caller's typed Inventory row predicate, and the target label of each row
//! is decided by its target class's own read — including the
//! `Read × CONNECTION_TARGET` ceiling for a Device or VirtualMachine target. A
//! withheld target keeps the assignment row, the stored `object_id` and the
//! stored `object_type`, and loses only the label.
//!
//! The route mount is `/api/v1/inventory/contact-assignments`; create and update
//! are `deny_unknown_fields` payloads and `object_type` is the NetBox
//! `app_label.model` string resolved against the allowed contactable set. Every
//! case uses the real router, the real policy engine and the canonical
//! `MutationAccess` adapter; no policy interpreter is simulated here.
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

const ASSIGNMENTS: &str = "/api/v1/inventory/contact-assignments";
const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// The exact assignment surface: the row id, the materialized target projection
/// and the three stored columns.
const ASSIGNMENT_KEYS: [&str; 5] = ["contact_id", "id", "object", "priority", "role_id"];

/// The exact target projection; `label` is nullable because it is its own
/// decision.
const OBJECT_KEYS: [&str; 3] = ["label", "object_id", "object_type"];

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

/// One `Read` policy for `user` over the given resource types and resource
/// patterns.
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

async fn publish_policy(app: &Router, admin: &str, body: &Value) -> TestResult<()> {
    let payload = body.to_string();
    let (status, response) = common::request_with_auth(
        app,
        "POST",
        POLICIES,
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if !status.is_success() {
        return Err(format!("policy create answered {status}: {response:?}").into());
    }
    Ok(())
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

/// An Inventory label read on the given objects.
fn inventory_read(user: Uuid, name: &str, ids: &[Uuid]) -> Value {
    read_policy(
        user,
        name,
        &["inventory"],
        ids.iter().map(|id| format!("inventory:{id}")).collect(),
    )
}

/// The canonical `Read × CONNECTION_TARGET` grant on exactly one host.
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

async fn bearer_request(
    app: &Router,
    bearer: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> TestResult<(StatusCode, Value)> {
    let payload = body.map(|value| value.to_string());
    let (status, bytes) =
        common::request_with_auth(app, method, path, payload.as_deref(), None, Some(bearer))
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

fn object_of<'a>(body: &'a Value, id: Uuid) -> &'a Value {
    body["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"] == json!(id.to_string()))
        })
        .unwrap_or(&Value::Null)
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

async fn seed_contact(pool: &PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_contact \
         (id, custom_field_data, name, title, phone, email, address, comments, link, description) \
         VALUES ($1, '{}'::jsonb, $2, '', '', '', '', '', '', '')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_contact_role(pool: &PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_contactrole \
         (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_site(pool: &PgPool, id: Uuid, name: &str) -> TestResult<()> {
    sqlx::query(
        "INSERT INTO dcim_site \
         (id, custom_field_data, name, slug, status, facility, description, \
          physical_address, shipping_address, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, 'active', '', '', '', '', '')",
    )
    .bind(id)
    .bind(name)
    .bind(format!("{name}-slug"))
    .execute(pool)
    .await?;
    Ok(())
}

async fn seed_region(pool: &PgPool, id: Uuid, name: &str) -> TestResult<()> {
    sqlx::query(
        "INSERT INTO dcim_region \
         (id, custom_field_data, name, slug, description, lft, rght, tree_id, level, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, '', 1, 2, 1, 0, '')",
    )
    .bind(id)
    .bind(name)
    .bind(format!("{name}-slug"))
    .execute(pool)
    .await?;
    Ok(())
}

async fn seed_virtual_machine(pool: &PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO virtualization_virtualmachine (id,name,custom_field_data,status,comments,\
         description,interface_count,virtual_disk_count,serial,start_on_boot) \
         VALUES ($1,$2,'{}','active','','',0,0,'','default')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_assignment(
    pool: &PgPool,
    content_type: Uuid,
    object_id: Uuid,
    contact_id: Uuid,
    role_id: Uuid,
    priority: Option<&str>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_contactassignment \
         (id, object_type_id, object_id, contact_id, role_id, priority, custom_field_data, tags) \
         VALUES ($1, $2, $3, $4, $5, $6, '{}'::jsonb, '{}')",
    )
    .bind(id)
    .bind(content_type)
    .bind(object_id)
    .bind(contact_id)
    .bind(role_id)
    .bind(priority)
    .execute(pool)
    .await?;
    Ok(id)
}

/// The stored structural references of one assignment row.
async fn stored_references(
    pool: &PgPool,
    id: Uuid,
) -> TestResult<(Uuid, Uuid, Uuid, Uuid, Option<String>)> {
    Ok(sqlx::query_as(
        "SELECT object_type_id, object_id, contact_id, role_id, priority \
         FROM tenancy_contactassignment WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?)
}

async fn assignments_targeting(
    pool: &PgPool,
    content_type: Uuid,
    object_id: Uuid,
) -> TestResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM tenancy_contactassignment \
         WHERE object_type_id = $1 AND object_id = $2",
    )
    .bind(content_type)
    .bind(object_id)
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn contact_assignment_read_scope_targets_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_car", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let site_content_type = content_type_id(&pool, "dcim", "site").await?;
    let device_content_type = content_type_id(&pool, "dcim", "device").await?;
    let vm_content_type = content_type_id(&pool, "virtualization", "virtualmachine").await?;

    let site_a = Uuid::now_v7();
    let site_a_name = format!("pip368car-{suffix}-site-a");
    seed_site(&pool, site_a, &site_a_name).await?;
    let site_b = Uuid::now_v7();
    let site_b_name = format!("pip368car-{suffix}-site-b");
    seed_site(&pool, site_b, &site_b_name).await?;
    let (device, device_name) = common::seed_device(&pool, "pip368car").await?;
    let vm = seed_virtual_machine(&pool, &format!("pip368car-{suffix}-vm")).await?;

    let contact_a = seed_contact(&pool, &format!("pip368car-{suffix}-contact-a")).await?;
    let contact_b = seed_contact(&pool, &format!("pip368car-{suffix}-contact-b")).await?;
    let role_a = seed_contact_role(&pool, &format!("pip368car-{suffix}-role-a")).await?;
    let role_b = seed_contact_role(&pool, &format!("pip368car-{suffix}-role-b")).await?;

    let row_site_a = seed_assignment(
        &pool,
        site_content_type,
        site_a,
        contact_a,
        role_a,
        Some("primary"),
    )
    .await?;
    let row_site_b = seed_assignment(
        &pool,
        site_content_type,
        site_b,
        contact_a,
        role_a,
        Some("secondary"),
    )
    .await?;
    let row_device = seed_assignment(
        &pool,
        device_content_type,
        device,
        contact_b,
        role_a,
        Some("tertiary"),
    )
    .await?;
    let row_vm = seed_assignment(&pool, vm_content_type, vm, contact_b, role_b, None).await?;
    // A stored row the caller may not read.
    let row_hidden = seed_assignment(
        &pool,
        site_content_type,
        site_a,
        contact_b,
        role_b,
        Some("hidden"),
    )
    .await?;
    let visible_rows = [row_site_a, row_site_b, row_device, row_vm];

    // The admin read is the full canonical projection: exact key sets, structural
    // reference and resolved label.
    let (status, admin_detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{row_site_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "admin detail: {admin_detail}");
    assert_eq!(response_keys(&admin_detail), ASSIGNMENT_KEYS.to_vec());
    assert_eq!(response_keys(&admin_detail["object"]), OBJECT_KEYS.to_vec());
    assert_eq!(admin_detail["object"]["object_type"], json!("dcim.site"));
    assert_eq!(
        admin_detail["object"]["object_id"],
        json!(site_a.to_string())
    );
    assert_eq!(admin_detail["object"]["label"], json!(site_a_name.as_str()));

    // The assignment rows alone: every granted row is visible, no label is
    // resolved, and every structural reference survives.
    let (reader, reader_username) = seed_restricted_user(&pool, "pip368-car").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(reader, &format!("pip368 car rows {reader}"), &visible_rows),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the row grants answer a page: {page}"
    );
    assert_eq!(total(&page), 4, "only the granted rows count: {page}");
    assert_eq!(item_ids(&page).len(), 4);
    assert!(
        !item_ids(&page).contains(&row_hidden.to_string()),
        "a row outside the predicate is absent"
    );
    let site_a_row = object_of(&page, row_site_a);
    assert_eq!(
        site_a_row["object"]["object_type"],
        json!("dcim.site"),
        "the target type stays structural"
    );
    assert_eq!(site_a_row["object"]["object_id"], json!(site_a.to_string()));
    assert!(
        site_a_row["object"]["label"].is_null(),
        "an unreadable target label is withheld: {site_a_row}"
    );

    // The site class read resolves exactly its own label; the sibling site stays
    // masked and the row keeps its structural target.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(reader, &format!("pip368 car site {reader}"), &[site_a]),
    )
    .await?;
    let (status, with_site) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&with_site), 4);
    assert_eq!(
        object_of(&with_site, row_site_a)["object"]["label"],
        json!(site_a_name.as_str())
    );
    assert!(
        object_of(&with_site, row_site_b)["object"]["label"].is_null(),
        "the site grant does not cover another site"
    );
    assert_eq!(
        object_of(&with_site, row_site_b)["object"]["object_id"],
        json!(site_b.to_string())
    );

    // A Device target needs both its Inventory row read and the connection-target
    // ceiling: the Inventory leg alone keeps the label withheld.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(reader, &format!("pip368 car device {reader}"), &[device]),
    )
    .await?;
    let (status, device_read) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{row_device}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "withheld label stays a 200 read");
    assert_eq!(
        device_read["object"]["object_id"],
        json!(device.to_string())
    );
    assert!(
        device_read["object"]["label"].is_null(),
        "the Device Inventory read alone does not disclose a host label: {device_read}"
    );
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(reader, &format!("pip368 car ct {reader}"), device),
    )
    .await?;
    let (status, device_ct) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{row_device}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        device_ct["object"]["label"],
        json!(device_name.as_str()),
        "both host legs resolve the label: {device_ct}"
    );

    // The VirtualMachine target has the same two legs.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(reader, &format!("pip368 car vm {reader}"), &[vm]),
    )
    .await?;
    let (status, vm_read) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{row_vm}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        vm_read["object"]["label"].is_null(),
        "the VirtualMachine Inventory read alone does not disclose its label: {vm_read}"
    );
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(reader, &format!("pip368 car vm ct {reader}"), vm),
    )
    .await?;
    let (status, vm_ct) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{row_vm}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        vm_ct["object"]["label"],
        json!(format!("pip368car-{suffix}-vm").as_str()),
        "both VirtualMachine legs resolve the label: {vm_ct}"
    );

    // Search, filters, ordering and the empty-page total fallback all run over the
    // scoped candidate set only.
    let (status, by_contact) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=100&search=contact-a"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&by_contact),
        2,
        "the hidden row is not searchable: {by_contact}"
    );
    let (status, by_priority) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=100&search=tertiary"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&by_priority), vec![row_device.to_string()]);
    let (status, by_type) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=100&content_type={site_content_type}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let mut site_ids = item_ids(&by_type);
    site_ids.sort();
    let mut expected_sites = vec![row_site_a.to_string(), row_site_b.to_string()];
    expected_sites.sort();
    assert_eq!(site_ids, expected_sites);
    let (status, by_object) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=100&object_id={site_b}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&by_object), vec![row_site_b.to_string()]);
    let (status, by_contact_id) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=100&contact_id={contact_b}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let mut contact_b_ids = item_ids(&by_contact_id);
    contact_b_ids.sort();
    let mut expected_contact_b = vec![row_device.to_string(), row_vm.to_string()];
    expected_contact_b.sort();
    assert_eq!(contact_b_ids, expected_contact_b);
    let (status, by_role) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=100&role_id={role_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_role), 3);
    let (status, by_priority_filter) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=100&priority=primary,secondary"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_priority_filter), 2);

    let (status, first_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=2&offset=0&sort=priority&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        item_ids(&first_page),
        vec![row_site_a.to_string(), row_site_b.to_string()]
    );
    let (status, second_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=2&offset=2&sort=priority&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        item_ids(&second_page),
        vec![row_device.to_string(), row_vm.to_string()]
    );
    assert_eq!(
        total(&second_page),
        4,
        "the offset page keeps the scoped total"
    );
    let (status, offset_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=2&offset=4&sort=priority&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(offset_page["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        total(&offset_page),
        4,
        "the empty-offset fallback keeps the scoped total: {offset_page}"
    );

    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{row_hidden}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a row outside the predicate is indistinguishable from a missing one"
    );

    // No applicable read grant is a refusal; a granted-but-empty scope is an empty
    // page, not a 403.
    let (outsider, outsider_username) = seed_restricted_user(&pool, "pip368-car-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_username).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{row_site_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_username) = seed_restricted_user(&pool, "pip368-car-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 car empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_username).await?;
    let (status, empty_page) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=10"),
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
        &format!("{ASSIGNMENTS}/{row_site_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A personal token narrows the rows to its own read ceiling.
    let (status, token_body) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 car token {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{row_site_a}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "token created");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let (status, scoped) = bearer_request(
        &harness.app,
        &bearer,
        "GET",
        &format!("{ASSIGNMENTS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&scoped), 1, "the token ceiling selects one row");
    assert_eq!(item_ids(&scoped), vec![row_site_a.to_string()]);
    let (status, _) = bearer_request(
        &harness.app,
        &bearer,
        "GET",
        &format!("{ASSIGNMENTS}/{row_site_b}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a row outside the token scope is hidden"
    );
    let (status, scoped_detail) = bearer_request(
        &harness.app,
        &bearer,
        "GET",
        &format!("{ASSIGNMENTS}/{row_site_a}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a row inside the token scope stays readable"
    );
    assert_eq!(
        scoped_detail["object"]["object_type"],
        json!("dcim.site"),
        "the structural target survives the token ceiling"
    );
    assert!(
        scoped_detail["object"]["label"].is_null(),
        "the token names only the assignment id, so the target label stays its own scope: {scoped_detail}"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn contact_assignment_writer_authority_targets_echo_bulk_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_caw", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let site_content_type = content_type_id(&pool, "dcim", "site").await?;
    let region_content_type = content_type_id(&pool, "dcim", "region").await?;

    // `shared` exists as a site only: no region row carries that id, so the
    // readable site row cannot stand in for a region target. `shared_region` is a
    // different region row. `site_y` and `site_w` carry no grant for the writer.
    let shared = Uuid::now_v7();
    let shared_site_name = format!("pip368caw-{suffix}-site-shared");
    seed_site(&pool, shared, &shared_site_name).await?;
    let shared_region = Uuid::now_v7();
    seed_region(&pool, shared_region, &format!("pip368caw-{suffix}-region")).await?;
    let site_y = Uuid::now_v7();
    seed_site(&pool, site_y, &format!("pip368caw-{suffix}-site-y")).await?;
    let site_z = Uuid::now_v7();
    seed_site(&pool, site_z, &format!("pip368caw-{suffix}-site-z")).await?;
    let site_v = Uuid::now_v7();
    let site_v_name = format!("pip368caw-{suffix}-site-v");
    seed_site(&pool, site_v, &site_v_name).await?;
    let site_w = Uuid::now_v7();
    seed_site(&pool, site_w, &format!("pip368caw-{suffix}-site-w")).await?;
    let (device, device_name) = common::seed_device(&pool, "pip368caw").await?;

    let contact_a = seed_contact(&pool, &format!("pip368caw-{suffix}-contact-a")).await?;
    let contact_b = seed_contact(&pool, &format!("pip368caw-{suffix}-contact-b")).await?;
    let role_a = seed_contact_role(&pool, &format!("pip368caw-{suffix}-role-a")).await?;
    let role_b = seed_contact_role(&pool, &format!("pip368caw-{suffix}-role-b")).await?;

    // Admin-owned fixtures: a stored row whose contact, role and target the writer
    // may not read, a second row for the token ceiling, a device-target row for the
    // echo ceiling and a deletable row.
    let (status, admin_row) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        ASSIGNMENTS,
        Some(json!({
            "object_type": "dcim.site",
            "object_id": site_y.to_string(),
            "contact_id": contact_b.to_string(),
            "role_id": role_b.to_string(),
            "priority": "primary",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "admin row: {admin_row}");
    let admin_row_id = Uuid::parse_str(admin_row["id"].as_str().ok_or("admin row id")?)?;
    let (status, other_row) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        ASSIGNMENTS,
        Some(json!({
            "object_type": "dcim.site",
            "object_id": site_y.to_string(),
            "contact_id": contact_a.to_string(),
            "role_id": role_a.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "other row: {other_row}");
    let other_row_id = Uuid::parse_str(other_row["id"].as_str().ok_or("other row id")?)?;
    let (status, device_row) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        ASSIGNMENTS,
        Some(json!({
            "object_type": "dcim.device",
            "object_id": device.to_string(),
            "contact_id": contact_a.to_string(),
            "role_id": role_a.to_string(),
            "priority": "device",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "device row: {device_row}");
    let device_row_id = Uuid::parse_str(device_row["id"].as_str().ok_or("device row id")?)?;
    let (status, delete_row) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        ASSIGNMENTS,
        Some(json!({
            "object_type": "dcim.site",
            "object_id": site_y.to_string(),
            "contact_id": contact_b.to_string(),
            "role_id": role_a.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "delete row: {delete_row}");
    let delete_row_id = Uuid::parse_str(delete_row["id"].as_str().ok_or("delete row id")?)?;

    let (writer, writer_username) = seed_restricted_user(&pool, "pip368-caw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 caw create {writer}"),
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
            &format!("pip368 caw update {writer}"),
            &["UPDATE"],
            &[admin_row_id, other_row_id, device_row_id],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 caw delete {writer}"),
            &["DELETE"],
            &[delete_row_id],
        ),
    )
    .await?;
    // The readable references of a create or an update. `shared` is a site row;
    // no region row carries that id, so the site grant cannot stand in for a
    // region target. The stored references of `admin_row` are not readable.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 caw refs {writer}"),
            &[contact_a, role_a, shared, site_z, site_v, device],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_username).await?;

    // An authorized create of a real typed target resolves its stored echo label.
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        ASSIGNMENTS,
        Some(json!({
            "object_type": "dcim.site",
            "object_id": shared.to_string(),
            "contact_id": contact_a.to_string(),
            "role_id": role_a.to_string(),
            "priority": "created",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert_eq!(created["object"]["object_type"], json!("dcim.site"));
    assert_eq!(created["object"]["object_id"], json!(shared.to_string()));
    assert_eq!(
        created["object"]["label"],
        json!(shared_site_name.as_str()),
        "the echo label is the target's current read"
    );

    // The same UUID under another content type is a different reference: no region
    // row carries it, so the readable site row cannot satisfy the region target.
    let (status, body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        ASSIGNMENTS,
        Some(json!({
            "object_type": "dcim.region",
            "object_id": shared.to_string(),
            "contact_id": contact_a.to_string(),
            "role_id": role_a.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the site row does not satisfy a region target: {body}"
    );
    let region_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_region WHERE id = $1")
        .bind(shared)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        region_rows, 0,
        "no region row carries the site's id, so the typed reference has no target"
    );
    assert_eq!(
        assignments_targeting(&pool, region_content_type, shared).await?,
        0
    );

    // A real but unreadable target is refused and stores no row.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        ASSIGNMENTS,
        Some(json!({
            "object_type": "dcim.site",
            "object_id": site_y.to_string(),
            "contact_id": contact_a.to_string(),
            "role_id": role_a.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable target refuses the create"
    );
    assert_eq!(
        assignments_targeting(&pool, site_content_type, site_y).await?,
        3,
        "the refused create stored no row"
    );

    // An unreadable contact or role is refused too.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        ASSIGNMENTS,
        Some(json!({
            "object_type": "dcim.site",
            "object_id": site_z.to_string(),
            "contact_id": contact_b.to_string(),
            "role_id": role_a.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable contact refuses the create"
    );
    assert_eq!(
        assignments_targeting(&pool, site_content_type, site_z).await?,
        0
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        ASSIGNMENTS,
        Some(json!({
            "object_type": "dcim.site",
            "object_id": site_z.to_string(),
            "contact_id": contact_a.to_string(),
            "role_id": role_b.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable role refuses the create"
    );
    assert_eq!(
        assignments_targeting(&pool, site_content_type, site_z).await?,
        0
    );

    // The allowed object_type set and the required target existence keep their
    // established refusals.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        ASSIGNMENTS,
        Some(json!({
            "object_type": "dcim.rack",
            "object_id": site_z.to_string(),
            "contact_id": contact_a.to_string(),
            "role_id": role_a.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unknown object_type");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        ASSIGNMENTS,
        Some(json!({
            "object_type": "dcim.site",
            "object_id": Uuid::now_v7().to_string(),
            "contact_id": contact_a.to_string(),
            "role_id": role_a.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a missing target row");

    // Mutation-only update: a changed priority on a row whose contact, role and
    // target the writer cannot read needs no reference read, and the echo keeps
    // the structural target while withholding its label.
    let (status, mutation_only) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{ASSIGNMENTS}/{admin_row_id}"),
        Some(json!({"priority": "secondary"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "mutation-only update: {mutation_only}"
    );
    assert_eq!(mutation_only["priority"], json!("secondary"));
    assert_eq!(mutation_only["object"]["object_type"], json!("dcim.site"));
    assert_eq!(
        mutation_only["object"]["object_id"],
        json!(site_y.to_string())
    );
    assert!(
        mutation_only["object"]["label"].is_null(),
        "an unread stored target label stays withheld: {mutation_only}"
    );

    // Re-sending the stored (unreadable) references is unchanged: no new read is
    // required and the row keeps them.
    let (status, same_refs) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{ASSIGNMENTS}/{admin_row_id}"),
        Some(json!({
            "contact_id": contact_b.to_string(),
            "role_id": role_b.to_string(),
            "priority": "tertiary",
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "unchanged references need no new read: {same_refs}"
    );
    let (_, _, stored_contact, stored_role, _) = stored_references(&pool, admin_row_id).await?;
    assert_eq!(stored_contact, contact_b);
    assert_eq!(stored_role, role_b);

    // A newly attached readable reference is accepted.
    let (status, moved) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{ASSIGNMENTS}/{admin_row_id}"),
        Some(json!({"contact_id": contact_a.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the readable contact is accepted: {moved}"
    );
    assert_eq!(moved["contact_id"], json!(contact_a.to_string()));

    // A newly attached unreadable reference is refused and the stored row stays.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{ASSIGNMENTS}/{admin_row_id}"),
        Some(json!({"contact_id": contact_b.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a newly attached unreadable contact is refused"
    );
    assert_eq!(
        stored_references(&pool, admin_row_id).await?.2,
        contact_a,
        "the refused update left the contact unchanged"
    );

    // A changed typed target is decided on its own class: the readable site is
    // accepted, the region with the same UUID is not. `site_v` is used so the
    // moved row keeps a unique `(type, object, contact, role)` tuple.
    let (status, moved_target) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{ASSIGNMENTS}/{admin_row_id}"),
        Some(json!({
            "object_type": "dcim.site",
            "object_id": site_v.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the readable target is accepted: {moved_target}"
    );
    assert_eq!(moved_target["object"]["label"], json!(site_v_name.as_str()));
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{ASSIGNMENTS}/{admin_row_id}"),
        Some(json!({
            "object_type": "dcim.region",
            "object_id": shared.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the merged pair's type decides the target row"
    );
    let (stored_type, stored_object, _, _, _) = stored_references(&pool, admin_row_id).await?;
    assert_eq!(stored_type, site_content_type);
    assert_eq!(stored_object, site_v);

    // The echo label of a Device target needs the connection-target ceiling: the
    // Inventory read alone masks only the label.
    let (status, device_masked) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{ASSIGNMENTS}/{device_row_id}"),
        Some(json!({"priority": "device-no-ceiling"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "device update: {device_masked}");
    assert_eq!(
        device_masked["object"]["object_id"],
        json!(device.to_string())
    );
    assert!(
        device_masked["object"]["label"].is_null(),
        "the Device Inventory read alone masks the echo label: {device_masked}"
    );
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(writer, &format!("pip368 caw ct {writer}"), device),
    )
    .await?;
    let (status, device_labeled) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{ASSIGNMENTS}/{device_row_id}"),
        Some(json!({"priority": "device-with-ceiling"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "device update: {device_labeled}");
    assert_eq!(
        device_labeled["object"]["label"],
        json!(device_name.as_str()),
        "the current ceiling resolves the echo label: {device_labeled}"
    );

    // Delete is its own decision; a missing row keeps the idempotent 204 contract.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{ASSIGNMENTS}/{delete_row_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    assert_eq!(
        assignments_targeting(&pool, site_content_type, site_y).await?,
        1,
        "only `other_row` still targets the stored site"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{ASSIGNMENTS}/{delete_row_id}"),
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
        &format!("{ASSIGNMENTS}/{admin_row_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");

    // Bulk keeps the batch/savepoint contract: the refused items and the real
    // unique-constraint failure roll back alone while the allowed item commits.
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{ASSIGNMENTS}/bulk"),
        Some(json!({
            "items": [
                {"object_type": "dcim.site", "object_id": site_z.to_string(),
                 "contact_id": contact_a.to_string(), "role_id": role_a.to_string()},
                {"object_type": "dcim.site", "object_id": site_z.to_string(),
                 "contact_id": contact_b.to_string(), "role_id": role_a.to_string()},
                {"object_type": "dcim.region", "object_id": shared.to_string(),
                 "contact_id": contact_a.to_string(), "role_id": role_a.to_string()},
                {"object_type": "dcim.site", "object_id": site_z.to_string(),
                 "contact_id": contact_a.to_string(), "role_id": role_a.to_string()}
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(1));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(3));
    assert_eq!(
        assignments_targeting(&pool, site_content_type, site_z).await?,
        1,
        "the refused and duplicate items wrote nothing"
    );
    assert_eq!(
        bulk["created"][0]["object"]["label"],
        json!(format!("pip368caw-{suffix}-site-z").as_str()),
        "the bulk echo is rebuilt with its label: {bulk}"
    );

    // A caller without Create writes no row; the batch keeps its per-item
    // envelope rather than a 403.
    let (no_create, no_create_username) = seed_restricted_user(&pool, "pip368-caw-nc").await?;
    let _ = no_create;
    let no_create_cookie = login(&harness.app, &no_create_username).await?;
    let (status, no_create_bulk) = request(
        &harness.app,
        &no_create_cookie,
        "POST",
        &format!("{ASSIGNMENTS}/bulk"),
        Some(json!({
            "items": [{"object_type": "dcim.site", "object_id": site_w.to_string(),
                       "contact_id": contact_a.to_string(), "role_id": role_a.to_string()}],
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
        assignments_targeting(&pool, site_content_type, site_w).await?,
        0,
        "a no-Create bulk caller writes no row"
    );

    // A personal token narrower than its user's policy is a scope denial, not an
    // object-policy denial.
    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 caw ceiling token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{admin_row_id}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "ceiling token created");
    let ceiling_bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let (status, denial) = bearer_request(
        &harness.app,
        &ceiling_bearer,
        "PUT",
        &format!("{ASSIGNMENTS}/{other_row_id}"),
        Some(json!({"priority": "outside-token-scope"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the token narrows its user's grant: {denial}"
    );
    assert_eq!(
        denial["code"],
        json!("TOKEN_SCOPE_DENIED"),
        "the canonical scope denial, not an object-policy denial"
    );

    // An active personal token narrowed while it really waits on the owning graph
    // lock: the current decision refuses and nothing is stored.
    let (status, wait_token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 caw wait token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{admin_row_id}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "wait token created");
    let waiting_bearer = wait_token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let waiting_token_id = Uuid::parse_str(waiting_bearer.split('_').nth(1).ok_or("token id")?)?;
    let (_, _, _, _, priority_before) = stored_references(&pool, admin_row_id).await?;
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let pending_body = json!({"priority": format!("must-not-persist-{suffix}")}).to_string();
    let pending = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("{ASSIGNMENTS}/{admin_row_id}"))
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
        stored_references(&pool, admin_row_id).await?.4,
        priority_before,
        "the denied write stored nothing"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
