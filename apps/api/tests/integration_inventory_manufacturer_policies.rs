//! PIP-368: manufacturer reads are filtered by the caller's typed Inventory row
//! predicate before the page, its total, search and an empty page, and its
//! writes are decided on the candidate or stored row by the canonical
//! authorizer without a coarse Inventory preflight.
//!
//! The route mount is `/api/v1/inventory/manufacturers`. Typed
//! `object_type` fixtures are seeded directly and labelled: manufacturer scoping
//! is coarse in the current matrix, so this shape is not publicly authorable.
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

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
use serde_json::{Map, Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const MANUFACTURERS: &str = "/api/v1/inventory/manufacturers";
const MANUFACTURER_TOKEN: &str = "dcim.manufacturer";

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

/// A typed manufacturer policy seeded directly. Manufacturer scoping is coarse,
/// so the public writer rejects `object_type`-discriminated manufacturer
/// policies; the fixture is labelled for that reason and the cache is bumped.
async fn typed_manufacturer_policy(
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
    .bind(json!({"attributes": {"object_type": MANUFACTURER_TOKEN}}))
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

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

/// A resource-scoped read deny hides one manufacturer from the page, its total,
/// search and the detail read, and an empty page past the visible end reports
/// the same filtered total.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn manufacturer_read_deny_scopes_page_count_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_manufacturer", 8).await?;
    let pool = harness.state.db_pool.clone();
    let allowed = create_manufacturer(
        &harness.app,
        &harness.cookie,
        &format!("manufacturer-visible-{}", unique_suffix()),
    )
    .await?;
    let hidden = create_manufacturer(
        &harness.app,
        &harness.cookie,
        &format!("manufacturer-hidden-{}", unique_suffix()),
    )
    .await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-manufacturer-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 manufacturer read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_deny(user, "pip368 manufacturer row deny", hidden),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // The migrated database ships a factory-default manufacturer, so the
    // visible total is the stored row count minus this test's denied row.
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_manufacturer")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{MANUFACTURERS}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored manufacturer except the denied row is visible"
    );
    assert!(item_ids(&page).contains(&allowed.to_string()));
    assert!(!item_ids(&page).contains(&hidden.to_string()));

    let searched = get_json(
        &harness.app,
        &cookie,
        &format!("{MANUFACTURERS}?search=manufacturer-hidden&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&searched),
        0,
        "hidden manufacturer must not match search"
    );

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{MANUFACTURERS}?limit=1&offset=50"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{MANUFACTURERS}/{hidden}")).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{MANUFACTURERS}/{allowed}")).await?,
        StatusCode::OK
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is conditional on the candidate row: an `object_type`-scoped CREATE
/// fixture with no collection-wide Create grant is enough, while a caller
/// without Create is refused and bulk reports a malformed item as a VALIDATION
/// error with no row, not as a created row.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn manufacturer_create_is_conditional_and_bulk_reports_validation() -> TestResult {
    let harness = isolated_app::harness("pip368_manufacturer", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (user, username) = seed_restricted_user(&pool, "pip368-manufacturer-create").await?;
    typed_manufacturer_policy(
        &pool,
        user,
        "pip368 manufacturer conditional create",
        "allow",
        "CREATE",
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let name = format!("manufacturer-conditional-{}", unique_suffix());
    let payload = json!({"name": name, "slug": name}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        MANUFACTURERS,
        Some(payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");
    let created: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        created["name"],
        json!(name),
        "create returns the stored row"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_manufacturer WHERE name = $1")
            .bind(&name)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 1, "conditional create persists the row");

    // One well-formed item and one item whose required slug is empty: the JSON
    // shape is valid, so it reaches the per-item validation owner, which is
    // distinct from a policy denial.
    let valid = format!("manufacturer-bulk-{}", unique_suffix());
    let invalid = format!("manufacturer-bulk-invalid-{}", unique_suffix());
    let bulk = json!({"items": [
        {"name": valid, "slug": valid},
        {"name": invalid, "slug": ""},
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{MANUFACTURERS}/bulk"),
        Some(bulk.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(1),
        "one created item"
    );
    assert_eq!(
        body["errors"].as_array().map(Vec::len),
        Some(1),
        "one validation error"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_manufacturer WHERE name = $1")
            .bind(&invalid)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "invalid item persists nothing");

    // Policy denial is a different outcome: a caller without Create creates
    // nothing at all, even for a well-formed item.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-manufacturer-bulk-denied").await?;
    typed_manufacturer_policy(
        &pool,
        denied_user,
        "pip368 manufacturer bulk update only",
        "allow",
        "UPDATE",
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let denied_name = format!("manufacturer-bulk-denied-{}", unique_suffix());
    let denied_bulk = json!({"items": [{"name": denied_name, "slug": denied_name}]}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{MANUFACTURERS}/bulk"),
        Some(denied_bulk.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk policy denial status");
    let denied_body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        denied_body["created"].as_array().map(Vec::len),
        Some(0),
        "a policy denial creates nothing"
    );
    assert_eq!(
        denied_body["errors"].as_array().map(Vec::len),
        Some(1),
        "a policy denial is reported per item"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_manufacturer WHERE name = $1")
            .bind(&denied_name)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "policy denial persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the stored/candidate row: a typed UPDATE
/// deny and a resource-scoped DELETE deny leave the row untouched, while a
/// mutation-only update returns the stored row with its tag, import metadata and
/// masked secret custom fields intact.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn manufacturer_update_and_delete_authority_keeps_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_manufacturer", 8).await?;
    let pool = harness.state.db_pool.clone();
    let manufacturer_id = create_manufacturer(
        &harness.app,
        &harness.cookie,
        &format!("manufacturer-mutate-{}", unique_suffix()),
    )
    .await?;
    let deletable_id = create_manufacturer(
        &harness.app,
        &harness.cookie,
        &format!("manufacturer-deletable-{}", unique_suffix()),
    )
    .await?;
    let tag = seed_tag(&pool, "pip368-manufacturer-tag").await?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    sqlx::query(
        "UPDATE dcim_manufacturer \
         SET tags = $2, custom_field_data = $3, external_id = $4, piping_synced_at = $5 \
         WHERE id = $1",
    )
    .bind(manufacturer_id)
    .bind(vec![tag.to_string()])
    .bind(json!({"manufacturer_note": "kept"}))
    .bind(777_i64)
    .bind(piping_synced_at)
    .execute(&pool)
    .await?;
    let original_slug: String =
        sqlx::query_scalar("SELECT slug FROM dcim_manufacturer WHERE id = $1")
            .bind(manufacturer_id)
            .fetch_one(&pool)
            .await?;

    // A real secret-backed custom field on the manufacturer content type,
    // created through the production definition/value services. The type has no
    // public CF scope, so the definition API cannot author it; this is product
    // data, not a policy or matrix change.
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' \
         AND model = 'manufacturer'",
    )
    .fetch_one(&pool)
    .await?;
    let field = format!("manufacturer_secret_{}", unique_suffix());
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
    set.insert(field.clone(), json!("manufacturer-secret-value"));
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token(MANUFACTURER_TOKEN, &set, Default::default())
        .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(manufacturer_id, outcome.secret_intents)
        .await?;
    let raw_custom_fields: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_manufacturer WHERE id = $1")
            .bind(manufacturer_id)
            .fetch_one(&pool)
            .await?;

    // The denied caller holds a broad Inventory UPDATE/DELETE allow, so the
    // refusal below is the object-scoped deny, not a missing grant.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-manufacturer-denied").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            "pip368 manufacturer denied broad",
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    typed_manufacturer_policy(
        &pool,
        denied_user,
        "pip368 manufacturer update deny",
        "deny",
        "UPDATE",
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": "pip368 manufacturer delete deny",
            "effect": "deny",
            "actions": ["DELETE"],
            "resource_types": ["inventory"],
            "resources": [format!("inventory:{manufacturer_id}")],
            "subjects": [format!("user:{denied_user}")],
            "enabled": true
        }),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;

    let update =
        json!({"name": "manufacturer-renamed-denied", "slug": "manufacturer-renamed-denied"})
            .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{MANUFACTURERS}/{manufacturer_id}"),
        Some(update.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let stored_slug: String =
        sqlx::query_scalar("SELECT slug FROM dcim_manufacturer WHERE id = $1")
            .bind(manufacturer_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_slug, original_slug,
        "denied update must not change the row"
    );

    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{MANUFACTURERS}/{manufacturer_id}"),
        None,
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let still_there: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_manufacturer WHERE id = $1")
            .bind(manufacturer_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(still_there, 1, "denied delete must keep the row");

    // Allowed mutation-only update: no standalone object Read is required to
    // mutate, and the response is the stored row.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-manufacturer-allowed").await?;
    typed_manufacturer_policy(
        &pool,
        allowed_user,
        "pip368 manufacturer update allow",
        "allow",
        "UPDATE",
    )
    .await?;
    typed_manufacturer_policy(
        &pool,
        allowed_user,
        "pip368 manufacturer delete allow",
        "allow",
        "DELETE",
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let new_slug = format!("manufacturer-renamed-{}", unique_suffix());
    let allowed_update =
        json!({"name": "manufacturer-renamed-allowed", "slug": new_slug}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{MANUFACTURERS}/{manufacturer_id}"),
        Some(allowed_update.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "allowed update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["slug"], json!(new_slug));
    let (tags, custom_fields, external_id, stored_piping): (
        Vec<String>,
        Value,
        Option<i64>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT tags, custom_field_data, external_id, piping_synced_at \
         FROM dcim_manufacturer WHERE id = $1",
    )
    .bind(manufacturer_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(tags, vec![tag.to_string()], "tag UUID preserved");
    assert_eq!(
        custom_fields["manufacturer_note"],
        json!("kept"),
        "custom fields preserved"
    );
    assert_eq!(external_id, Some(777), "external metadata preserved");
    assert_eq!(
        stored_piping,
        Some(piping_synced_at),
        "piping watermark preserved"
    );
    assert_eq!(
        body["custom_fields"][&field],
        json!("****"),
        "mutation response carries the canonical masked custom-field view"
    );
    let stored_raw: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_manufacturer WHERE id = $1")
            .bind(manufacturer_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_raw, raw_custom_fields,
        "masking must not rewrite the persisted custom-field column"
    );

    // Observation authority is granted after the mutation-only PUT so the
    // masked detail and list views can be inspected.
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(allowed_user, "pip368 manufacturer observation read"),
    )
    .await?;
    let detail = get_json(
        &harness.app,
        &allowed_cookie,
        &format!("{MANUFACTURERS}/{manufacturer_id}"),
    )
    .await?;
    assert_eq!(
        detail["custom_fields"][&field],
        json!("****"),
        "detail carries the canonical masked custom-field view"
    );
    let page = get_json(
        &harness.app,
        &allowed_cookie,
        &format!("{MANUFACTURERS}?limit=100"),
    )
    .await?;
    let listed = page["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"] == json!(manufacturer_id.to_string()))
        })
        .cloned()
        .unwrap_or(Value::Null);
    assert_eq!(
        listed["custom_fields"][&field],
        json!("****"),
        "list page carries the batched canonical masked view"
    );

    // Mutation-only delete of an unreferenced row.
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{MANUFACTURERS}/{deletable_id}"),
        None,
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "allowed delete status");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_manufacturer WHERE id = $1")
        .bind(deletable_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "allowed delete removes the row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
