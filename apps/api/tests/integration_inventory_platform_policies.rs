//! PIP-368: platform reads are filtered by the caller's typed Inventory row
//! predicate, the hydrated manufacturer label is withheld while its structural
//! id stays, and writes are decided on the candidate/stored row by the canonical
//! authorizer without a coarse Inventory preflight.
//!
//! The route mount is `/api/v1/inventory/platforms`. Typed `object_type`
//! fixtures are seeded directly and labelled: platform and manufacturer scoping
//! is coarse in the current matrix, so this shape is not publicly authorable.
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

const PLATFORMS: &str = "/api/v1/inventory/platforms";
const MANUFACTURERS: &str = "/api/v1/inventory/manufacturers";
const PLATFORM_TOKEN: &str = "dcim.platform";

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

/// A typed policy seeded directly. Platform and manufacturer scoping is coarse,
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

async fn create_platform(
    app: &Router,
    admin: &str,
    name: &str,
    manufacturer_id: Option<Uuid>,
) -> TestResult<Uuid> {
    let payload = json!({
        "name": name,
        "slug": name,
        "manufacturer_id": manufacturer_id.map(|id| id.to_string()),
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        PLATFORMS,
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("platform create answered {status}").into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Uuid::parse_str(value["id"].as_str().ok_or("platform id")?)?)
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

/// A resource-scoped platform deny hides that row from the page, total, search,
/// empty page and detail; a resource-scoped manufacturer deny withholds only the
/// joined label, keeping the structural manufacturer id and its sort working.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn platform_read_deny_scopes_rows_and_hides_only_unreadable_label() -> TestResult {
    let harness = isolated_app::harness("pip368_platform", 8).await?;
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
    let visible = create_platform(
        &harness.app,
        &harness.cookie,
        &format!("platform-visible-{}", unique_suffix()),
        Some(manufacturer_visible),
    )
    .await?;
    let labelled_hidden = create_platform(
        &harness.app,
        &harness.cookie,
        &format!("platform-hidden-label-{}", unique_suffix()),
        Some(manufacturer_hidden),
    )
    .await?;
    let denied = create_platform(
        &harness.app,
        &harness.cookie,
        &format!("platform-denied-{}", unique_suffix()),
        None,
    )
    .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-platform-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 platform read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_deny(user, "pip368 platform row deny", denied),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_deny(user, "pip368 manufacturer label deny", manufacturer_hidden),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // The migrated database ships factory-default platforms, so the visible total
    // is the stored row count minus this test's denied platform.
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_platform")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{PLATFORMS}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored platform except the denied row is visible"
    );
    assert!(item_ids(&page).contains(&visible.to_string()));
    assert!(item_ids(&page).contains(&labelled_hidden.to_string()));
    assert!(!item_ids(&page).contains(&denied.to_string()));

    let visible_item = item(&page, visible);
    assert!(
        visible_item["manufacturer_name"].is_string(),
        "a readable manufacturer keeps its label"
    );
    let hidden_item = item(&page, labelled_hidden);
    assert_eq!(
        hidden_item["manufacturer_id"],
        json!(manufacturer_hidden.to_string()),
        "the structural manufacturer id stays visible"
    );
    assert!(
        hidden_item["manufacturer_name"].is_null(),
        "an unreadable manufacturer contributes no label"
    );

    let searched = get_json(
        &harness.app,
        &cookie,
        &format!("{PLATFORMS}?search=platform-denied&limit=100"),
    )
    .await?;
    assert_eq!(total(&searched), 0, "denied platform must not match search");

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{PLATFORMS}?limit=1&offset=100"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    // Sorting by the hydrated label uses the scoped output column: it must not
    // fail, and the hidden label stays null in the sorted page.
    let sorted = get_json(
        &harness.app,
        &cookie,
        &format!("{PLATFORMS}?sort=manufacturer&order=asc&limit=100"),
    )
    .await?;
    assert_eq!(total(&sorted), expected_visible);
    assert!(
        item(&sorted, labelled_hidden)["manufacturer_name"].is_null(),
        "scoped sort must not reveal the unreadable label"
    );
    assert!(
        item(&sorted, visible)["manufacturer_name"].is_string(),
        "scoped sort keeps readable labels"
    );

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{PLATFORMS}/{denied}")).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{PLATFORMS}/{visible}")).await?,
        StatusCode::OK
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is conditional on the candidate row and the actual manufacturer
/// reference: an object-scoped CREATE fixture with no collection-wide Create is
/// enough for an unreferenced row, a referenced row without Manufacturer Read is
/// refused with no persisted row, and a missing manufacturer id is a validation
/// error rather than a policy denial.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn platform_create_is_conditional_and_denies_unreadable_manufacturer() -> TestResult {
    let harness = isolated_app::harness("pip368_platform", 8).await?;
    let pool = harness.state.db_pool.clone();
    let manufacturer = create_manufacturer(
        &harness.app,
        &harness.cookie,
        &format!("manufacturer-ref-{}", unique_suffix()),
    )
    .await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-platform-create").await?;
    typed_policy(
        &pool,
        user,
        "pip368 platform conditional create",
        "allow",
        "CREATE",
        PLATFORM_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let plain = format!("platform-conditional-{}", unique_suffix());
    let plain_payload = json!({"name": plain, "slug": plain}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        PLATFORMS,
        Some(plain_payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");
    let created: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(created["name"], json!(plain));
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_platform WHERE slug = $1")
        .bind(&plain)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 1, "conditional create persists the row");

    let referenced = format!("platform-ref-denied-{}", unique_suffix());
    let referenced_payload = json!({
        "name": referenced,
        "slug": referenced,
        "manufacturer_id": manufacturer.to_string(),
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        PLATFORMS,
        Some(referenced_payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "unreadable manufacturer ref");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_platform WHERE slug = $1")
        .bind(&referenced)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "denied reference persists nothing");

    let missing = format!("platform-ref-missing-{}", unique_suffix());
    let missing_payload = json!({
        "name": missing,
        "slug": missing,
        "manufacturer_id": Uuid::now_v7().to_string(),
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        PLATFORMS,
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

    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 platform manufacturer read"),
    )
    .await?;
    let allowed = format!("platform-ref-allowed-{}", unique_suffix());
    let allowed_payload = json!({
        "name": allowed,
        "slug": allowed,
        "manufacturer_id": manufacturer.to_string(),
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        PLATFORMS,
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
    let stored_manufacturer: Option<Uuid> =
        sqlx::query_scalar("SELECT manufacturer_id FROM dcim_platform WHERE slug = $1")
            .bind(&allowed)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_manufacturer, Some(manufacturer));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the stored/candidate row; a newly attached
/// manufacturer needs its own Read; the existing PUT keeps omitted fields,
/// metadata and tags; bulk authorization is all-or-nothing in one transaction
/// while insert conflicts keep the per-item error contract.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn platform_mutation_and_atomic_bulk_authority() -> TestResult {
    let harness = isolated_app::harness("pip368_platform", 8).await?;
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
    let platform_id = create_platform(
        &harness.app,
        &harness.cookie,
        &format!("platform-mutate-{}", unique_suffix()),
        Some(manufacturer_original),
    )
    .await?;
    let tag = seed_tag(&pool, "pip368-platform-tag").await?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    sqlx::query(
        "UPDATE dcim_platform \
         SET tags = $2, custom_field_data = $3, external_id = $4, piping_synced_at = $5 \
         WHERE id = $1",
    )
    .bind(platform_id)
    .bind(vec![tag.to_string()])
    .bind(json!({"platform_note": "kept"}))
    .bind(888_i64)
    .bind(piping_synced_at)
    .execute(&pool)
    .await?;
    let original_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_platform WHERE id = $1")
        .bind(platform_id)
        .fetch_one(&pool)
        .await?;

    // The denied caller holds a broad Inventory UPDATE/DELETE allow; the
    // refusal is the object-scoped deny.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-platform-denied").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            "pip368 platform denied broad",
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 platform update deny",
        "deny",
        "UPDATE",
        PLATFORM_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": "pip368 platform delete deny",
            "effect": "deny",
            "actions": ["DELETE"],
            "resource_types": ["inventory"],
            "resources": [format!("inventory:{platform_id}")],
            "subjects": [format!("user:{denied_user}")],
            "enabled": true
        }),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;

    let update =
        json!({"name": "platform-renamed-denied", "slug": "platform-renamed-denied"}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{PLATFORMS}/{platform_id}"),
        Some(update.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let stored_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_platform WHERE id = $1")
        .bind(platform_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        stored_slug, original_slug,
        "denied update must not change the row"
    );

    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{PLATFORMS}/{platform_id}"),
        None,
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let still_there: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_platform WHERE id = $1")
        .bind(platform_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(still_there, 1, "denied delete must keep the row");

    // Mutation-only update, no standalone Platform Read. Attaching a new
    // manufacturer first fails without its Read and changes nothing.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-platform-allowed").await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 platform update allow",
        "allow",
        "UPDATE",
        PLATFORM_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 platform delete allow",
        "allow",
        "DELETE",
        PLATFORM_TOKEN,
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let new_slug = format!("platform-renamed-{}", unique_suffix());
    let changed_ref = json!({
        "name": "platform-renamed-ref",
        "slug": new_slug,
        "manufacturer_id": manufacturer_attached.to_string(),
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{PLATFORMS}/{platform_id}"),
        Some(changed_ref.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "newly attached manufacturer needs its own Read"
    );
    let stored_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_platform WHERE id = $1")
        .bind(platform_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        stored_slug, original_slug,
        "denied reference leaves the row unchanged"
    );

    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(allowed_user, "pip368 platform manufacturer read"),
    )
    .await?;
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{PLATFORMS}/{platform_id}"),
        Some(changed_ref.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "allowed update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["slug"], json!(new_slug));
    assert_eq!(
        body["manufacturer_id"],
        json!(manufacturer_attached.to_string())
    );
    let (tags, custom_fields, external_id, stored_piping, stored_manufacturer): (
        Vec<String>,
        Value,
        Option<i64>,
        Option<chrono::DateTime<chrono::Utc>>,
        Option<Uuid>,
    ) = sqlx::query_as(
        "SELECT tags, custom_field_data, external_id, piping_synced_at, manufacturer_id \
         FROM dcim_platform WHERE id = $1",
    )
    .bind(platform_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(tags, vec![tag.to_string()], "tag UUID preserved");
    assert_eq!(
        custom_fields["platform_note"],
        json!("kept"),
        "custom fields preserved"
    );
    assert_eq!(external_id, Some(888), "external metadata preserved");
    assert_eq!(
        stored_piping,
        Some(piping_synced_at),
        "piping watermark preserved"
    );
    assert_eq!(stored_manufacturer, Some(manufacturer_attached));

    // Unchanged control: omitting manufacturer_id keeps the stored reference.
    let unchanged = json!({"name": "platform-renamed-unchanged"}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{PLATFORMS}/{platform_id}"),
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
        "omitted manufacturer_id cannot clear the reference"
    );
    let stored_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_platform WHERE id = $1")
        .bind(platform_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(stored_slug, new_slug, "omitted slug is unchanged");

    // Atomic bulk: one candidate references a manufacturer the caller may not
    // read, so the whole batch is refused and the unreferenced candidate is not
    // persisted either.
    let (bulk_user, bulk_username) = seed_restricted_user(&pool, "pip368-platform-bulk").await?;
    typed_policy(
        &pool,
        bulk_user,
        "pip368 platform bulk create",
        "allow",
        "CREATE",
        PLATFORM_TOKEN,
    )
    .await?;
    let bulk_cookie = login(&harness.app, &bulk_username).await?;
    let unreferenced = format!("platform-bulk-plain-{}", unique_suffix());
    let referenced = format!("platform-bulk-ref-{}", unique_suffix());
    let denied_bulk = json!({"items": [
        {"name": unreferenced, "slug": unreferenced},
        {"name": referenced, "slug": referenced, "manufacturer_id": manufacturer_attached.to_string()},
    ]})
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{PLATFORMS}/bulk"),
        Some(denied_bulk.as_str()),
        Some(&bulk_cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "bulk candidate denial fails the whole request"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_platform WHERE slug = ANY($1)")
            .bind(vec![unreferenced.clone(), referenced.clone()])
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "denied bulk persists no partial row");

    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(bulk_user, "pip368 platform bulk manufacturer read"),
    )
    .await?;
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{PLATFORMS}/bulk"),
        Some(denied_bulk.as_str()),
        Some(&bulk_cookie),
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
        "name",
        "slug",
        "manufacturer_id",
        "napalm_driver",
        "description",
    ] {
        assert!(
            referenced_created.get(key).is_some(),
            "bulk DTO keeps the PlatformResponse field {key}"
        );
    }
    assert_eq!(
        referenced_created["manufacturer_id"],
        json!(manufacturer_attached.to_string())
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_platform WHERE slug = ANY($1)")
            .bind(vec![unreferenced.clone(), referenced.clone()])
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 2, "allowed bulk persists both rows");

    // Mutation-only delete of the unreferenced created row.
    let deletable: Uuid = sqlx::query_scalar("SELECT id FROM dcim_platform WHERE slug = $1")
        .bind(&unreferenced)
        .fetch_one(&pool)
        .await?;
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{PLATFORMS}/{deletable}"),
        None,
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "allowed delete status");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_platform WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "allowed delete removes the row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
