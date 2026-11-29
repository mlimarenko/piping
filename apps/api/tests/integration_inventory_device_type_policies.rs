//! PIP-368: device-type reads are filtered by the caller's typed Inventory row
//! predicate, and the two derived cooling-template counts are scoped by the
//! `Read` of their own child class instead of counting every attached row.
//!
//! The route mount is `/api/v1/inventory/device_types`. Device-type scoping is
//! coarse in the current policy matrix, so these fixtures seed typed
//! `object_type` policies directly and label that: the shape is not publicly
//! authorable yet and the matrix is unchanged. Every case is `#[ignore]` and
//! needs the isolated PostgreSQL/Redis fixture.
//!
//! The `device_type_write_*` cases cover the canonical writer: the stored row is
//! locked before any decision, metadata absent from the payload survives from
//! that locked original, and the response is the stored row with the caller's
//! own child-count scope.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use chrono::SubsecRound;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::custom_fields::domain::{
    CustomFieldType, FilterLogic, NewCustomFieldDefinition, UiEditable, UiVisible,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::application::InventoryMutationAuthorizer;
use piping_inventory_domain::inventory::domain::DeviceType;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::repository::{
    DeviceTypeChanges, DeviceTypeReadScope, DeviceTypeRepository,
};
use piping_inventory_domain::secrets::application::INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE;
use serde_json::{Map, Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const DEVICE_TYPES: &str = "/api/v1/inventory/device_types";
const DEVICE_TYPE_TOKEN: &str = "dcim.devicetype";
const MANUFACTURER_TOKEN: &str = "dcim.manufacturer";

/// The repository regression below is not a policy case: it drives the single
/// canonical writer directly, so this authorizer admits and the decisions it
/// replaces are covered by the router cases.
struct PermitAuthorizer;

impl InventoryMutationAuthorizer for PermitAuthorizer {
    fn authorize<'a>(
        &'a mut self,
        _connection: &'a mut sqlx::PgConnection,
        _action: piping_inventory_domain::access_control::domain::Action,
        _id: Uuid,
        _attributes: Value,
    ) -> futures_util::future::BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async { Ok(()) })
    }
}

async fn seed_restricted_user(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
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

async fn create_policy(app: &Router, admin: &str, body: Value) -> TestResult<()> {
    let payload = body.to_string();
    let (status, _) = common::request_with_auth(
        app,
        "POST",
        "/api/v1/admin/access-control/policies",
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

fn read_allow(user: Uuid, name: &str) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": ["READ"],
        "resource_types": ["inventory"],
        "resources": ["*"],
        "subjects": [format!("user:{user}")],
        "enabled": true
    })
}

fn inventory_deny(user: Uuid, name: &str, action: &str, resource: Uuid) -> Value {
    json!({
        "name": name,
        "effect": "deny",
        "actions": [action],
        "resource_types": ["inventory"],
        "resources": [format!("inventory:{resource}")],
        "subjects": [format!("user:{user}")],
        "enabled": true
    })
}

async fn bump_policy_cache() -> TestResult {
    let client = redis::Client::open(common::redis_url(Some(8))?)?;
    let mut connection = redis::aio::ConnectionManager::new(client).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut connection)
        .await?;
    Ok(())
}

/// A typed policy seeded directly. Device-type scoping is coarse, so the public
/// writer rejects `object_type`-discriminated policies for it; the fixture is
/// labelled for that reason and the cache is bumped.
async fn typed_policy(
    pool: &sqlx::PgPool,
    user: Uuid,
    name: &str,
    action: &str,
    token: &str,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) \
         VALUES ($1, $2, 'allow', $3, '[\"INVENTORY\"]'::jsonb, $4, $5, '[]'::jsonb, true)",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(json!([action]))
    .bind(json!({"attributes": {"object_type": token}}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await
}

/// A resource-scoped allow: the compiled predicate of every Inventory class is
/// exactly that row id, so a child class holding no such grant contributes no
/// row to a count.
async fn resource_read_allow(
    pool: &sqlx::PgPool,
    user: Uuid,
    name: &str,
    resources: &[Uuid],
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) \
         VALUES ($1, $2, 'allow', '[\"READ\"]'::jsonb, '[\"INVENTORY\"]'::jsonb, NULL, $3, $4, true)",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(json!([format!("user:{user}")]))
    .bind(json!(
        resources
            .iter()
            .map(|id| format!("inventory:{id}"))
            .collect::<Vec<_>>()
    ))
    .execute(pool)
    .await?;
    bump_policy_cache().await
}

/// A coarse Inventory allow with the given actions and every resource.
async fn inventory_allow(
    app: &Router,
    admin: &str,
    user: Uuid,
    name: &str,
    actions: &[&str],
) -> TestResult {
    create_policy(
        app,
        admin,
        json!({
            "name": name,
            "effect": "allow",
            "actions": actions,
            "resource_types": ["inventory"],
            "resources": ["inventory:*"],
            "subjects": [format!("user:{user}")],
            "enabled": true
        }),
    )
    .await
}

/// A real Tag row; the stored UUID is what a device type's `tags` column keeps.
async fn seed_tag(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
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

/// Two real cooling templates of each child class, attached to one device type.
async fn seed_cooling_templates(
    pool: &sqlx::PgPool,
    device_type: Uuid,
) -> TestResult<(Vec<Uuid>, Vec<Uuid>)> {
    let mut intake = Vec::new();
    let mut outflow = Vec::new();
    for index in 0..2 {
        let intake_id = Uuid::now_v7();
        let name = format!("intake-{index}-{}", unique_suffix());
        sqlx::query(
            "INSERT INTO dcim_coolingintaketemplate (id, name, label, description, device_type_id) \
             VALUES ($1, $2, $2, '', $3)",
        )
        .bind(intake_id)
        .bind(&name)
        .bind(device_type)
        .execute(pool)
        .await?;
        intake.push(intake_id);

        let outflow_id = Uuid::now_v7();
        let name = format!("outflow-{index}-{}", unique_suffix());
        sqlx::query(
            "INSERT INTO dcim_coolingoutflowtemplate (id, name, label, description, device_type_id) \
             VALUES ($1, $2, $2, '', $3)",
        )
        .bind(outflow_id)
        .bind(&name)
        .bind(device_type)
        .execute(pool)
        .await?;
        outflow.push(outflow_id);
    }
    Ok((intake, outflow))
}

async fn put_json(
    app: &Router,
    cookie: &str,
    path: &str,
    body: Value,
) -> TestResult<(StatusCode, Value)> {
    let payload = body.to_string();
    let (status, bytes) =
        common::request_with_auth(app, "PUT", path, Some(payload.as_str()), Some(cookie), None)
            .await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, value))
}

async fn delete_status(app: &Router, cookie: &str, path: &str) -> TestResult<StatusCode> {
    let (status, _) =
        common::request_with_auth(app, "DELETE", path, None, Some(cookie), None).await?;
    Ok(status)
}

async fn create_restricted_type(
    app: &Router,
    cookie: &str,
    manufacturer_id: Uuid,
    prefix: &str,
) -> TestResult<(StatusCode, Value)> {
    let model = format!("{prefix}-{}", unique_suffix());
    let payload = json!({
        "manufacturer_id": manufacturer_id.to_string(),
        "model": model,
        "slug": model
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        DEVICE_TYPES,
        Some(payload.as_str()),
        Some(cookie),
        None,
    )
    .await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, value))
}

async fn post_created(app: &Router, cookie: &str, path: &str, body: Value) -> TestResult<Value> {
    let payload = body.to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        path,
        Some(payload.as_str()),
        Some(cookie),
        None,
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("{path} create answered {status}").into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

async fn create_manufacturer(app: &Router, admin: &str, prefix: &str) -> TestResult<Uuid> {
    let name = format!("{prefix}-{}", unique_suffix());
    let value = post_created(
        app,
        admin,
        "/api/v1/inventory/manufacturers",
        json!({"name": name, "slug": name, "description": ""}),
    )
    .await?;
    Ok(Uuid::parse_str(
        value["id"].as_str().ok_or("manufacturer id")?,
    )?)
}

async fn create_device_type(
    app: &Router,
    admin: &str,
    manufacturer_id: Uuid,
    prefix: &str,
) -> TestResult<(Uuid, String)> {
    let model = format!("{prefix}-{}", unique_suffix());
    let value = post_created(
        app,
        admin,
        DEVICE_TYPES,
        json!({"manufacturer_id": manufacturer_id.to_string(), "model": model, "slug": model}),
    )
    .await?;
    Ok((
        Uuid::parse_str(value["id"].as_str().ok_or("device type id")?)?,
        model,
    ))
}

async fn get_json(app: &Router, cookie: &str, path: &str) -> TestResult<Value> {
    let (status, bytes) =
        common::request_with_auth(app, "GET", path, None, Some(cookie), None).await?;
    if !status.is_success() {
        return Err(format!("{path} answered {status}").into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

async fn get_status(app: &Router, cookie: &str, path: &str) -> TestResult<StatusCode> {
    let (status, _) = common::request_with_auth(app, "GET", path, None, Some(cookie), None).await?;
    Ok(status)
}

fn item_ids(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["id"].as_str().map(str::to_owned))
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

/// A resource-scoped deny hides that row from the page, the total, search, an
/// empty page and the detail; a typed READ allow admits the whole class, a
/// typed READ allow for another class admits no device type, and no applicable
/// grant is refused.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_type_read_scope_filters_page_search_total_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_device_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let manufacturer = create_manufacturer(&harness.app, &harness.cookie, "dt-scope-mfr").await?;
    let (visible, visible_model) =
        create_device_type(&harness.app, &harness.cookie, manufacturer, "type-visible").await?;
    let (denied, denied_model) =
        create_device_type(&harness.app, &harness.cookie, manufacturer, "type-denied").await?;
    let stored_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_devicetype WHERE id = $1")
        .bind(denied)
        .fetch_one(&pool)
        .await?;

    let (resource_user, resource_username) =
        seed_restricted_user(&pool, "pip368-device-type-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(resource_user, "pip368 device type read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(resource_user, "pip368 device type row deny", "READ", denied),
    )
    .await?;
    let cookie = login(&harness.app, &resource_username).await?;

    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_devicetype")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{DEVICE_TYPES}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored device type except the denied row is visible"
    );
    assert!(item_ids(&page).contains(&visible.to_string()));
    assert!(!item_ids(&page).contains(&denied.to_string()));

    let searched = get_json(
        &harness.app,
        &cookie,
        &format!("{DEVICE_TYPES}?search={denied_model}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&searched),
        0,
        "a denied device type must not match search"
    );
    assert!(item_ids(&searched).is_empty());

    let visible_search = get_json(
        &harness.app,
        &cookie,
        &format!("{DEVICE_TYPES}?search={visible_model}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&visible_search),
        1,
        "the visible row matches its own search"
    );
    assert_eq!(item_ids(&visible_search), vec![visible.to_string()]);

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{DEVICE_TYPES}?limit=1&offset=100"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{DEVICE_TYPES}/{denied}")).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{DEVICE_TYPES}/{visible}")).await?,
        StatusCode::OK
    );

    // The denied row is still stored: the exclusion is the scope, not a delete.
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_devicetype WHERE slug = $1")
        .bind(&stored_slug)
        .fetch_one(&pool)
        .await?;
    assert_eq!(stored, 1, "the denied device type row still exists");

    // Class scope: a typed READ allow for this object_type, with no coarse
    // Inventory read, admits every device type.
    let (class_user, class_username) =
        seed_restricted_user(&pool, "pip368-device-type-class").await?;
    typed_policy(
        &pool,
        class_user,
        "pip368 device type class read",
        "READ",
        DEVICE_TYPE_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = get_json(
        &harness.app,
        &class_cookie,
        &format!("{DEVICE_TYPES}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );

    // Class mismatch: a typed READ allow for another class admits no row here.
    let (other_user, other_username) =
        seed_restricted_user(&pool, "pip368-device-type-other").await?;
    typed_policy(
        &pool,
        other_user,
        "pip368 device type other class read",
        "READ",
        "dcim.site",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = get_json(
        &harness.app,
        &other_cookie,
        &format!("{DEVICE_TYPES}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no device type"
    );
    assert!(item_ids(&other_page).is_empty());
    assert_eq!(
        get_status(
            &harness.app,
            &other_cookie,
            &format!("{DEVICE_TYPES}/{visible}")
        )
        .await?,
        StatusCode::NOT_FOUND,
        "another class's read grant hides the detail"
    );

    // No applicable grant at all is refused, not rendered as an empty page.
    let (none_user, none_username) = seed_restricted_user(&pool, "pip368-device-type-none").await?;
    let _ = none_user;
    let none_cookie = login(&harness.app, &none_username).await?;
    assert_eq!(
        get_status(&harness.app, &none_cookie, DEVICE_TYPES).await?,
        StatusCode::FORBIDDEN
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The two exposed counts are the caller's view of the attached cooling
/// templates: a caller who may read the device type but no child class counts
/// zero, an independent child grant counts its own subset, and a hidden
/// manufacturer contributes no label while the structural id stays.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_type_child_counts_follow_child_read_scope() -> TestResult {
    let harness = isolated_app::harness("pip368_device_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let manufacturer = create_manufacturer(&harness.app, &harness.cookie, "dt-count-mfr").await?;
    let (device_type, _) =
        create_device_type(&harness.app, &harness.cookie, manufacturer, "type-counts").await?;
    let manufacturer_name: String =
        sqlx::query_scalar("SELECT name FROM dcim_manufacturer WHERE id = $1")
            .bind(manufacturer)
            .fetch_one(&pool)
            .await?;

    // Two real cooling templates per child class, written through the columns
    // this schema actually declares.
    let mut intake = Vec::new();
    let mut outflow = Vec::new();
    for index in 0..2 {
        let intake_id = Uuid::now_v7();
        let name = format!("intake-{index}-{}", unique_suffix());
        sqlx::query(
            "INSERT INTO dcim_coolingintaketemplate (id, name, label, description, device_type_id) \
             VALUES ($1, $2, $2, '', $3)",
        )
        .bind(intake_id)
        .bind(&name)
        .bind(device_type)
        .execute(&pool)
        .await?;
        intake.push(intake_id);

        let outflow_id = Uuid::now_v7();
        let name = format!("outflow-{index}-{}", unique_suffix());
        sqlx::query(
            "INSERT INTO dcim_coolingoutflowtemplate (id, name, label, description, device_type_id) \
             VALUES ($1, $2, $2, '', $3)",
        )
        .bind(outflow_id)
        .bind(&name)
        .bind(device_type)
        .execute(&pool)
        .await?;
        outflow.push(outflow_id);
    }
    let attached: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM dcim_coolingintaketemplate WHERE device_type_id = $1), \
                (SELECT count(*) FROM dcim_coolingoutflowtemplate WHERE device_type_id = $1)",
    )
    .bind(device_type)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        attached,
        (2, 2),
        "the fixture really attaches two templates of each class"
    );

    // Read the device type, read no child class and read no manufacturer.
    let (user, username) = seed_restricted_user(&pool, "pip368-device-type-counts").await?;
    typed_policy(
        &pool,
        user,
        "pip368 device type counts read",
        "READ",
        DEVICE_TYPE_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;
    let path = format!("{DEVICE_TYPES}?manufacturer_id={manufacturer}&limit=100");

    let page = get_json(&harness.app, &cookie, &path).await?;
    let row = item(&page, device_type);
    assert_eq!(row["id"], json!(device_type.to_string()));
    assert_eq!(
        row["cooling_intake_template_count"],
        json!(0),
        "no intake-template read counts no intake child"
    );
    assert_eq!(
        row["cooling_outflow_template_count"],
        json!(0),
        "no outflow-template read counts no outflow child"
    );
    assert_eq!(
        row["manufacturer_id"],
        json!(manufacturer.to_string()),
        "the structural manufacturer id stays on the row"
    );
    assert_eq!(
        row["manufacturer_name"],
        Value::Null,
        "a manufacturer the caller may not read contributes no label"
    );

    let detail = get_json(
        &harness.app,
        &cookie,
        &format!("{DEVICE_TYPES}/{device_type}"),
    )
    .await?;
    assert_eq!(detail["cooling_intake_template_count"], json!(0));
    assert_eq!(detail["cooling_outflow_template_count"], json!(0));

    // Independent child grants: exactly one template of each class is readable,
    // so each count is that subset — not the whole attachment.
    resource_read_allow(
        &pool,
        user,
        "pip368 device type one intake template",
        &[intake[0]],
    )
    .await?;
    resource_read_allow(
        &pool,
        user,
        "pip368 device type one outflow template",
        &[outflow[1]],
    )
    .await?;

    let page = get_json(&harness.app, &cookie, &path).await?;
    let row = item(&page, device_type);
    assert_eq!(
        row["cooling_intake_template_count"],
        json!(1),
        "the granted intake template is the visible subset of two attached"
    );
    assert_eq!(
        row["cooling_outflow_template_count"],
        json!(1),
        "the granted outflow template is the visible subset of two attached"
    );

    let detail = get_json(
        &harness.app,
        &cookie,
        &format!("{DEVICE_TYPES}/{device_type}"),
    )
    .await?;
    assert_eq!(detail["cooling_intake_template_count"], json!(1));
    assert_eq!(detail["cooling_outflow_template_count"], json!(1));

    // A manufacturer read grant reveals the label; the structural id and both
    // counts are unchanged by it.
    typed_policy(
        &pool,
        user,
        "pip368 device type manufacturer label read",
        "READ",
        MANUFACTURER_TOKEN,
    )
    .await?;
    let page = get_json(&harness.app, &cookie, &path).await?;
    let row = item(&page, device_type);
    assert_eq!(
        row["manufacturer_name"],
        json!(manufacturer_name),
        "a readable manufacturer renders its name"
    );
    assert_eq!(row["manufacturer_id"], json!(manufacturer.to_string()));
    assert_eq!(row["cooling_intake_template_count"], json!(1));
    assert_eq!(row["cooling_outflow_template_count"], json!(1));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is decided on the candidate row and on the actually attached
/// manufacturer: a typed CREATE allowance alone is enough (no coarse collection
/// Create), while a denied manufacturer reference refuses the write and persists
/// nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_type_write_conditional_create_without_coarse_create() -> TestResult {
    let harness = isolated_app::harness("pip368_device_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let manufacturer = create_manufacturer(&harness.app, &harness.cookie, "dt-create-mfr").await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-device-type-create").await?;
    typed_policy(
        &pool,
        user,
        "pip368 device type conditional create",
        "CREATE",
        DEVICE_TYPE_TOKEN,
    )
    .await?;
    // The attached manufacturer is an actual reference of this candidate, so its
    // own Read is required and independently granted here.
    resource_read_allow(
        &pool,
        user,
        "pip368 device type create manufacturer read",
        &[manufacturer],
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let (status, created) =
        create_restricted_type(&harness.app, &cookie, manufacturer, "type-conditional").await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");
    assert_eq!(
        created["manufacturer_id"],
        json!(manufacturer.to_string()),
        "the attached manufacturer is the stored reference"
    );
    let slug = created["slug"].as_str().ok_or("created slug")?.to_owned();
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_devicetype WHERE slug = $1")
        .bind(&slug)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 1, "conditional create persists the row");
    assert_eq!(
        created["cooling_intake_template_count"],
        json!(0),
        "a caller without child read renders a zero count"
    );

    // The same typed Create with a resource-scoped READ deny on the manufacturer
    // is refused: the reference is an actual decision of this candidate.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-device-type-create-denied").await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 device type denied create",
        "CREATE",
        DEVICE_TYPE_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(
            denied_user,
            "pip368 device type manufacturer deny",
            "READ",
            manufacturer,
        ),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let (status, refused) =
        create_restricted_type(&harness.app, &denied_cookie, manufacturer, "type-refused").await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a denied manufacturer reference is refused"
    );
    assert_eq!(
        refused["code"],
        json!("403"),
        "a refused create answers the error envelope"
    );
    let refused_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM dcim_devicetype WHERE manufacturer_id = $1 AND model LIKE 'type-refused-%'",
    )
    .bind(manufacturer)
    .fetch_one(&pool)
    .await?;
    assert_eq!(refused_rows, 0, "a refused create persists no row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the stored/candidate row with mutation-only
/// authority: metadata the payload cannot carry survives from the locked
/// original, a changed manufacturer reference is refused while an unchanged one
/// needs no new right, and a denied delete keeps the row.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_type_write_update_and_delete_mutation_only() -> TestResult {
    let harness = isolated_app::harness("pip368_device_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let manufacturer = create_manufacturer(&harness.app, &harness.cookie, "dt-write-mfr").await?;
    let other_manufacturer =
        create_manufacturer(&harness.app, &harness.cookie, "dt-write-other-mfr").await?;
    let (device_type, _) =
        create_device_type(&harness.app, &harness.cookie, manufacturer, "type-write").await?;
    let (deletable, _) = create_device_type(
        &harness.app,
        &harness.cookie,
        manufacturer,
        "type-deletable",
    )
    .await?;

    // Stored metadata no REST payload field can express.
    let tag = seed_tag(&pool, "pip368-device-type-tag").await?;
    // A real default platform: the column carries a foreign key.
    let platform = post_created(
        &harness.app,
        &harness.cookie,
        "/api/v1/inventory/platforms",
        json!({
            "name": format!("dt-platform-{}", unique_suffix()),
            "slug": format!("dt-platform-{}", unique_suffix()),
            "description": ""
        }),
    )
    .await?;
    let default_platform = Uuid::parse_str(platform["id"].as_str().ok_or("platform id")?)?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    sqlx::query(
        "UPDATE dcim_devicetype SET tags = $2, default_platform_id = $3, part_number = $4, \
             u_height = $5, is_full_depth = true, subdevice_role = $6, airflow = $7, \
             weight = $8, weight_unit = 'kg', front_image = 'front.png', rear_image = 'rear.png', \
             external_id = $9, piping_synced_at = $10, custom_field_data = $11 \
         WHERE id = $1",
    )
    .bind(device_type)
    .bind(vec![tag.to_string()])
    .bind(default_platform)
    .bind("PN-777")
    .bind(2.5_f64)
    .bind("front-to-rear")
    .bind("front-to-rear")
    .bind(12.75_f64)
    .bind(4242_i64)
    .bind(piping_synced_at)
    .bind(json!({"device_type_note": "kept"}))
    .execute(&pool)
    .await?;
    let original_slug: String =
        sqlx::query_scalar("SELECT slug FROM dcim_devicetype WHERE id = $1")
            .bind(device_type)
            .fetch_one(&pool)
            .await?;

    // A real secret-backed custom field on the device-type content type, created
    // through the production definition/value services and written as a value
    // the REST payload does not carry.
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'devicetype'",
    )
    .fetch_one(&pool)
    .await?;
    let secret_field = format!("device_type_secret_{}", unique_suffix());
    harness
        .state
        .services
        .custom_field_definitions
        .create(NewCustomFieldDefinition {
            name: secret_field.clone(),
            label: secret_field.clone(),
            field_type: CustomFieldType::Text,
            description: String::new(),
            group_name: String::new(),
            required: false,
            enforce_unique: false,
            is_secret: true,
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
    let mut secret_set = Map::new();
    secret_set.insert(secret_field.clone(), json!("device-type-secret-value"));
    let secret_outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token(DEVICE_TYPE_TOKEN, &secret_set, Default::default())
        .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(device_type, secret_outcome.secret_intents)
        .await?;
    let raw_custom_fields: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_devicetype WHERE id = $1")
            .bind(device_type)
            .fetch_one(&pool)
            .await?;

    // Mutation-only authority: typed UPDATE and DELETE allows, no READ grant.
    let (user, username) = seed_restricted_user(&pool, "pip368-device-type-write").await?;
    typed_policy(
        &pool,
        user,
        "pip368 device type update allow",
        "UPDATE",
        DEVICE_TYPE_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        user,
        "pip368 device type delete allow",
        "DELETE",
        DEVICE_TYPE_TOKEN,
    )
    .await?;
    // The stored manufacturer and the candidate one are both unreadable, so the
    // only difference between the two updates below is whether the reference
    // actually changes.
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(
            user,
            "pip368 device type stored mfr deny",
            "READ",
            manufacturer,
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(
            user,
            "pip368 device type other mfr deny",
            "READ",
            other_manufacturer,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // An unchanged reference needs no new manufacturer read; the row updates.
    let new_slug = format!("type-renamed-{}", unique_suffix());
    let (status, body) = put_json(
        &harness.app,
        &cookie,
        &format!("{DEVICE_TYPES}/{device_type}"),
        json!({
            "manufacturer_id": manufacturer.to_string(),
            "model": "type-renamed",
            "slug": new_slug,
            "description": "kept description"
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update status");
    assert_eq!(body["slug"], json!(new_slug));
    assert_eq!(body["description"], json!("kept description"));
    assert_eq!(
        body["tags"],
        json!([tag.to_string()]),
        "the stored response carries the preserved real tag UUID"
    );
    assert_eq!(
        body["default_platform_id"],
        json!(default_platform.to_string()),
        "the payload cannot set a default platform, so the stored one stays"
    );
    assert_eq!(
        body["external_id"],
        json!(4242),
        "import metadata survives the update"
    );
    // An undefined key is not part of the masked custom-field view, so the stored
    // column is what proves preservation here.
    assert!(
        body["custom_fields"]["device_type_note"].is_null(),
        "the masked view only renders defined custom fields"
    );
    assert_eq!(
        body["custom_fields"][&secret_field],
        json!("****"),
        "the response carries the canonical masked secret custom field"
    );
    let stored_note: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_devicetype WHERE id = $1")
            .bind(device_type)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_note["device_type_note"],
        json!("kept"),
        "custom fields absent from the payload are preserved"
    );
    assert_eq!(
        stored_note, raw_custom_fields,
        "masking never rewrites the persisted custom-field column"
    );
    let bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding \
         WHERE consumer_type = $2 AND consumer_id = $1 AND field_key = $3",
    )
    .bind(device_type)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(bindings, 1, "the secret reference survives the update");

    let stored: (
        Vec<String>,
        Option<Uuid>,
        String,
        f64,
        String,
        Option<i64>,
        Option<f64>,
    ) = sqlx::query_as(
        "SELECT tags, default_platform_id, part_number, u_height::float8, \
                    front_image, external_id, weight::float8 \
             FROM dcim_devicetype WHERE id = $1",
    )
    .bind(device_type)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored.0, vec![tag.to_string()], "tag UUID preserved");
    assert_eq!(
        stored.1,
        Some(default_platform),
        "default platform preserved"
    );
    assert_eq!(stored.2, "PN-777", "part number preserved");
    assert_eq!(stored.3, 2.5, "u_height preserved");
    assert_eq!(stored.4, "front.png", "front image preserved");
    assert_eq!(stored.5, Some(4242), "external id preserved");
    assert_eq!(stored.6, Some(12.75), "weight preserved");

    // A second PUT without description keeps the previous payload semantics of
    // a full PUT: the omitted column clears.
    let (status, _) = put_json(
        &harness.app,
        &cookie,
        &format!("{DEVICE_TYPES}/{device_type}"),
        json!({
            "manufacturer_id": manufacturer.to_string(),
            "model": "type-renamed-2",
            "slug": new_slug
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "second update status");
    let cleared: (String, String) =
        sqlx::query_as("SELECT description, comments FROM dcim_devicetype WHERE id = $1")
            .bind(device_type)
            .fetch_one(&pool)
            .await?;
    assert_eq!(cleared, (String::new(), String::new()), "full PUT clears");

    // A newly attached manufacturer is a reference decision and is refused here.
    let (status, _) = put_json(
        &harness.app,
        &cookie,
        &format!("{DEVICE_TYPES}/{device_type}"),
        json!({
            "manufacturer_id": other_manufacturer.to_string(),
            "model": "type-moved",
            "slug": new_slug
        }),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a changed manufacturer reference is refused"
    );
    let after_refusal: (Uuid, String) =
        sqlx::query_as("SELECT manufacturer_id, slug FROM dcim_devicetype WHERE id = $1")
            .bind(device_type)
            .fetch_one(&pool)
            .await?;
    assert_eq!(after_refusal.0, manufacturer, "manufacturer unchanged");
    assert_eq!(after_refusal.1, new_slug, "slug unchanged");
    assert_ne!(after_refusal.1, original_slug);

    // A resource-scoped delete deny keeps the row; the typed allow deletes.
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(user, "pip368 device type delete deny", "DELETE", deletable),
    )
    .await?;
    assert_eq!(
        delete_status(
            &harness.app,
            &cookie,
            &format!("{DEVICE_TYPES}/{deletable}")
        )
        .await?,
        StatusCode::FORBIDDEN,
        "resource-scoped delete deny status"
    );
    let still_there: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_devicetype WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(still_there, 1, "a denied delete keeps the row");

    assert_eq!(
        delete_status(
            &harness.app,
            &cookie,
            &format!("{DEVICE_TYPES}/{device_type}")
        )
        .await?,
        StatusCode::NO_CONTENT,
        "allowed delete status"
    );
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_devicetype WHERE id = $1")
        .bind(device_type)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "allowed delete removes the row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A mutation response scopes the two derived counts by the caller's own child
/// visibility: mutation-only authority renders zero counts, an independent child
/// grant renders its subset, and the admin control sees both attachments.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_type_write_scopes_response_counts() -> TestResult {
    let harness = isolated_app::harness("pip368_device_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let manufacturer = create_manufacturer(&harness.app, &harness.cookie, "dt-count-write").await?;
    let (device_type, _) = create_device_type(
        &harness.app,
        &harness.cookie,
        manufacturer,
        "type-count-write",
    )
    .await?;
    let (intake, outflow) = seed_cooling_templates(&pool, device_type).await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-device-type-count-write").await?;
    typed_policy(
        &pool,
        user,
        "pip368 device type count update",
        "UPDATE",
        DEVICE_TYPE_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;
    let path = format!("{DEVICE_TYPES}/{device_type}");
    let payload = |model: &str| {
        json!({
            "manufacturer_id": manufacturer.to_string(),
            "model": model,
            "slug": format!("{model}-{}", unique_suffix())
        })
    };

    let (status, body) = put_json(&harness.app, &cookie, &path, payload("type-count-a")).await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update status");
    assert_eq!(
        body["cooling_intake_template_count"],
        json!(0),
        "no child read renders zero intake children, not every child"
    );
    assert_eq!(body["cooling_outflow_template_count"], json!(0));

    resource_read_allow(
        &pool,
        user,
        "pip368 device type one intake template",
        &[intake[0]],
    )
    .await?;
    resource_read_allow(
        &pool,
        user,
        "pip368 device type one outflow template",
        &[outflow[1]],
    )
    .await?;
    let (status, body) = put_json(&harness.app, &cookie, &path, payload("type-count-b")).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["cooling_intake_template_count"],
        json!(1),
        "the granted intake template is the visible subset of two attached"
    );
    assert_eq!(
        body["cooling_outflow_template_count"],
        json!(1),
        "the granted outflow template is the visible subset of two attached"
    );

    // Admin control: both attachments exist and are visible to a caller with no
    // child restriction.
    let admin_detail = get_json(
        &harness.app,
        &harness.cookie,
        &format!("{DEVICE_TYPES}/{device_type}"),
    )
    .await?;
    assert_eq!(admin_detail["cooling_intake_template_count"], json!(2));
    assert_eq!(admin_detail["cooling_outflow_template_count"], json!(2));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Bulk keeps one canonical writer per item and reports the real per-item
/// outcome: a validation refusal is an item error beside a persisted sibling,
/// while a policy refusal is an item error carrying the authorization message
/// and persists nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_type_write_bulk_distinguishes_validation_and_policy() -> TestResult {
    let harness = isolated_app::harness("pip368_device_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let manufacturer = create_manufacturer(&harness.app, &harness.cookie, "dt-bulk-mfr").await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-device-type-bulk").await?;
    typed_policy(
        &pool,
        user,
        "pip368 device type bulk create",
        "CREATE",
        DEVICE_TYPE_TOKEN,
    )
    .await?;
    resource_read_allow(
        &pool,
        user,
        "pip368 device type bulk manufacturer read",
        &[manufacturer],
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let valid = format!("type-bulk-valid-{}", unique_suffix());
    let bulk = json!({"items": [
        {
            "manufacturer_id": manufacturer.to_string(),
            "model": valid,
            "slug": valid
        },
        {
            "manufacturer_id": manufacturer.to_string(),
            "model": "   ",
            "slug": format!("type-bulk-invalid-{}", unique_suffix())
        },
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{DEVICE_TYPES}/bulk"),
        Some(bulk.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk envelope status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(1),
        "the valid item is created"
    );
    let errors = body["errors"].as_array().cloned().unwrap_or_default();
    assert_eq!(errors.len(), 1, "the invalid item is one item error");
    assert_eq!(errors[0]["index"], json!(2), "the error names row 2");
    assert_eq!(
        errors[0]["error"],
        json!("model is required"),
        "the validation outcome is the validation message"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_devicetype WHERE slug = $1")
        .bind(&valid)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 1, "the valid sibling is persisted");

    // The same shape without an object Create reports the authorization message
    // for every item and persists nothing.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-device-type-bulk-denied").await?;
    inventory_allow(
        &harness.app,
        &harness.cookie,
        denied_user,
        "pip368 device type bulk read only",
        &["READ"],
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused_a = format!("type-bulk-refused-a-{}", unique_suffix());
    let refused_b = format!("type-bulk-refused-b-{}", unique_suffix());
    let denied_bulk = json!({"items": [
        {
            "manufacturer_id": manufacturer.to_string(),
            "model": refused_a,
            "slug": refused_a
        },
        {
            "manufacturer_id": manufacturer.to_string(),
            "model": refused_b,
            "slug": refused_b
        },
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{DEVICE_TYPES}/bulk"),
        Some(denied_bulk.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "denied bulk keeps the envelope");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(0),
        "no item is created without an object Create"
    );
    let errors = body["errors"].as_array().cloned().unwrap_or_default();
    assert_eq!(errors.len(), 2, "every refused item reports its own error");
    for (position, error) in errors.iter().enumerate() {
        assert_eq!(
            error["index"],
            json!(u32::try_from(position + 1)?),
            "errors carry the 1-based row position"
        );
        assert_eq!(
            error["error"],
            json!("Access denied"),
            "the policy outcome is the authorization message"
        );
    }
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_devicetype WHERE slug = ANY($1)")
            .bind(vec![refused_a, refused_b])
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "a refused bulk persists no partial row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The canonical custom-field service validates outside the write transaction.
/// A merge built from a snapshot a concurrent writer has already superseded must
/// not overwrite that newer value or drop its real secret reference: the writer
/// refuses the stale base under the row lock, and a retry against the current
/// value succeeds.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_type_write_refuses_stale_custom_field_base() -> TestResult {
    let harness = isolated_app::harness("pip368_device_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let manufacturer = create_manufacturer(&harness.app, &harness.cookie, "dt-stale-mfr").await?;
    let device_type = DeviceType {
        id: Uuid::now_v7(),
        manufacturer_id: manufacturer,
        model: format!("type-stale-{}", unique_suffix()),
        slug: format!("type-stale-{}", unique_suffix()),
        u_height: 1.0,
        ..DeviceType::default()
    };
    let mut authorizer = PermitAuthorizer;
    harness
        .state
        .repositories
        .device_types
        .create(
            &device_type,
            Vec::new(),
            &DeviceTypeReadScope::default(),
            &mut authorizer,
        )
        .await?;

    // The merge base the request validated against, taken before the writes a
    // concurrent request performs.
    let base = harness
        .state
        .services
        .inventory_admin
        .get_device_type(device_type.id, &DeviceTypeReadScope::default())
        .await?
        .and_then(|stored| stored.custom_fields)
        .unwrap_or_else(|| json!({}));

    // Concurrent canonical writes: a plain custom-field value and a real secret
    // reference owned by the existing custom-field/secret services.
    sqlx::query("UPDATE dcim_devicetype SET custom_field_data = $2 WHERE id = $1")
        .bind(device_type.id)
        .bind(json!({"device_type_note": "concurrent"}))
        .execute(&pool)
        .await?;
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'devicetype'",
    )
    .fetch_one(&pool)
    .await?;
    let field = format!("device_type_stale_secret_{}", unique_suffix());
    harness
        .state
        .services
        .custom_field_definitions
        .create(NewCustomFieldDefinition {
            name: field.clone(),
            label: field.clone(),
            field_type: CustomFieldType::Text,
            description: String::new(),
            group_name: String::new(),
            required: false,
            enforce_unique: false,
            is_secret: true,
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
    let mut set = Map::new();
    set.insert(field.clone(), json!("concurrent-secret"));
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token(DEVICE_TYPE_TOKEN, &set, Default::default())
        .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(device_type.id, outcome.secret_intents)
        .await?;
    let bindings_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding \
         WHERE consumer_type = $2 AND consumer_id = $1 AND field_key = $3",
    )
    .bind(device_type.id)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(bindings_before, 1, "the concurrent secret reference exists");

    // The stale merged payload: the base is the pre-concurrent empty map.
    let stale = DeviceTypeChanges {
        manufacturer_id: manufacturer,
        model: "type-stale-denied".into(),
        slug: "type-stale-denied".into(),
        cooling_method: None,
        end_of_life: None,
        description: None,
        comments: None,
        custom_fields: Some(base.clone()),
        custom_fields_base: Some(base),
    };
    let result = harness
        .state
        .repositories
        .device_types
        .update_with_secret_intents(
            device_type.id,
            &stale,
            Vec::new(),
            &DeviceTypeReadScope::default(),
            &mut authorizer,
        )
        .await;
    assert!(
        matches!(&result, Err(AppError::Conflict(_))),
        "a stale custom-field base must conflict: {result:?}"
    );

    let stored: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_devicetype WHERE id = $1")
            .bind(device_type.id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored["device_type_note"],
        json!("concurrent"),
        "the concurrent custom-field value survives"
    );
    let stored_model: String =
        sqlx::query_scalar("SELECT model FROM dcim_devicetype WHERE id = $1")
            .bind(device_type.id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_model, device_type.model,
        "a refused stale write changes nothing else"
    );
    let bindings_after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding \
         WHERE consumer_type = $2 AND consumer_id = $1 AND field_key = $3",
    )
    .bind(device_type.id)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        bindings_after, 1,
        "the concurrent secret reference survives the refusal"
    );

    // A retry against the current base is admitted, so the guard is a conflict
    // and not a dead end.
    let fresh = harness
        .state
        .services
        .inventory_admin
        .get_device_type(device_type.id, &DeviceTypeReadScope::default())
        .await?
        .and_then(|stored| stored.custom_fields)
        .unwrap_or_else(|| json!({}));
    let retry = DeviceTypeChanges {
        manufacturer_id: manufacturer,
        model: "type-stale-retried".into(),
        slug: "type-stale-retried".into(),
        cooling_method: None,
        end_of_life: None,
        description: None,
        comments: None,
        custom_fields: Some(fresh.clone()),
        custom_fields_base: Some(fresh),
    };
    harness
        .state
        .repositories
        .device_types
        .update_with_secret_intents(
            device_type.id,
            &retry,
            Vec::new(),
            &DeviceTypeReadScope::default(),
            &mut authorizer,
        )
        .await?;
    let (stored_model, stored, bindings_after_retry): (String, Value, i64) = sqlx::query_as(
        "SELECT r.model, r.custom_field_data, \
                (SELECT count(*) FROM secret_usage_binding b \
                 WHERE b.consumer_type = $2 AND b.consumer_id = r.id AND b.field_key = $3) \
         FROM dcim_devicetype r WHERE r.id = $1",
    )
    .bind(device_type.id)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored_model, "type-stale-retried");
    assert_eq!(
        stored["device_type_note"],
        json!("concurrent"),
        "the retry keeps the current custom-field value"
    );
    assert_eq!(
        bindings_after_retry, 1,
        "the retry keeps the current secret reference"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
