//! PIP-368: rack-type reads are filtered by the caller's typed Inventory row
//! predicate and the hydrated manufacturer label by the caller's Manufacturer
//! scope; create/update/delete/bulk are decided on the stored preimage, the
//! effective candidate and each actual manufacturer reference by the canonical
//! authorizer inside the write transaction — no coarse Inventory preflight.
//!
//! The route mount is `/api/v1/inventory/rack_types`. Rack-type scoping is coarse
//! in the current policy matrix (`dcim.racktype` declares no attribute keys), so
//! the typed fixtures below are seeded directly and labelled: this shape is not
//! publicly authorable and the matrix is unchanged.
//!
//! `dcim_racktype` carries `owner_id`, `tags`, `external_id`,
//! `piping_synced_at`, `custom_field_data` and `comments` outside the REST
//! payload. The payload cannot name any of them, so those columns belong to other
//! owners and must survive every payload write.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use chrono::SubsecRound;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const RACK_TYPES: &str = "/api/v1/inventory/rack_types";
const MANUFACTURERS: &str = "/api/v1/inventory/manufacturers";
const RACK_TYPE_TOKEN: &str = "dcim.racktype";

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

fn inventory_allow(user: Uuid, name: &str, actions: &[&str]) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": actions,
        "resource_types": ["inventory"],
        "resources": ["inventory:*"],
        "subjects": [format!("user:{user}")],
        "enabled": true
    })
}

fn read_deny(user: Uuid, name: &str, resource: Uuid) -> Value {
    json!({
        "name": name,
        "effect": "deny",
        "actions": ["READ"],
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

/// A typed policy seeded directly. Rack-type and manufacturer scoping is coarse,
/// so the public writer rejects `object_type`-discriminated policies for them;
/// the fixture is labelled for that reason and the cache is bumped.
async fn typed_policy(
    pool: &sqlx::PgPool,
    user: Uuid,
    name: &str,
    effect: &str,
    action: &str,
    token: &str,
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
    .bind(json!({"attributes": {"object_type": token}}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await
}

/// A real Tag row; the stored UUID is what a rack type's `tags` column keeps.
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

/// A real Owner row; `dcim_racktype.owner_id` is a foreign key to it.
async fn seed_owner(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query("INSERT INTO users_owner (id, name, description) VALUES ($1, $2, '')")
        .bind(id)
        .bind(&name)
        .execute(pool)
        .await?;
    Ok(id)
}

async fn create_manufacturer(app: &Router, admin: &str, name: &str) -> TestResult<Uuid> {
    let payload = json!({"name": name, "slug": name}).to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        MANUFACTURERS,
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("manufacturer create answered {status}").into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Uuid::parse_str(
        value["id"].as_str().ok_or("manufacturer id")?,
    )?)
}

async fn create_rack_type(
    app: &Router,
    admin: &str,
    model: &str,
    manufacturer_id: Uuid,
) -> TestResult<Uuid> {
    let payload = json!({
        "manufacturer_id": manufacturer_id.to_string(),
        "model": model,
        "slug": model,
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        RACK_TYPES,
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("rack type create answered {status}").into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Uuid::parse_str(
        value["id"].as_str().ok_or("rack type id")?,
    )?)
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

/// A resource-scoped rack-type deny hides that row from the page, its total,
/// search, the empty page and detail; a typed READ allow admits the whole class
/// without a coarse collection read, another class's grant admits no rack type,
/// and no applicable grant is refused. A resource-scoped manufacturer deny
/// withholds only the joined label: the structural `manufacturer_id` and the
/// safe sort on the projected label stay intact.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_type_read_scope_scopes_rows_and_hides_unreadable_label() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let manufacturer_visible = create_manufacturer(
        &harness.app,
        &harness.cookie,
        &format!("manufacturer-visible-{}", unique_suffix()),
    )
    .await?;
    let manufacturer_hidden = create_manufacturer(
        &harness.app,
        &harness.cookie,
        &format!("manufacturer-hidden-{}", unique_suffix()),
    )
    .await?;
    let visible = create_rack_type(
        &harness.app,
        &harness.cookie,
        &format!("rack-type-visible-{}", unique_suffix()),
        manufacturer_visible,
    )
    .await?;
    let labelled_hidden = create_rack_type(
        &harness.app,
        &harness.cookie,
        &format!("rack-type-hidden-label-{}", unique_suffix()),
        manufacturer_hidden,
    )
    .await?;
    let denied = create_rack_type(
        &harness.app,
        &harness.cookie,
        &format!("rack-type-denied-{}", unique_suffix()),
        manufacturer_visible,
    )
    .await?;
    let denied_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_racktype WHERE id = $1")
        .bind(denied)
        .fetch_one(&pool)
        .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-rack-type-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 rack type read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_deny(user, "pip368 rack type row deny", denied),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_deny(
            user,
            "pip368 rack type manufacturer label deny",
            manufacturer_hidden,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // The migrated database ships a factory-default rack type, so the visible
    // total is the stored row count minus this test's denied row.
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_racktype")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{RACK_TYPES}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored rack type except the denied row is visible"
    );
    assert!(item_ids(&page).contains(&visible.to_string()));
    assert!(item_ids(&page).contains(&labelled_hidden.to_string()));
    assert!(!item_ids(&page).contains(&denied.to_string()));

    let visible_item = item(&page, visible);
    assert!(
        visible_item["manufacturer_name"].is_string(),
        "a readable manufacturer keeps its label"
    );
    assert_eq!(
        visible_item["manufacturer_id"],
        json!(manufacturer_visible.to_string()),
        "the structural manufacturer id is present"
    );
    let hidden_item = item(&page, labelled_hidden);
    assert_eq!(
        hidden_item["manufacturer_id"],
        json!(manufacturer_hidden.to_string()),
        "the unreadable manufacturer id stays structural"
    );
    assert!(
        hidden_item["manufacturer_name"].is_null(),
        "an unreadable manufacturer contributes no label"
    );

    let searched = get_json(
        &harness.app,
        &cookie,
        &format!("{RACK_TYPES}?search={denied_slug}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&searched),
        0,
        "denied rack type must not match search"
    );

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{RACK_TYPES}?limit=1&offset=100"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    // Sorting by the hydrated label uses the scoped output column, so it neither
    // fails nor reveals the unreadable name. Postgres sorts NULLs last ascending,
    // so the hidden label is the last row of the two this filter selects.
    let sorted = get_json(
        &harness.app,
        &cookie,
        &format!(
            "{RACK_TYPES}?manufacturer_id={manufacturer_visible},{manufacturer_hidden}\
             &sort=manufacturer&order=asc&limit=100"
        ),
    )
    .await?;
    assert_eq!(
        total(&sorted),
        2,
        "the manufacturer filter selects both rows"
    );
    let sorted_items = sorted["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(sorted_items.len(), 2, "safe sort returns both rows");
    assert_eq!(
        sorted_items[0]["id"],
        json!(visible.to_string()),
        "the readable label sorts before the hidden one"
    );
    assert!(
        sorted_items[1]["manufacturer_name"].is_null(),
        "the scoped sort never renders the unreadable label"
    );
    assert_eq!(
        sorted_items[1]["manufacturer_id"],
        json!(manufacturer_hidden.to_string()),
        "the sorted hidden row keeps its structural manufacturer id"
    );

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{RACK_TYPES}/{denied}")).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{RACK_TYPES}/{visible}")).await?,
        StatusCode::OK
    );

    // Class scope: a typed READ allow for this object_type, with no coarse
    // Inventory read, admits every rack type.
    let (class_user, class_username) =
        seed_restricted_user(&pool, "pip368-rack-type-class").await?;
    typed_policy(
        &pool,
        class_user,
        "pip368 rack type class read",
        "allow",
        "READ",
        RACK_TYPE_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = get_json(
        &harness.app,
        &class_cookie,
        &format!("{RACK_TYPES}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );

    // Class mismatch: a typed READ allow for another class admits no row here.
    let (other_user, other_username) =
        seed_restricted_user(&pool, "pip368-rack-type-other").await?;
    typed_policy(
        &pool,
        other_user,
        "pip368 rack type other class read",
        "allow",
        "READ",
        "dcim.site",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = get_json(
        &harness.app,
        &other_cookie,
        &format!("{RACK_TYPES}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no rack type"
    );
    assert!(item_ids(&other_page).is_empty());

    // No applicable grant at all is refused, not rendered as an empty page.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-rack-type-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    assert_eq!(
        get_status(&harness.app, &none_cookie, RACK_TYPES).await?,
        StatusCode::FORBIDDEN
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is conditional on the candidate row and the actual manufacturer
/// reference: an object-scoped CREATE fixture with no collection-wide Create is
/// enough once the referenced manufacturer is readable, a reference without
/// Manufacturer Read is refused with no persisted row, and a missing manufacturer
/// id is a validation error rather than a policy denial.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_type_create_is_conditional_and_denies_unreadable_manufacturer() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let manufacturer = create_manufacturer(
        &harness.app,
        &harness.cookie,
        &format!("manufacturer-ref-{}", unique_suffix()),
    )
    .await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-rack-type-create").await?;
    typed_policy(
        &pool,
        user,
        "pip368 rack type conditional create",
        "allow",
        "CREATE",
        RACK_TYPE_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // The typed CREATE alone is enough for the row; the manufacturer reference
    // still fails closed until its own Read is granted.
    let referenced = format!("rack-type-ref-denied-{}", unique_suffix());
    let referenced_payload = json!({
        "manufacturer_id": manufacturer.to_string(),
        "model": referenced,
        "slug": referenced,
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        RACK_TYPES,
        Some(referenced_payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "unreadable manufacturer ref");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_racktype WHERE slug = $1")
        .bind(&referenced)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "denied reference persists nothing");

    let missing = format!("rack-type-ref-missing-{}", unique_suffix());
    let missing_payload = json!({
        "manufacturer_id": Uuid::now_v7().to_string(),
        "model": missing,
        "slug": missing,
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        RACK_TYPES,
        Some(missing_payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "missing manufacturer reference is a validation error"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_racktype WHERE slug = $1")
        .bind(&missing)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a missing reference persists nothing");

    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 rack type manufacturer read"),
    )
    .await?;
    let allowed = format!("rack-type-ref-allowed-{}", unique_suffix());
    let allowed_payload = json!({
        "manufacturer_id": manufacturer.to_string(),
        "model": allowed,
        "slug": allowed,
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        RACK_TYPES,
        Some(allowed_payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a readable manufacturer reference is admitted"
    );
    let created: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(created["manufacturer_id"], json!(manufacturer.to_string()));
    assert_eq!(created["owner_id"], Value::Null, "the route pins the owner");
    let stored_manufacturer: Option<Uuid> =
        sqlx::query_scalar("SELECT manufacturer_id FROM dcim_racktype WHERE slug = $1")
            .bind(&allowed)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_manufacturer, Some(manufacturer));

    // A typed CREATE deny refuses the write even though a coarse collection
    // Create was separately granted.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-rack-type-create-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(denied_user, "pip368 rack type coarse create", &["CREATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 rack type create deny",
        "deny",
        "CREATE",
        RACK_TYPE_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused = format!("rack-type-create-denied-{}", unique_suffix());
    let refused_payload = json!({
        "manufacturer_id": manufacturer.to_string(),
        "model": refused,
        "slug": refused,
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        RACK_TYPES,
        Some(refused_payload.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed create deny status");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_racktype WHERE slug = $1")
        .bind(&refused)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused create persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the locked stored row; a newly attached
/// manufacturer needs its own Read; the payload keeps tags, the owner, the
/// custom fields and the import metadata it cannot name; an omitted reference
/// stays stored; a missing delete reports the missing row.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_type_mutation_authority_preserves_metadata_and_reference() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let manufacturer_original = create_manufacturer(
        &harness.app,
        &harness.cookie,
        &format!("manufacturer-original-{}", unique_suffix()),
    )
    .await?;
    let manufacturer_attached = create_manufacturer(
        &harness.app,
        &harness.cookie,
        &format!("manufacturer-attached-{}", unique_suffix()),
    )
    .await?;
    let rack_type_id = create_rack_type(
        &harness.app,
        &harness.cookie,
        &format!("rack-type-mutate-{}", unique_suffix()),
        manufacturer_original,
    )
    .await?;
    let deletable = create_rack_type(
        &harness.app,
        &harness.cookie,
        &format!("rack-type-deletable-{}", unique_suffix()),
        manufacturer_original,
    )
    .await?;
    let tag = seed_tag(&pool, "pip368-rack-type-tag").await?;
    let owner = seed_owner(&pool, "pip368-rack-type-owner").await?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    sqlx::query(
        "UPDATE dcim_racktype \
         SET tags = $2, owner_id = $3, external_id = $4, piping_synced_at = $5, \
             comments = 'imported comment', custom_field_data = $6, \
             cooling_capability = 'hybrid', cooling_capacity = 12.5 \
         WHERE id = $1",
    )
    .bind(rack_type_id)
    .bind(vec![tag.to_string()])
    .bind(owner)
    .bind(4242_i64)
    .bind(piping_synced_at)
    // A stored key with no current definition: import metadata this route never
    // understood, which a payload write must not discard.
    .bind(json!({"rack_type_note": "kept", "retired_import_key": {"keep": true}}))
    .execute(&pool)
    .await?;
    let original_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_racktype WHERE id = $1")
        .bind(rack_type_id)
        .fetch_one(&pool)
        .await?;

    // The denied caller holds a broad Inventory UPDATE/DELETE allow; every
    // refusal below is the object-scoped deny.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-rack-type-denied").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            "pip368 rack type denied broad",
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 rack type update deny",
        "deny",
        "UPDATE",
        RACK_TYPE_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": "pip368 rack type delete deny",
            "effect": "deny",
            "actions": ["DELETE"],
            "resource_types": ["inventory"],
            "resources": [format!("inventory:{deletable}")],
            "subjects": [format!("user:{denied_user}")],
            "enabled": true
        }),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;

    let update = json!({"model": "rack-type-renamed-denied", "slug": "rack-type-renamed-denied"})
        .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RACK_TYPES}/{rack_type_id}"),
        Some(update.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let stored_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_racktype WHERE id = $1")
        .bind(rack_type_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        stored_slug, original_slug,
        "a denied update must not change the row"
    );

    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{RACK_TYPES}/{deletable}"),
        None,
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let still_there: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_racktype WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(still_there, 1, "a denied delete must keep the row");

    // Mutation-only authority: typed UPDATE and DELETE allows, no standalone
    // Rack Type Read grant for this caller.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-rack-type-allowed").await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 rack type update allow",
        "allow",
        "UPDATE",
        RACK_TYPE_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 rack type delete allow",
        "allow",
        "DELETE",
        RACK_TYPE_TOKEN,
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let new_slug = format!("rack-type-renamed-{}", unique_suffix());
    let changed_ref = json!({
        "model": "rack-type-renamed-ref",
        "slug": new_slug,
        "manufacturer_id": manufacturer_attached.to_string(),
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RACK_TYPES}/{rack_type_id}"),
        Some(changed_ref.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a newly attached manufacturer needs its own Read"
    );
    let stored_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_racktype WHERE id = $1")
        .bind(rack_type_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        stored_slug, original_slug,
        "a denied reference leaves the row unchanged"
    );

    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(allowed_user, "pip368 rack type manufacturer read"),
    )
    .await?;
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RACK_TYPES}/{rack_type_id}"),
        Some(changed_ref.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["slug"], json!(new_slug));
    assert_eq!(
        body["manufacturer_id"],
        json!(manufacturer_attached.to_string())
    );
    assert_eq!(
        body["tags"],
        json!([tag.to_string()]),
        "the stored response carries the preserved real tag UUID"
    );
    assert_eq!(
        body["owner_id"],
        json!(owner.to_string()),
        "the stored response carries the preserved owner"
    );
    assert_eq!(
        body["external_id"],
        json!(4242),
        "the stored response carries the preserved import id"
    );
    assert_eq!(
        body["cooling_capability"],
        json!("hybrid"),
        "an untouched cooling field keeps its stored value"
    );
    assert_eq!(
        body["cooling_capacity"],
        json!(12.5),
        "an untouched cooling capacity keeps its stored value"
    );

    let (tags, stored_owner, custom_fields, external_id, stored_piping, comments, stored_mfr): (
        Vec<String>,
        Option<Uuid>,
        Value,
        Option<i64>,
        Option<chrono::DateTime<chrono::Utc>>,
        String,
        Option<Uuid>,
    ) = sqlx::query_as(
        "SELECT tags, owner_id, custom_field_data, external_id, piping_synced_at, comments, \
                manufacturer_id \
         FROM dcim_racktype WHERE id = $1",
    )
    .bind(rack_type_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(tags, vec![tag.to_string()], "tag UUID preserved");
    assert_eq!(stored_owner, Some(owner), "owner preserved");
    assert_eq!(external_id, Some(4242), "external metadata preserved");
    assert_eq!(
        stored_piping,
        Some(piping_synced_at),
        "piping watermark preserved"
    );
    assert_eq!(comments, "imported comment", "comments preserved");
    assert_eq!(
        custom_fields["retired_import_key"],
        json!({"keep": true}),
        "the custom-field column this route cannot write is untouched"
    );
    assert_eq!(custom_fields["rack_type_note"], json!("kept"));
    assert_eq!(stored_mfr, Some(manufacturer_attached));

    // Unchanged control: omitting manufacturer_id keeps the stored reference and
    // an omitted slug keeps the stored slug.
    let unchanged = json!({"model": "rack-type-renamed-unchanged"}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RACK_TYPES}/{rack_type_id}"),
        Some(unchanged.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "omitted reference update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["manufacturer_id"],
        json!(manufacturer_attached.to_string()),
        "an omitted manufacturer_id keeps the stored reference"
    );
    assert_eq!(
        body["slug"],
        json!(new_slug),
        "an omitted slug is not regenerated"
    );

    // Mutation-only delete, then the missing-row contract of the same route.
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{RACK_TYPES}/{deletable}"),
        None,
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "allowed delete status");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_racktype WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "allowed delete removes the row");
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{RACK_TYPES}/{deletable}"),
        None,
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an absent delete reports a missing row"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The cooling contract of this resource: creation defaults, an omitted patch
/// keeps the stored value, an explicit `null` clears it, the codec rejects an
/// invalid payload without changing the row, and the *effective* (stored plus
/// payload) state is validated under the row lock — a stored value the codec
/// refuses blocks an unrelated update until the payload repairs it.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_type_cooling_contract_and_effective_state() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let manufacturer = create_manufacturer(
        &harness.app,
        &harness.cookie,
        &format!("manufacturer-cooling-{}", unique_suffix()),
    )
    .await?;

    // Omission: the resource keeps its own documented creation defaults.
    let defaults_model = format!("rack-type-defaults-{}", unique_suffix());
    let defaults_payload = json!({
        "manufacturer_id": manufacturer.to_string(),
        "model": defaults_model,
        "slug": defaults_model,
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        RACK_TYPES,
        Some(defaults_payload.as_str()),
        Some(&harness.cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "defaults create status");
    let created: Value = serde_json::from_slice(&bytes)?;
    let defaults_id = Uuid::parse_str(created["id"].as_str().ok_or("rack type id")?)?;
    assert!(
        created["cooling_capability"].is_null(),
        "an omitted cooling capability stays null"
    );
    assert!(
        created["cooling_capacity"].is_null(),
        "an omitted cooling capacity stays null"
    );
    assert_eq!(created["form_factor"], json!(""), "form_factor default");
    assert_eq!(created["width"], json!(0), "width default");
    assert_eq!(created["u_height"], json!(0), "u_height default");
    assert_eq!(created["starting_unit"], json!(1), "starting_unit default");
    assert_eq!(created["desc_units"], json!(false), "desc_units default");
    let stored_defaults: (Option<String>, Option<f64>) = sqlx::query_as(
        "SELECT cooling_capability, cooling_capacity::float8 FROM dcim_racktype WHERE id = $1",
    )
    .bind(defaults_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored_defaults,
        (None, None),
        "omitted cooling values are stored as NULL, not as defaults"
    );

    // Explicit values round-trip through the new writer.
    let cooled_model = format!("rack-type-cooled-{}", unique_suffix());
    let cooled_payload = json!({
        "manufacturer_id": manufacturer.to_string(),
        "model": cooled_model,
        "slug": cooled_model,
        "cooling_capability": "liquid-only",
        "cooling_capacity": 200.25,
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        RACK_TYPES,
        Some(cooled_payload.as_str()),
        Some(&harness.cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "cooled create status");
    let created: Value = serde_json::from_slice(&bytes)?;
    let cooled_id = Uuid::parse_str(created["id"].as_str().ok_or("cooled id")?)?;
    assert_eq!(created["cooling_capability"], json!("liquid-only"));
    assert_eq!(created["cooling_capacity"], json!(200.25));
    let stored: (Option<String>, Option<f64>) = sqlx::query_as(
        "SELECT cooling_capability, cooling_capacity::float8 FROM dcim_racktype WHERE id = $1",
    )
    .bind(cooled_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, (Some("liquid-only".into()), Some(200.25)));

    // An empty patch keeps both stored values.
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RACK_TYPES}/{cooled_id}"),
        Some("{}"),
        Some(&harness.cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "empty patch status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["cooling_capability"], json!("liquid-only"));
    assert_eq!(body["cooling_capacity"], json!(200.25));

    // An explicit null clears only the field it names.
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RACK_TYPES}/{cooled_id}"),
        Some(r#"{"cooling_capacity":null}"#),
        Some(&harness.cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "null capacity status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["cooling_capability"],
        json!("liquid-only"),
        "nulling the capacity keeps the capability"
    );
    assert!(
        body["cooling_capacity"].is_null(),
        "an explicit null clears the capacity"
    );

    // An invalid payload is refused and changes nothing.
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RACK_TYPES}/{cooled_id}"),
        Some(r#"{"cooling_capability":"nonsense","description":"never"}"#),
        Some(&harness.cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "invalid capability status");
    let (capability, description): (Option<String>, String) =
        sqlx::query_as("SELECT cooling_capability, description FROM dcim_racktype WHERE id = $1")
            .bind(cooled_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(capability, Some("liquid-only".into()));
    assert_eq!(description, "", "a refused update changes nothing");

    // Effective state: stored import data the codec refuses blocks an unrelated
    // update, and a payload that repairs it is admitted. The database check
    // constraint is dropped on this isolated fixture so the stored preimage can
    // hold a value the product's codec rejects.
    sqlx::query(
        "DO $$DECLARE target record; \
         BEGIN \
             FOR target IN \
                 SELECT conname FROM pg_constraint \
                 WHERE conrelid = 'dcim_racktype'::regclass AND contype = 'c' \
                   AND pg_get_constraintdef(oid) ILIKE '%cooling_capability%' \
             LOOP \
                 EXECUTE format('ALTER TABLE dcim_racktype DROP CONSTRAINT %I', target.conname); \
             END LOOP; \
         END$$",
    )
    .execute(&pool)
    .await?;
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_constraint \
         WHERE conrelid = 'dcim_racktype'::regclass AND contype = 'c' \
           AND pg_get_constraintdef(oid) ILIKE '%cooling_capability%'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(remaining, 0, "the fixture can now store a refused value");
    sqlx::query(
        "UPDATE dcim_racktype SET cooling_capability = 'retired-import', cooling_capacity = 25.5 \
         WHERE id = $1",
    )
    .bind(cooled_id)
    .execute(&pool)
    .await?;
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RACK_TYPES}/{cooled_id}"),
        Some(r#"{"description":"unrelated"}"#),
        Some(&harness.cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the effective stored cooling state is validated"
    );
    let (capability, capacity, description): (Option<String>, Option<f64>, String) =
        sqlx::query_as(
            "SELECT cooling_capability, cooling_capacity::float8, description \
         FROM dcim_racktype WHERE id = $1",
        )
        .bind(cooled_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(capability, Some("retired-import".into()));
    assert_eq!(capacity, Some(25.5));
    assert_eq!(description, "", "the refused update changed nothing");

    // Repairing the capability admits the same write and keeps the capacity.
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RACK_TYPES}/{cooled_id}"),
        Some(r#"{"cooling_capability":"hybrid","description":"unrelated"}"#),
        Some(&harness.cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "repairing update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["cooling_capability"], json!("hybrid"));
    assert_eq!(
        body["cooling_capacity"],
        json!(25.5),
        "the untouched capacity keeps its stored value"
    );
    assert_eq!(body["description"], json!("unrelated"));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Authority is decided on the locked row before any data-dependent validation.
/// A shape-valid update that carries no cooling value from a caller without
/// Update authority must answer 403 even while the stored cooling state the
/// codec refuses would make the very same request a 400 for an authorized
/// caller; the refused request changes nothing. The authorized caller still gets
/// the data-dependent 400 and can repair the stored state, so object authority
/// moves ahead of the guard without weakening it.
///
/// Pre-fix this case fails on the observer's status: the repository validates
/// effective stored cooling before the Update decision, so a caller with no
/// Update right observes the data-dependent 400 instead of the policy 403.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_type_update_denies_before_effective_cooling_validation() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let manufacturer = create_manufacturer(
        &harness.app,
        &harness.cookie,
        &format!("manufacturer-order-{}", unique_suffix()),
    )
    .await?;
    let rack_type_id = create_rack_type(
        &harness.app,
        &harness.cookie,
        &format!("rack-type-order-{}", unique_suffix()),
        manufacturer,
    )
    .await?;

    // The same legacy fixture as the cooling case: stored import data the codec
    // refuses. The database check constraint is dropped on this isolated
    // fixture so the stored preimage can hold the value the product rejects.
    sqlx::query(
        "DO $$DECLARE target record; \
         BEGIN \
             FOR target IN \
                 SELECT conname FROM pg_constraint \
                 WHERE conrelid = 'dcim_racktype'::regclass AND contype = 'c' \
                   AND pg_get_constraintdef(oid) ILIKE '%cooling_capability%' \
             LOOP \
                 EXECUTE format('ALTER TABLE dcim_racktype DROP CONSTRAINT %I', target.conname); \
             END LOOP; \
         END$$",
    )
    .execute(&pool)
    .await?;
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_constraint \
         WHERE conrelid = 'dcim_racktype'::regclass AND contype = 'c' \
           AND pg_get_constraintdef(oid) ILIKE '%cooling_capability%'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(remaining, 0, "the fixture can now store a refused value");
    sqlx::query(
        "UPDATE dcim_racktype \
         SET cooling_capability = 'retired-import', cooling_capacity = 25.5, description = '' \
         WHERE id = $1",
    )
    .bind(rack_type_id)
    .execute(&pool)
    .await?;

    // The observer may read the row but holds no Update authority at all.
    let (observer, observer_username) =
        seed_restricted_user(&pool, "pip368-rack-type-order-observer").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(observer, "pip368 rack type order observer read"),
    )
    .await?;
    let observer_cookie = login(&harness.app, &observer_username).await?;
    assert_eq!(
        get_status(
            &harness.app,
            &observer_cookie,
            &format!("{RACK_TYPES}/{rack_type_id}")
        )
        .await?,
        StatusCode::OK,
        "the observer is a real reader of this row"
    );

    // Neither a shape-valid empty patch nor a description-only patch carries a
    // cooling value, so the refusal can only be the missing Update authority.
    for body in ["{}", r#"{"description":"observer"}"#] {
        let (status, _) = common::request_with_auth(
            &harness.app,
            "PUT",
            &format!("{RACK_TYPES}/{rack_type_id}"),
            Some(body),
            Some(&observer_cookie),
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "no Update authority is a 403 before the data-dependent cooling guard: {body}"
        );
    }
    let (capability, description): (Option<String>, String) =
        sqlx::query_as("SELECT cooling_capability, description FROM dcim_racktype WHERE id = $1")
            .bind(rack_type_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        capability,
        Some("retired-import".into()),
        "a refused update keeps the stored cooling value"
    );
    assert_eq!(description, "", "a refused update changes nothing");

    // The authorized actor reaches the effective-state guard and still sees the
    // data-dependent refusal.
    let (authorized, authorized_username) =
        seed_restricted_user(&pool, "pip368-rack-type-order-authorized").await?;
    typed_policy(
        &pool,
        authorized,
        "pip368 rack type order update allow",
        "allow",
        "UPDATE",
        RACK_TYPE_TOKEN,
    )
    .await?;
    let authorized_cookie = login(&harness.app, &authorized_username).await?;
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RACK_TYPES}/{rack_type_id}"),
        Some(r#"{"description":"authorized"}"#),
        Some(&authorized_cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an authorized caller still gets the effective-state validation"
    );
    let (capability, capacity, description): (Option<String>, Option<f64>, String) =
        sqlx::query_as(
            "SELECT cooling_capability, cooling_capacity::float8, description \
         FROM dcim_racktype WHERE id = $1",
        )
        .bind(rack_type_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        (capability.as_deref(), capacity),
        (Some("retired-import"), Some(25.5)),
        "the refused authorized update keeps the stored cooling state"
    );
    assert_eq!(
        description, "",
        "the refused authorized update changed nothing"
    );

    // Repair control: the same actor admits a payload whose effective state the
    // codec accepts, and the untouched capacity survives.
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RACK_TYPES}/{rack_type_id}"),
        Some(r#"{"cooling_capability":"hybrid","description":"authorized"}"#),
        Some(&authorized_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "repairing update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["cooling_capability"], json!("hybrid"));
    assert_eq!(
        body["cooling_capacity"],
        json!(25.5),
        "the untouched capacity keeps its stored value"
    );
    assert_eq!(body["description"], json!("authorized"));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The bulk endpoint keeps the repository-atomic contract: every candidate and
/// every actual manufacturer reference is decided before the first insert, so a
/// policy refusal aborts the whole batch, while an insert conflict in one
/// savepoint stays a per-item error beside the rows that succeeded. A malformed
/// item is a request validation error, distinct from both.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_type_bulk_is_atomic_for_policy_and_per_item_for_conflicts() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let manufacturer = create_manufacturer(
        &harness.app,
        &harness.cookie,
        &format!("manufacturer-bulk-{}", unique_suffix()),
    )
    .await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-rack-type-bulk").await?;
    typed_policy(
        &pool,
        user,
        "pip368 rack type bulk create",
        "allow",
        "CREATE",
        RACK_TYPE_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // One candidate references a manufacturer the caller may not read: the whole
    // batch is refused before the first insert.
    let unreferenced = format!("rack-type-bulk-plain-{}", unique_suffix());
    let referenced = format!("rack-type-bulk-ref-{}", unique_suffix());
    let denied_bulk = json!({"items": [
        {
            "manufacturer_id": manufacturer.to_string(),
            "model": unreferenced,
            "slug": unreferenced
        },
        {
            "manufacturer_id": manufacturer.to_string(),
            "model": referenced,
            "slug": referenced
        }
    ]})
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{RACK_TYPES}/bulk"),
        Some(denied_bulk.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a bulk reference denial fails the whole request"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_racktype WHERE slug = ANY($1)")
            .bind(vec![unreferenced.clone(), referenced.clone()])
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "a refused batch persists no partial row");

    // Allowed control: the same batch is admitted once the reference is readable.
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 rack type bulk manufacturer read"),
    )
    .await?;
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{RACK_TYPES}/bulk"),
        Some(denied_bulk.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "allowed bulk status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(2),
        "the original DTO reports both created rows"
    );
    assert_eq!(
        body["errors"].as_array().map(Vec::len),
        Some(0),
        "the original DTO carries no per-item errors"
    );
    let created = body["created"].as_array().cloned().unwrap_or_default();
    let referenced_created = created
        .iter()
        .find(|row| row["slug"] == json!(referenced))
        .cloned()
        .unwrap_or(Value::Null);
    for key in [
        "id",
        "manufacturer_id",
        "model",
        "slug",
        "form_factor",
        "width",
        "u_height",
        "cooling_capability",
        "owner_id",
        "tags",
    ] {
        assert!(
            referenced_created.get(key).is_some(),
            "bulk DTO keeps the RackTypeResponse field {key}"
        );
    }
    assert_eq!(
        referenced_created["manufacturer_id"],
        json!(manufacturer.to_string())
    );

    // SQL conflict: the duplicate keeps its own per-item error while the sibling
    // is created in the same transaction.
    let first = format!("rack-type-bulk-first-{}", unique_suffix());
    let duplicate = format!("rack-type-bulk-duplicate-{}", unique_suffix());
    let shared_slug = format!("rack-type-bulk-slug-{}", unique_suffix());
    let conflict_bulk = json!({"items": [
        {
            "manufacturer_id": manufacturer.to_string(),
            "model": first,
            "slug": shared_slug
        },
        {
            "manufacturer_id": manufacturer.to_string(),
            "model": duplicate,
            "slug": shared_slug
        }
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{RACK_TYPES}/bulk"),
        Some(conflict_bulk.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "conflict bulk envelope status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(1),
        "the first candidate is created"
    );
    let errors = body["errors"].as_array().cloned().unwrap_or_default();
    assert_eq!(errors.len(), 1, "the duplicate row is one item error");
    let duplicate_error = errors[0].as_str().ok_or("error string")?;
    assert!(
        duplicate_error.contains("duplicate key"),
        "the per-item error is the real insert conflict: {duplicate_error}"
    );
    assert!(
        duplicate_error.contains(&duplicate),
        "the per-item error names the refused row: {duplicate_error}"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_racktype WHERE slug = $1")
        .bind(&shared_slug)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 1, "the duplicate left no second row");

    // Request validation is a different outcome from both: the whole request is
    // rejected before the batch transaction starts, so even the valid sibling is
    // not written.
    let valid = format!("rack-type-bulk-valid-{}", unique_suffix());
    let invalid_bulk = json!({"items": [
        {
            "manufacturer_id": manufacturer.to_string(),
            "model": valid,
            "slug": valid
        },
        {
            "manufacturer_id": manufacturer.to_string(),
            "model": "   ",
            "slug": format!("rack-type-bulk-invalid-{}", unique_suffix())
        }
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{RACK_TYPES}/bulk"),
        Some(invalid_bulk.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a malformed item is a validation error"
    );
    let body: Value = serde_json::from_slice(&bytes)?;
    let message = body["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("item 1") && message.contains("model is required"),
        "the validation error names the row and the field: {message}"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_racktype WHERE slug = $1")
        .bind(&valid)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        persisted, 0,
        "a rejected request writes neither the valid nor the invalid item"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
