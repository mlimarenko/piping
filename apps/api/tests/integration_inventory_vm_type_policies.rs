//! PIP-368: VM-type reads are scoped by the caller's typed Inventory row
//! predicate before the page, total, search and detail, and VM-type writes are
//! decided on the locked stored row and the effective candidate by the canonical
//! authorizer.
//!
//! Typed `object_type` fixtures are seeded directly and labelled: this content
//! type is coarse in the current matrix, so the shape is not publicly authorable.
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
use serde_json::{Map, Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const TYPES: &str = "/api/v1/inventory/virtual-machine-types";
const TYPE_TOKEN: &str = "virtualization.virtualmachinetype";

async fn seed_restricted_user(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let user = Uuid::now_v7();
    let username = format!("{prefix}-user-{}", unique_suffix());
    sqlx::query("INSERT INTO identity_user (id,username,email,status,auth_source) VALUES ($1,$2,$3,'active','local')")
        .bind(user).bind(&username).bind(format!("{username}@test.local")).execute(pool).await?;
    sqlx::query("INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2")
        .bind(user).bind(TEST_ADMIN_USERNAME).execute(pool).await?;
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
    json!({"name": name, "effect": "allow", "actions": ["READ"], "resource_types": ["inventory"],
           "resources": ["*"], "subjects": [format!("user:{user}")], "enabled": true})
}

fn read_deny(user: Uuid, name: &str, resource: Uuid) -> Value {
    json!({"name": name, "effect": "deny", "actions": ["READ"], "resource_types": ["inventory"],
           "resources": [format!("inventory:{resource}")], "subjects": [format!("user:{user}")], "enabled": true})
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

/// A typed allow fixture (labelled: this content type is coarse in the matrix).
async fn typed_allow(pool: &sqlx::PgPool, user: Uuid, name: &str, token: &str) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) \
         VALUES ($1, $2, 'allow', $3, $4, $5, $6, '[]'::jsonb, true)",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(json!(["READ"]))
    .bind(json!(["INVENTORY"]))
    .bind(json!({"attributes": {"object_type": token}}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await
}

async fn typed_read_deny(pool: &sqlx::PgPool, user: Uuid, name: &str, token: &str) -> TestResult {
    sqlx::query("INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, subjects, resources, enabled) VALUES ($1, $2, 'deny', '[\"READ\"]'::jsonb, '[\"INVENTORY\"]'::jsonb, $3, $4, '[]'::jsonb, true)")
        .bind(Uuid::now_v7()).bind(name)
        .bind(json!({"attributes": {"object_type": token}}))
        .bind(json!([format!("user:{user}")]))
        .execute(pool).await?;
    bump_policy_cache().await
}

async fn create_type(app: &Router, admin: &str, name: &str) -> TestResult<Uuid> {
    let payload = json!({"name": name, "slug": name}).to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        TYPES,
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("type create answered {status}").into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Uuid::parse_str(value["id"].as_str().ok_or("type id")?)?)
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
                .filter_map(|i| i["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vm_type_read_deny_scopes_page_count_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_vm_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let allowed = create_type(
        &harness.app,
        &harness.cookie,
        &format!("vmtype-visible-{}", unique_suffix()),
    )
    .await?;
    let hidden = create_type(
        &harness.app,
        &harness.cookie,
        &format!("vmtype-hidden-{}", unique_suffix()),
    )
    .await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-vmtype-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 vmtype read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_deny(user, "pip368 vmtype row deny", hidden),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let db_total: i64 =
        sqlx::query_scalar("SELECT count(*) FROM virtualization_virtualmachinetype")
            .fetch_one(&pool)
            .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{TYPES}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "page total excludes the denied type"
    );
    assert!(item_ids(&page).contains(&allowed.to_string()));
    assert!(!item_ids(&page).contains(&hidden.to_string()));
    let searched = get_json(
        &harness.app,
        &cookie,
        &format!("{TYPES}?search=vmtype-hidden&limit=100"),
    )
    .await?;
    assert_eq!(total(&searched), 0, "hidden type must not match search");
    let empty_offset =
        get_json(&harness.app, &cookie, &format!("{TYPES}?limit=1&offset=50")).await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "empty page keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{TYPES}/{hidden}")).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{TYPES}/{allowed}")).await?,
        StatusCode::OK
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vm_type_read_object_type_deny_scopes_and_foreign_class_deny_is_inert() -> TestResult {
    let harness = isolated_app::harness("pip368_vm_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let first = create_type(
        &harness.app,
        &harness.cookie,
        &format!("vmtype-typed-{}", unique_suffix()),
    )
    .await?;
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-vmtype-typed").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(denied_user, "pip368 vmtype typed read"),
    )
    .await?;
    typed_read_deny(&pool, denied_user, "pip368 vmtype class deny", TYPE_TOKEN).await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let page = get_json(&harness.app, &denied_cookie, &format!("{TYPES}?limit=100")).await?;
    assert_eq!(
        total(&page),
        0,
        "a type-class read deny empties the collection"
    );
    assert!(item_ids(&page).is_empty());
    assert_eq!(
        get_status(&harness.app, &denied_cookie, &format!("{TYPES}/{first}")).await?,
        StatusCode::NOT_FOUND
    );

    let (control_user, control_username) =
        seed_restricted_user(&pool, "pip368-vmtype-control").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(control_user, "pip368 vmtype control read"),
    )
    .await?;
    typed_read_deny(
        &pool,
        control_user,
        "pip368 vmtype foreign class deny",
        "virtualization.clustergroup",
    )
    .await?;
    let control_cookie = login(&harness.app, &control_username).await?;
    let db_total: i64 =
        sqlx::query_scalar("SELECT count(*) FROM virtualization_virtualmachinetype")
            .fetch_one(&pool)
            .await?;
    let control_page =
        get_json(&harness.app, &control_cookie, &format!("{TYPES}?limit=100")).await?;
    assert_eq!(
        total(&control_page),
        db_total as u64,
        "a foreign class deny must not narrow types"
    );
    assert_eq!(
        get_status(&harness.app, &control_cookie, &format!("{TYPES}/{first}")).await?,
        StatusCode::OK
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A typed TYPE-only read grant sees the type with a zero derived child count; a
/// broad read sees every attached VM; a resource-denied VM is excluded from the
/// count while the type row stays visible.
/// The independent `READ × CONNECTION_TARGET` leg the shared host projection
/// requires for a VM row (the canonical VM/device read model ANDs it).
fn ct_read_allow(user: Uuid, name: &str) -> Value {
    json!({"name": name, "effect": "allow", "actions": ["READ"],
           "resource_types": ["connection_target"], "resources": ["*"],
           "subjects": [format!("user:{user}")], "enabled": true})
}

async fn create_vm(app: &Router, admin: &str, name: &str, type_id: Uuid) -> TestResult<Uuid> {
    let payload = json!({"name": name, "virtual_machine_type_id": type_id.to_string()}).to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        "/api/v1/inventory/virtual_machines",
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("vm create answered {status}").into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Uuid::parse_str(value["id"].as_str().ok_or("vm id")?)?)
}

async fn type_count(app: &Router, cookie: &str, type_id: Uuid) -> TestResult<u64> {
    let page = get_json(app, cookie, &format!("{TYPES}?limit=100")).await?;
    let item = page["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"] == json!(type_id.to_string()))
        })
        .cloned()
        .ok_or("type missing from visible page")?;
    Ok(item["virtual_machine_count"].as_u64().unwrap_or(u64::MAX))
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vm_type_child_count_respects_vm_read_scope() -> TestResult {
    let harness = isolated_app::harness("pip368_vm_type_child", 8).await?;
    let pool = harness.state.db_pool.clone();
    let type_id = create_type(
        &harness.app,
        &harness.cookie,
        &format!("vmtype-child-{}", unique_suffix()),
    )
    .await?;
    let first_vm = create_vm(
        &harness.app,
        &harness.cookie,
        &format!("vm-child-a-{}", unique_suffix()),
        type_id,
    )
    .await?;
    let second_vm = create_vm(
        &harness.app,
        &harness.cookie,
        &format!("vm-child-b-{}", unique_suffix()),
        type_id,
    )
    .await?;
    let attached: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM virtualization_virtualmachine WHERE virtual_machine_type_id = $1",
    )
    .bind(type_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(attached, 2, "both fixture VMs are attached to the type");

    // Type-only typed read: the type is visible, no attached VM is.
    let (type_only, type_only_name) =
        seed_restricted_user(&pool, "pip368-vmtype-child-only").await?;
    typed_allow(
        &pool,
        type_only,
        "pip368 vmtype child type-only allow",
        TYPE_TOKEN,
    )
    .await?;
    let type_only_cookie = login(&harness.app, &type_only_name).await?;
    assert_eq!(
        type_count(&harness.app, &type_only_cookie, type_id).await?,
        0,
        "no VM read grant counts no children"
    );

    // Broad read: both children counted.
    let (broad, broad_name) = seed_restricted_user(&pool, "pip368-vmtype-child-broad").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(broad, "pip368 vmtype child broad"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        ct_read_allow(broad, "pip368 vmtype child broad connection target"),
    )
    .await?;
    let broad_cookie = login(&harness.app, &broad_name).await?;
    assert_eq!(
        get_status(
            &harness.app,
            &broad_cookie,
            &format!("/api/v1/inventory/virtual_machines/{first_vm}"),
        )
        .await?,
        StatusCode::OK,
        "broad observer can read an attached VM",
    );
    assert_eq!(
        type_count(&harness.app, &broad_cookie, type_id).await?,
        2,
        "broad read counts both children"
    );

    // Resource-denied child: counted as one, type still visible.
    let (partial, partial_name) =
        seed_restricted_user(&pool, "pip368-vmtype-child-partial").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(partial, "pip368 vmtype child partial"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        ct_read_allow(partial, "pip368 vmtype child partial connection target"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_deny(partial, "pip368 vmtype child vm deny", first_vm),
    )
    .await?;
    let partial_cookie = login(&harness.app, &partial_name).await?;
    assert_eq!(
        type_count(&harness.app, &partial_cookie, type_id).await?,
        1,
        "only the readable child is counted"
    );
    let detail = get_json(&harness.app, &partial_cookie, &format!("{TYPES}/{type_id}")).await?;
    assert_eq!(
        detail["virtual_machine_count"].as_u64(),
        Some(1),
        "detail carries the same scoped count"
    );
    assert!(second_vm != first_vm);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

// --- VM-type writers -------------------------------------------------------
//
// Every writer case below runs through the real router and the canonical
// authorizer. Typed policies are seeded directly and labelled: the content type
// is coarse in the current matrix, so this `object_type`-facet shape is not
// publicly authorable, and the production policy facets stay `object_type` only.

/// A typed `virtualization.virtualmachinetype` action policy seeded directly.
async fn typed_type_policy(
    pool: &sqlx::PgPool,
    user: Uuid,
    name: &str,
    effect: &str,
    action: &str,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) \
         VALUES ($1, $2, $3, $4, '[\"INVENTORY\"]'::jsonb, $5, $6, '[]'::jsonb, true)",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(effect)
    .bind(json!([action]))
    .bind(json!({"attributes": {"object_type": TYPE_TOKEN}}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await
}

/// A READ allow on one Inventory identity: the form a reference read takes.
fn resource_read_allow(user: Uuid, name: &str, resource: Uuid) -> Value {
    json!({"name": name, "effect": "allow", "actions": ["READ"], "resource_types": ["inventory"],
           "resources": [format!("inventory:{resource}")],
           "subjects": [format!("user:{user}")], "enabled": true})
}

async fn send_json(
    app: &Router,
    method: &str,
    path: &str,
    cookie: &str,
    body: Option<Value>,
) -> TestResult<(StatusCode, Value)> {
    let payload = body.map(|value| value.to_string());
    let (status, bytes) =
        common::request_with_auth(app, method, path, payload.as_deref(), Some(cookie), None)
            .await?;
    Ok((
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    ))
}

async fn seed_platform(app: &Router, admin: &str, prefix: &str) -> TestResult<Uuid> {
    let name = format!("{prefix}-{}", unique_suffix());
    let (status, body) = send_json(
        app,
        "POST",
        "/api/v1/inventory/platforms",
        admin,
        Some(json!({"name": name, "slug": name})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("platform create answered {status}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("platform id")?)?)
}

/// A real `users_owner` row created through its owning route, not a fabricated
/// schema row and not an Inventory projection.
async fn create_owner(app: &Router, admin: &str, prefix: &str) -> TestResult<Uuid> {
    let name = format!("{prefix}-{}", unique_suffix());
    let (status, body) = send_json(
        app,
        "POST",
        "/api/v1/inventory/owners",
        admin,
        Some(json!({"name": name, "description": ""})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("owner create answered {status}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("owner id")?)?)
}

/// A stored type row seeded directly (matrix coarse ⇒ not publicly authorable).
async fn seed_type_row(
    pool: &sqlx::PgPool,
    prefix: &str,
    vcpus: Option<f64>,
    memory: Option<i32>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO virtualization_virtualmachinetype (id, custom_field_data, name, slug, \
         default_vcpus, default_memory, description, comments) \
         VALUES ($1, $2, $3, $4, $5, $6, 'kept', 'kept')",
    )
    .bind(id)
    .bind(json!({"type_note": "kept"}))
    .bind(&name)
    .bind(&name)
    .bind(vcpus)
    .bind(memory)
    .execute(pool)
    .await?;
    Ok(id)
}

/// Create is conditional on the candidate row: a typed CREATE allow with no
/// collection-wide Create grant is enough, while a typed READ grant is not
/// Create authority. The bulk endpoint reports a malformed item as a VALIDATION
/// failure, and only the policy denial reads as an access denial.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vm_type_write_create_is_conditional_and_bulk_separates_validation_from_policy()
-> TestResult {
    let harness = isolated_app::harness("pip368_vm_type_create", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (creator, creator_name) = seed_restricted_user(&pool, "pip368-vmtype-create").await?;
    typed_type_policy(
        &pool,
        creator,
        "pip368 vmtype conditional create",
        "allow",
        "CREATE",
    )
    .await?;
    let cookie = login(&harness.app, &creator_name).await?;

    let name = format!("vmtype-conditional-{}", unique_suffix());
    let (status, body) = send_json(
        &harness.app,
        "POST",
        TYPES,
        &cookie,
        Some(json!({"name": name, "slug": name})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "typed CREATE alone authors the type"
    );
    assert!(body["id"].is_string());
    assert_eq!(
        body["virtual_machine_count"].as_u64(),
        Some(0),
        "a new type has no attached child"
    );

    // One valid item and one whose required slug is empty: the malformed item is
    // a per-item validation failure, not a policy denial.
    let valid = format!("vmtype-bulk-{}", unique_suffix());
    let (status, bulk) = send_json(
        &harness.app,
        "POST",
        &format!("{TYPES}/bulk"),
        &cookie,
        Some(json!({"items": [
            {"name": valid, "slug": valid},
            {"name": "vmtype-bulk-invalid", "slug": ""},
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk status");
    assert_eq!(
        bulk["created"].as_array().map(Vec::len),
        Some(1),
        "the well-formed item is created"
    );
    let errors = bulk["errors"].as_array().cloned().unwrap_or_default();
    assert_eq!(errors.len(), 1, "the malformed item is reported once");
    let message = errors[0]["error"].as_str().unwrap_or_default();
    assert!(
        message.contains("slug"),
        "bulk failure is the slug validation, got {message:?}"
    );
    assert!(
        !message.contains("Access denied"),
        "a malformed item is a validation failure, not a policy denial"
    );
    let persisted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM virtualization_virtualmachinetype WHERE name = $1",
    )
    .bind(&valid)
    .fetch_one(&pool)
    .await?;
    assert_eq!(persisted, 1, "the valid item persisted");

    // A typed READ grant is not Create authority.
    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-vmtype-create-read").await?;
    typed_type_policy(
        &pool,
        reader,
        "pip368 vmtype create reader",
        "allow",
        "READ",
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;
    let denied = format!("vmtype-create-denied-{}", unique_suffix());
    let (status, _) = send_json(
        &harness.app,
        "POST",
        TYPES,
        &reader_cookie,
        Some(json!({"name": denied, "slug": denied})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "no create authority is refused"
    );
    let persisted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM virtualization_virtualmachinetype WHERE name = $1",
    )
    .bind(&denied)
    .fetch_one(&pool)
    .await?;
    assert_eq!(persisted, 0, "a refused create persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The newly attached default platform is authorised as a reference Read on its
/// own identity: Create authority alone cannot attach an unreadable platform and
/// leaves no row, while an explicit READ allow admits it. A platform that does
/// not exist is a validation error, never a policy denial or a row.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vm_type_write_default_platform_reference_is_authorized_and_absent_rows_are_rejected()
-> TestResult {
    let harness = isolated_app::harness("pip368_vm_type_ref", 8).await?;
    let pool = harness.state.db_pool.clone();
    let platform = seed_platform(&harness.app, &harness.cookie, "vmtype-platform").await?;

    let (creator, creator_name) = seed_restricted_user(&pool, "pip368-vmtype-ref-deny").await?;
    typed_type_policy(
        &pool,
        creator,
        "pip368 vmtype ref create",
        "allow",
        "CREATE",
    )
    .await?;
    let creator_cookie = login(&harness.app, &creator_name).await?;
    let denied = format!("vmtype-ref-denied-{}", unique_suffix());
    let (status, _) = send_json(
        &harness.app,
        "POST",
        TYPES,
        &creator_cookie,
        Some(json!({
            "name": denied,
            "slug": denied,
            "default_platform_id": platform.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable default platform reference is refused"
    );
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM virtualization_virtualmachinetype WHERE name = $1",
    )
    .bind(&denied)
    .fetch_one(&pool)
    .await?;
    assert_eq!(rows, 0, "a refused reference persists no row");

    let absent = Uuid::now_v7();
    let absent_name = format!("vmtype-ref-absent-{}", unique_suffix());
    let (status, _) = send_json(
        &harness.app,
        "POST",
        TYPES,
        &creator_cookie,
        Some(json!({
            "name": absent_name,
            "slug": absent_name,
            "default_platform_id": absent.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an unknown platform is a client validation error"
    );
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM virtualization_virtualmachinetype WHERE name = $1",
    )
    .bind(&absent_name)
    .fetch_one(&pool)
    .await?;
    assert_eq!(rows, 0, "an unknown reference persists no row");

    let (allowed, allowed_name) = seed_restricted_user(&pool, "pip368-vmtype-ref-allow").await?;
    typed_type_policy(
        &pool,
        allowed,
        "pip368 vmtype ref create allowed",
        "allow",
        "CREATE",
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        resource_read_allow(allowed, "pip368 vmtype platform read", platform),
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_name).await?;
    let accepted = format!("vmtype-ref-ok-{}", unique_suffix());
    let (status, body) = send_json(
        &harness.app,
        "POST",
        TYPES,
        &allowed_cookie,
        Some(json!({
            "name": accepted,
            "slug": accepted,
            "default_platform_id": platform.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "an authorized platform reference is accepted"
    );
    assert_eq!(body["default_platform_id"], json!(platform.to_string()));
    let stored: Option<Uuid> = sqlx::query_scalar(
        "SELECT default_platform_id FROM virtualization_virtualmachinetype WHERE name = $1",
    )
    .bind(&accepted)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, Some(platform), "the attached platform persisted");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// PATCH keeps every omitted field and clears an explicitly null nullable
/// default. The mutation response is the stored row with a child count scoped by
/// the caller's VM visibility, so UPDATE authority alone never requires a
/// standalone type Read and never leaks an unreadable child.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vm_type_write_patch_keeps_omitted_and_clears_explicit_null() -> TestResult {
    let harness = isolated_app::harness("pip368_vm_type_patch", 8).await?;
    let pool = harness.state.db_pool.clone();
    let type_id = seed_type_row(&pool, "vmtype-patch", Some(1.23), Some(512)).await?;
    let _child = create_vm(
        &harness.app,
        &harness.cookie,
        &format!("vm-patch-{}", unique_suffix()),
        type_id,
    )
    .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-vmtype-patch").await?;
    typed_type_policy(&pool, user, "pip368 vmtype patch update", "allow", "UPDATE").await?;
    let cookie = login(&harness.app, &username).await?;

    let (status, body) = send_json(
        &harness.app,
        "PATCH",
        &format!("{TYPES}/{type_id}"),
        &cookie,
        Some(json!({"default_vcpus": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only PATCH status");
    assert!(
        body["default_vcpus"].is_null(),
        "an explicit null clears the nullable default"
    );
    assert_eq!(
        body["default_memory"],
        json!(512),
        "an omitted default keeps its stored value"
    );
    assert_eq!(body["comments"], json!("kept"), "omitted text is preserved");
    let stored_cf: Value = sqlx::query_scalar(
        "SELECT custom_field_data FROM virtualization_virtualmachinetype WHERE id = $1",
    )
    .bind(type_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored_cf["type_note"],
        json!("kept"),
        "an omitted custom-fields map leaves the stored column untouched"
    );
    assert_eq!(
        body["virtual_machine_count"].as_u64(),
        Some(0),
        "no VM read grant counts no attached child in the mutation response"
    );

    // Observation authority added afterwards: the same child becomes countable,
    // which proves the earlier zero was scope, not an absent attachment.
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 vmtype patch observe"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        ct_read_allow(user, "pip368 vmtype patch observe connection target"),
    )
    .await?;
    let detail = get_json(&harness.app, &cookie, &format!("{TYPES}/{type_id}")).await?;
    assert_eq!(
        detail["virtual_machine_count"].as_u64(),
        Some(1),
        "the scoped count sees the readable attached child"
    );

    let (status, body) = send_json(
        &harness.app,
        "PATCH",
        &format!("{TYPES}/{type_id}"),
        &cookie,
        Some(json!({"default_memory": null, "default_vcpus": 2.5})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["default_vcpus"], json!(2.5));
    assert!(
        body["default_memory"].is_null(),
        "the second PATCH cleared the other default"
    );
    let (vcpus, memory): (Option<f64>, Option<i32>) = sqlx::query_as(
        "SELECT default_vcpus::float8, default_memory \
         FROM virtualization_virtualmachinetype WHERE id = $1",
    )
    .bind(type_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(vcpus, Some(2.5), "stored vcpus match the response");
    assert_eq!(memory, None, "stored memory was cleared");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// PUT and DELETE are decided on the stored row and need mutation authority
/// only. The PUT response carries the scoped child count, a typed DELETE alone
/// removes a childless row, a removed row reads as not found, and a typed READ
/// grant is not delete authority.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vm_type_write_update_and_delete_are_mutation_only_with_scoped_count() -> TestResult {
    let harness = isolated_app::harness("pip368_vm_type_update", 8).await?;
    let pool = harness.state.db_pool.clone();
    let type_id = seed_type_row(&pool, "vmtype-put", Some(1.0), Some(1024)).await?;
    let _child = create_vm(
        &harness.app,
        &harness.cookie,
        &format!("vm-put-{}", unique_suffix()),
        type_id,
    )
    .await?;

    let (updater, updater_name) = seed_restricted_user(&pool, "pip368-vmtype-put").await?;
    typed_type_policy(
        &pool,
        updater,
        "pip368 vmtype put update",
        "allow",
        "UPDATE",
    )
    .await?;
    let cookie = login(&harness.app, &updater_name).await?;
    let new_slug = format!("vmtype-put-{}", unique_suffix());
    let (status, body) = send_json(
        &harness.app,
        "PUT",
        &format!("{TYPES}/{type_id}"),
        &cookie,
        Some(json!({
            "name": new_slug,
            "slug": new_slug,
            "default_vcpus": 4.0,
            "default_memory": 4096,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only PUT status");
    assert_eq!(body["slug"], json!(new_slug));
    assert_eq!(
        body["virtual_machine_count"].as_u64(),
        Some(0),
        "an UPDATE-only caller cannot read the attached child, so the count is zero"
    );
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{TYPES}/{type_id}")).await?,
        StatusCode::FORBIDDEN,
        "the same caller has no standalone type Read"
    );

    let deletable = seed_type_row(&pool, "vmtype-delete", None, None).await?;
    let (deleter, deleter_name) = seed_restricted_user(&pool, "pip368-vmtype-delete").await?;
    typed_type_policy(
        &pool,
        deleter,
        "pip368 vmtype delete allow",
        "allow",
        "DELETE",
    )
    .await?;
    let delete_cookie = login(&harness.app, &deleter_name).await?;
    let (status, _) = send_json(
        &harness.app,
        "DELETE",
        &format!("{TYPES}/{deletable}"),
        &delete_cookie,
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "typed DELETE alone removes the row"
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM virtualization_virtualmachinetype WHERE id = $1")
            .bind(deletable)
            .fetch_one(&pool)
            .await?;
    assert_eq!(rows, 0, "the deleted row is gone");
    let (status, _) = send_json(
        &harness.app,
        "DELETE",
        &format!("{TYPES}/{deletable}"),
        &delete_cookie,
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the guarded preimage of a removed row is not found"
    );

    let protected = seed_type_row(&pool, "vmtype-protected", None, None).await?;
    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-vmtype-delete-read").await?;
    typed_type_policy(
        &pool,
        reader,
        "pip368 vmtype delete reader",
        "allow",
        "READ",
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;
    let (status, _) = send_json(
        &harness.app,
        "DELETE",
        &format!("{TYPES}/{protected}"),
        &reader_cookie,
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a typed READ grant is not delete authority"
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM virtualization_virtualmachinetype WHERE id = $1")
            .bind(protected)
            .fetch_one(&pool)
            .await?;
    assert_eq!(rows, 1, "a refused delete keeps the row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The mutation response carries the canonical masked view of a real
/// secret-backed custom field, and masking never rewrites the persisted column.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vm_type_write_secret_custom_field_response_is_masked_and_raw_conserved() -> TestResult {
    let harness = isolated_app::harness("pip368_vm_type_secret", 8).await?;
    let pool = harness.state.db_pool.clone();
    let type_id = seed_type_row(&pool, "vmtype-secret", None, None).await?;

    // A real secret-backed custom field on this content type, created through the
    // production definition/value services (this type has no public CF scope, so
    // the definition API cannot author it; this is product data, not a policy or
    // matrix change).
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'virtualization' \
         AND model = 'virtualmachinetype'",
    )
    .fetch_one(&pool)
    .await?;
    let field = format!("type_secret_{}", unique_suffix());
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
    set.insert(field.clone(), json!("vmtype-secret-value"));
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token(
            "virtualization.virtualmachinetype",
            &set,
            Default::default(),
        )
        .await?;
    // The route persists the sanitized (secret-stripped) map, then applies the
    // secret intents in the same transaction. This fixture does the same.
    sqlx::query(
        "UPDATE virtualization_virtualmachinetype SET custom_field_data = $2 WHERE id = $1",
    )
    .bind(type_id)
    .bind(&outcome.custom_field_data)
    .execute(&pool)
    .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(type_id, outcome.secret_intents)
        .await?;
    let raw_before: Value = sqlx::query_scalar(
        "SELECT custom_field_data FROM virtualization_virtualmachinetype WHERE id = $1",
    )
    .bind(type_id)
    .fetch_one(&pool)
    .await?;
    assert!(
        raw_before.get(&field).is_none(),
        "a secret value never lands in the plaintext custom-field column"
    );
    let revealed = harness
        .state
        .services
        .custom_field_values
        .reveal_for_entity_token("virtualization.virtualmachinetype", type_id, &raw_before)
        .await?
        .to_value_map();
    assert_eq!(
        revealed[&field],
        json!("vmtype-secret-value"),
        "the fixture stored a real secret value behind the mask"
    );

    let (user, username) = seed_restricted_user(&pool, "pip368-vmtype-secret-write").await?;
    typed_type_policy(
        &pool,
        user,
        "pip368 vmtype secret update",
        "allow",
        "UPDATE",
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;
    let (status, body) = send_json(
        &harness.app,
        "PATCH",
        &format!("{TYPES}/{type_id}"),
        &cookie,
        Some(json!({"comments": "after"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only PATCH status");
    assert_eq!(body["comments"], json!("after"));
    assert_eq!(
        body["custom_fields"][&field],
        json!("****"),
        "the mutation response carries the canonical masked custom-field view"
    );
    let raw_after: Value = sqlx::query_scalar(
        "SELECT custom_field_data FROM virtualization_virtualmachinetype WHERE id = $1",
    )
    .bind(type_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        raw_after, raw_before,
        "masking must not rewrite the persisted custom-field column"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// `owner_id` is a `users_owner` reference, not an Inventory class.
///
/// The pre-existing contract only required that the owner exists: no Inventory
/// read of the owner identity was ever part of authoring a type. This pins that
/// contract through the real router with a user holding typed VM-type CREATE and
/// UPDATE only — no Inventory Read and no ConnectionTarget Read of any kind, so
/// every accepted request below is decided by mutation authority alone. It also
/// pins the actual omission/null behaviour: PATCH keeps an omitted owner and
/// clears an explicit null, while PUT takes the owner from its own body.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vm_type_write_owner_identity_uses_existing_non_inventory_contract() -> TestResult {
    let harness = isolated_app::harness("pip368_vm_type_owner", 8).await?;
    let pool = harness.state.db_pool.clone();
    let owner = create_owner(&harness.app, &harness.cookie, "vmtype-owner").await?;
    let second_owner = create_owner(&harness.app, &harness.cookie, "vmtype-owner-two").await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-vmtype-owner").await?;
    typed_type_policy(&pool, user, "pip368 vmtype owner create", "allow", "CREATE").await?;
    typed_type_policy(&pool, user, "pip368 vmtype owner update", "allow", "UPDATE").await?;
    let cookie = login(&harness.app, &username).await?;

    // CREATE attaching an existing owner: no owner read grant exists.
    let name = format!("vmtype-owner-create-{}", unique_suffix());
    let (status, body) = send_json(
        &harness.app,
        "POST",
        TYPES,
        &cookie,
        Some(json!({"name": name, "slug": name, "owner_id": owner.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "an existing owner needs no Inventory read of the owner identity"
    );
    let type_id = Uuid::parse_str(body["id"].as_str().ok_or("type id")?)?;
    assert_eq!(body["owner_id"], json!(owner.to_string()));
    let stored_owner: Option<Uuid> =
        sqlx::query_scalar("SELECT owner_id FROM virtualization_virtualmachinetype WHERE id = $1")
            .bind(type_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_owner,
        Some(owner),
        "the create persisted the owner reference"
    );

    // CREATE with a missing owner is a client validation error, not a denial, and
    // persists nothing.
    let missing_name = format!("vmtype-owner-missing-{}", unique_suffix());
    let (status, _) = send_json(
        &harness.app,
        "POST",
        TYPES,
        &cookie,
        Some(json!({
            "name": missing_name,
            "slug": missing_name,
            "owner_id": Uuid::now_v7().to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a missing owner is a validation error"
    );
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM virtualization_virtualmachinetype WHERE name = $1",
    )
    .bind(&missing_name)
    .fetch_one(&pool)
    .await?;
    assert_eq!(rows, 0, "a missing owner persists no row");

    // PATCH attaching a different existing owner: the update callsite needs no
    // owner read grant either.
    let (status, body) = send_json(
        &harness.app,
        "PATCH",
        &format!("{TYPES}/{type_id}"),
        &cookie,
        Some(json!({"owner_id": second_owner.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "PATCH attaches an existing owner without an owner read grant"
    );
    assert_eq!(body["owner_id"], json!(second_owner.to_string()));

    // An omitted owner is preserved by PATCH.
    let (status, body) = send_json(
        &harness.app,
        "PATCH",
        &format!("{TYPES}/{type_id}"),
        &cookie,
        Some(json!({"comments": "owner kept"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["owner_id"],
        json!(second_owner.to_string()),
        "an omitted owner keeps its stored reference"
    );

    // PUT carries the owner in its own body: re-sending it keeps it.
    let put_name = format!("vmtype-owner-put-{}", unique_suffix());
    let (status, body) = send_json(
        &harness.app,
        "PUT",
        &format!("{TYPES}/{type_id}"),
        &cookie,
        Some(json!({
            "name": put_name,
            "slug": put_name,
            "owner_id": second_owner.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "PUT accepts the existing owner without an owner read grant"
    );
    assert_eq!(body["owner_id"], json!(second_owner.to_string()));

    // PATCH with a missing owner fails as validation and changes nothing.
    let (status, _) = send_json(
        &harness.app,
        "PATCH",
        &format!("{TYPES}/{type_id}"),
        &cookie,
        Some(json!({"owner_id": Uuid::now_v7().to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a missing owner on PATCH is a validation error"
    );
    let unchanged: Option<Uuid> =
        sqlx::query_scalar("SELECT owner_id FROM virtualization_virtualmachinetype WHERE id = $1")
            .bind(type_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        unchanged,
        Some(second_owner),
        "a refused change leaves the stored owner untouched"
    );

    // An explicit null clears the nullable owner.
    let (status, body) = send_json(
        &harness.app,
        "PATCH",
        &format!("{TYPES}/{type_id}"),
        &cookie,
        Some(json!({"owner_id": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body["owner_id"].is_null(),
        "an explicit null clears the owner"
    );
    let cleared: Option<Uuid> =
        sqlx::query_scalar("SELECT owner_id FROM virtualization_virtualmachinetype WHERE id = $1")
            .bind(type_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(cleared, None, "the cleared owner is not stored");

    // PUT takes the owner from its body, so a body without one clears it.
    let put_name = format!("vmtype-owner-put-clear-{}", unique_suffix());
    let (status, body) = send_json(
        &harness.app,
        "PUT",
        &format!("{TYPES}/{type_id}"),
        &cookie,
        Some(json!({"name": put_name, "slug": put_name})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body["owner_id"].is_null(),
        "PUT without an owner leaves the reference empty"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
