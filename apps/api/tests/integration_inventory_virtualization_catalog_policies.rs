//! PIP-368: cluster-type reads are filtered by the caller's typed Inventory row
//! predicate before the page, its total and search, and cluster-type writes are
//! decided on the candidate or stored row by the canonical authorizer.
//!
//! The route mount is `/api/v1/inventory/cluster_types` (underscore). Typed
//! `object_type` fixtures are seeded directly and labelled: catalogue scoping is
//! coarse in the current matrix, so this shape is not publicly authorable.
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

const CLUSTER_TYPES: &str = "/api/v1/inventory/cluster_types";
const TYPE_TOKEN: &str = "virtualization.clustertype";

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

/// A typed cluster-type policy seeded directly. Catalogue scoping is coarse, so
/// the public writer rejects `object_type`-discriminated cluster-type policies;
/// the fixture is labelled for that reason and the cache is bumped.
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

async fn create_type(app: &Router, admin: &str, name: &str) -> TestResult<Uuid> {
    let payload = json!({"name": name, "slug": name}).to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        CLUSTER_TYPES,
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("cluster type create answered {status}").into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Uuid::parse_str(
        value["id"].as_str().ok_or("cluster type id")?,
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

/// A resource-scoped read deny hides one cluster type from the page, its total,
/// search and the detail read, and an empty page past the visible end reports
/// the same filtered total.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cluster_type_read_deny_scopes_page_count_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_catalog_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let allowed = create_type(
        &harness.app,
        &harness.cookie,
        &format!("type-visible-{}", unique_suffix()),
    )
    .await?;
    let hidden = create_type(
        &harness.app,
        &harness.cookie,
        &format!("type-hidden-{}", unique_suffix()),
    )
    .await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-type-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 type read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_deny(user, "pip368 type row deny", hidden),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // The migrated database ships factory-default cluster types, so the visible
    // total is the stored row count minus this test's denied row.
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM virtualization_clustertype")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{CLUSTER_TYPES}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored cluster type except the denied row is visible"
    );
    assert!(item_ids(&page).contains(&allowed.to_string()));
    assert!(!item_ids(&page).contains(&hidden.to_string()));

    let searched = get_json(
        &harness.app,
        &cookie,
        &format!("{CLUSTER_TYPES}?search=type-hidden&limit=100"),
    )
    .await?;
    assert_eq!(total(&searched), 0, "hidden type must not match search");

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{CLUSTER_TYPES}?limit=1&offset=50"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{CLUSTER_TYPES}/{hidden}")).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{CLUSTER_TYPES}/{allowed}")).await?,
        StatusCode::OK
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is conditional on the candidate row: an `object_type`-scoped CREATE
/// fixture with no collection-wide Create grant is enough, and the bulk endpoint
/// reports a malformed item as a VALIDATION error, not as a policy denial.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cluster_type_create_is_conditional_and_bulk_reports_validation() -> TestResult {
    let harness = isolated_app::harness("pip368_catalog_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (user, username) = seed_restricted_user(&pool, "pip368-type-create").await?;
    typed_type_policy(
        &pool,
        user,
        "pip368 type conditional create",
        "allow",
        "CREATE",
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let name = format!("type-conditional-{}", unique_suffix());
    let payload = json!({"name": name, "slug": name}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        CLUSTER_TYPES,
        Some(payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");

    // One well-formed item and one item whose required slug is empty: the JSON
    // shape is valid, so it reaches the per-item validation owner, which is
    // distinct from a policy denial.
    let valid = format!("type-bulk-{}", unique_suffix());
    let invalid = format!("type-bulk-invalid-{}", unique_suffix());
    let bulk = json!({"items": [
        {"name": valid, "slug": valid},
        {"name": invalid, "slug": ""},
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{CLUSTER_TYPES}/bulk"),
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
        sqlx::query_scalar("SELECT count(*) FROM virtualization_clustertype WHERE name = $1")
            .bind(&invalid)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "invalid item persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the stored/candidate row: a typed UPDATE deny
/// and a resource-scoped DELETE deny leave the row untouched, while an allowed
/// update returns the stored row with its catalogue tag and import metadata.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cluster_type_update_and_delete_authority_keeps_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_catalog_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let type_id = create_type(
        &harness.app,
        &harness.cookie,
        &format!("type-mutate-{}", unique_suffix()),
    )
    .await?;
    let tag = seed_tag(&pool, "pip368-type-tag").await?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    sqlx::query(
        "UPDATE virtualization_clustertype \
         SET tags = $2, custom_field_data = $3, external_id = $4, piping_synced_at = $5 \
         WHERE id = $1",
    )
    .bind(type_id)
    .bind(vec![tag.to_string()])
    .bind(json!({"type_note": "kept"}))
    .bind(777_i64)
    .bind(piping_synced_at)
    .execute(&pool)
    .await?;
    let original_slug: String =
        sqlx::query_scalar("SELECT slug FROM virtualization_clustertype WHERE id = $1")
            .bind(type_id)
            .fetch_one(&pool)
            .await?;

    // A real secret-backed custom field on the cluster-type content type, created
    // through the production definition/value services (the type has no public CF
    // scope, so the definition API cannot author it; this is product data, not a
    // policy or matrix change).
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'virtualization' \
         AND model = 'clustertype'",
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
    set.insert(field.clone(), json!("type-secret-value"));
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token("virtualization.clustertype", &set, Default::default())
        .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(type_id, outcome.secret_intents)
        .await?;
    let raw_custom_fields: Value = sqlx::query_scalar(
        "SELECT custom_field_data FROM virtualization_clustertype WHERE id = $1",
    )
    .bind(type_id)
    .fetch_one(&pool)
    .await?;

    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-type-denied").await?;
    typed_type_policy(
        &pool,
        denied_user,
        "pip368 type update deny",
        "deny",
        "UPDATE",
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": "pip368 type delete deny",
            "effect": "deny",
            "actions": ["DELETE"],
            "resource_types": ["inventory"],
            "resources": [format!("inventory:{type_id}")],
            "subjects": [format!("user:{denied_user}")],
            "enabled": true
        }),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;

    let update = json!({"name": "type-renamed-denied", "slug": "type-renamed-denied"}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{CLUSTER_TYPES}/{type_id}"),
        Some(update.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let stored_slug: String =
        sqlx::query_scalar("SELECT slug FROM virtualization_clustertype WHERE id = $1")
            .bind(type_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_slug, original_slug,
        "denied update must not change the row"
    );

    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{CLUSTER_TYPES}/{type_id}"),
        None,
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let still_there: i64 =
        sqlx::query_scalar("SELECT count(*) FROM virtualization_clustertype WHERE id = $1")
            .bind(type_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(still_there, 1, "denied delete must keep the row");

    // Allowed update: the response is the stored row and the catalogue tag plus
    // import-owned metadata survive because the payload does not edit them.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-type-allowed").await?;
    typed_type_policy(
        &pool,
        allowed_user,
        "pip368 type update allow",
        "allow",
        "UPDATE",
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let new_slug = format!("type-renamed-{}", unique_suffix());
    let allowed_update = json!({"name": "type-renamed-allowed", "slug": new_slug}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{CLUSTER_TYPES}/{type_id}"),
        Some(allowed_update.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    // The PUT above ran with UPDATE authority only: no standalone object Read was
    // required to mutate. Observation authority is granted afterwards so the
    // detail/list masked views can be inspected.
    assert_eq!(status, StatusCode::OK, "allowed update status");
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(allowed_user, "pip368 type observation read"),
    )
    .await?;
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["slug"], json!(new_slug));
    let (tags, custom_fields, external_id, stored_piping): (
        Vec<String>,
        Value,
        Option<i64>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT tags, custom_field_data, external_id, piping_synced_at \
         FROM virtualization_clustertype WHERE id = $1",
    )
    .bind(type_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(tags, vec![tag.to_string()], "catalogue tag preserved");
    assert_eq!(
        custom_fields["type_note"],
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
    let stored_raw: Value = sqlx::query_scalar(
        "SELECT custom_field_data FROM virtualization_clustertype WHERE id = $1",
    )
    .bind(type_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored_raw, raw_custom_fields,
        "masking must not rewrite the persisted custom-field column"
    );
    let detail = get_json(
        &harness.app,
        &allowed_cookie,
        &format!("{CLUSTER_TYPES}/{type_id}"),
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
        &format!("{CLUSTER_TYPES}?limit=100"),
    )
    .await?;
    let listed = page["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"] == json!(type_id.to_string()))
        })
        .cloned()
        .unwrap_or(Value::Null);
    assert_eq!(
        listed["custom_fields"][&field],
        json!("****"),
        "list page carries the batched canonical masked view"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

const CLUSTER_GROUPS: &str = "/api/v1/inventory/cluster_groups";
const GROUP_TOKEN: &str = "virtualization.clustergroup";

/// A typed cluster-group policy seeded directly: catalogue scoping is coarse, so
/// the shape is not publicly authorable. Labelled for that reason; matrix and
/// token scopes are unchanged.
async fn typed_group_policy(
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
    .bind(json!({"attributes": {"object_type": GROUP_TOKEN}}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await
}

async fn create_group(app: &Router, admin: &str, name: &str) -> TestResult<Uuid> {
    let payload = json!({"name": name, "slug": name}).to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        CLUSTER_GROUPS,
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("cluster group create answered {status}").into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Uuid::parse_str(
        value["id"].as_str().ok_or("cluster group id")?,
    )?)
}

/// A resource-scoped read deny hides one group from the page, total, search and
/// detail, and an empty page past the visible end reports the filtered total.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cluster_group_read_deny_scopes_page_count_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_catalog_group", 8).await?;
    let pool = harness.state.db_pool.clone();
    let allowed = create_group(
        &harness.app,
        &harness.cookie,
        &format!("group-visible-{}", unique_suffix()),
    )
    .await?;
    let hidden = create_group(
        &harness.app,
        &harness.cookie,
        &format!("group-hidden-{}", unique_suffix()),
    )
    .await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-group-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 group read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_deny(user, "pip368 group row deny", hidden),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM virtualization_clustergroup")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(
        &harness.app,
        &cookie,
        &format!("{CLUSTER_GROUPS}?limit=100"),
    )
    .await?;
    assert_eq!(total(&page), expected_visible);
    assert!(item_ids(&page).contains(&allowed.to_string()));
    assert!(!item_ids(&page).contains(&hidden.to_string()));

    let searched = get_json(
        &harness.app,
        &cookie,
        &format!("{CLUSTER_GROUPS}?search=group-hidden&limit=100"),
    )
    .await?;
    assert_eq!(total(&searched), 0);

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{CLUSTER_GROUPS}?limit=1&offset=50"),
    )
    .await?;
    assert_eq!(total(&empty_offset), expected_visible);
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{CLUSTER_GROUPS}/{hidden}")).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(
            &harness.app,
            &cookie,
            &format!("{CLUSTER_GROUPS}/{allowed}")
        )
        .await?,
        StatusCode::OK
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Conditional create under an `object_type`-scoped fixture with no coarse
/// Create; bulk reports an empty required string as item VALIDATION.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cluster_group_create_is_conditional_and_bulk_reports_validation() -> TestResult {
    let harness = isolated_app::harness("pip368_catalog_group", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (user, username) = seed_restricted_user(&pool, "pip368-group-create").await?;
    typed_group_policy(
        &pool,
        user,
        "pip368 group conditional create",
        "allow",
        "CREATE",
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let name = format!("group-conditional-{}", unique_suffix());
    let payload = json!({"name": name, "slug": name}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        CLUSTER_GROUPS,
        Some(payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");

    let valid = format!("group-bulk-{}", unique_suffix());
    let invalid = format!("group-bulk-invalid-{}", unique_suffix());
    let bulk = json!({"items": [
        {"name": valid, "slug": valid},
        {"name": invalid, "slug": ""},
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{CLUSTER_GROUPS}/bulk"),
        Some(bulk.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["created"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["errors"].as_array().map(Vec::len), Some(1));
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM virtualization_clustergroup WHERE name = $1")
            .bind(&invalid)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "invalid item persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Group update/delete are decided on the stored/candidate row; an allowed
/// update keeps catalogue tag and import metadata and returns the canonical
/// masked view of a real secret-backed field.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cluster_group_update_and_delete_authority_keeps_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_catalog_group", 8).await?;
    let pool = harness.state.db_pool.clone();
    let group_id = create_group(
        &harness.app,
        &harness.cookie,
        &format!("group-mutate-{}", unique_suffix()),
    )
    .await?;
    let tag = seed_tag(&pool, "pip368-group-tag").await?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    sqlx::query(
        "UPDATE virtualization_clustergroup \
         SET tags = $2, custom_field_data = $3, external_id = $4, piping_synced_at = $5 \
         WHERE id = $1",
    )
    .bind(group_id)
    .bind(vec![tag.to_string()])
    .bind(json!({"group_note": "kept"}))
    .bind(888_i64)
    .bind(piping_synced_at)
    .execute(&pool)
    .await?;
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'virtualization' \
         AND model = 'clustergroup'",
    )
    .fetch_one(&pool)
    .await?;
    let field = format!("group_secret_{}", unique_suffix());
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
    set.insert(field.clone(), json!("group-secret-value"));
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token("virtualization.clustergroup", &set, Default::default())
        .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(group_id, outcome.secret_intents)
        .await?;
    let raw_custom_fields: Value = sqlx::query_scalar(
        "SELECT custom_field_data FROM virtualization_clustergroup WHERE id = $1",
    )
    .bind(group_id)
    .fetch_one(&pool)
    .await?;
    let original_slug: String =
        sqlx::query_scalar("SELECT slug FROM virtualization_clustergroup WHERE id = $1")
            .bind(group_id)
            .fetch_one(&pool)
            .await?;

    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-group-denied").await?;
    typed_group_policy(
        &pool,
        denied_user,
        "pip368 group update deny",
        "deny",
        "UPDATE",
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": "pip368 group delete deny",
            "effect": "deny",
            "actions": ["DELETE"],
            "resource_types": ["inventory"],
            "resources": [format!("inventory:{group_id}")],
            "subjects": [format!("user:{denied_user}")],
            "enabled": true
        }),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;

    let update =
        json!({"name": "group-renamed-denied", "slug": "group-renamed-denied"}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{CLUSTER_GROUPS}/{group_id}"),
        Some(update.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let stored_slug: String =
        sqlx::query_scalar("SELECT slug FROM virtualization_clustergroup WHERE id = $1")
            .bind(group_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_slug, original_slug,
        "denied update must not change the row"
    );
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{CLUSTER_GROUPS}/{group_id}"),
        None,
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let still_there: i64 =
        sqlx::query_scalar("SELECT count(*) FROM virtualization_clustergroup WHERE id = $1")
            .bind(group_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(still_there, 1, "denied delete must keep the row");

    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-group-allowed").await?;
    typed_group_policy(
        &pool,
        allowed_user,
        "pip368 group update allow",
        "allow",
        "UPDATE",
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let new_slug = format!("group-renamed-{}", unique_suffix());
    let allowed_update = json!({"name": "group-renamed-allowed", "slug": new_slug}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{CLUSTER_GROUPS}/{group_id}"),
        Some(allowed_update.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "allowed update status");
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(allowed_user, "pip368 group observation read"),
    )
    .await?;
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["slug"], json!(new_slug));
    assert_eq!(
        body["custom_fields"][&field],
        json!("****"),
        "mutation response carries the canonical masked view"
    );
    let (tags, custom_fields, external_id, stored_piping): (
        Vec<String>,
        Value,
        Option<i64>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT tags, custom_field_data, external_id, piping_synced_at \
         FROM virtualization_clustergroup WHERE id = $1",
    )
    .bind(group_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(tags, vec![tag.to_string()], "catalogue tag preserved");
    assert_eq!(
        custom_fields, raw_custom_fields,
        "masking must not rewrite the column"
    );
    assert_eq!(external_id, Some(888), "external metadata preserved");
    assert_eq!(
        stored_piping,
        Some(piping_synced_at),
        "piping watermark preserved"
    );
    let detail = get_json(
        &harness.app,
        &allowed_cookie,
        &format!("{CLUSTER_GROUPS}/{group_id}"),
    )
    .await?;
    assert_eq!(detail["custom_fields"][&field], json!("****"));
    let page = get_json(
        &harness.app,
        &allowed_cookie,
        &format!("{CLUSTER_GROUPS}?limit=100"),
    )
    .await?;
    let listed = page["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"] == json!(group_id.to_string()))
        })
        .cloned()
        .unwrap_or(Value::Null);
    assert_eq!(listed["custom_fields"][&field], json!("****"));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A typed READ deny constrained to the group class hides every group while a
/// deny naming the TYPE class leaves groups untouched. Both fixtures are seeded
/// directly (catalogue scoping is coarse, so these shapes are not publicly
/// authorable) and evaluated by the real engine.
async fn typed_read_deny(pool: &sqlx::PgPool, user: Uuid, name: &str, token: &str) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) \
         VALUES ($1, $2, 'deny', '[\"READ\"]'::jsonb, '[\"INVENTORY\"]'::jsonb, $3, $4, \
                 '[]'::jsonb, true)",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(json!({"attributes": {"object_type": token}}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cluster_group_read_typed_deny_scopes_and_type_class_deny_is_inert() -> TestResult {
    let harness = isolated_app::harness("pip368_catalog_group", 8).await?;
    let pool = harness.state.db_pool.clone();
    let first = create_group(
        &harness.app,
        &harness.cookie,
        &format!("group-typed-a-{}", unique_suffix()),
    )
    .await?;
    let second = create_group(
        &harness.app,
        &harness.cookie,
        &format!("group-typed-b-{}", unique_suffix()),
    )
    .await?;

    // Group-class deny: a broad read allow is narrowed to no group at all.
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-group-typed").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(denied_user, "pip368 group typed read"),
    )
    .await?;
    typed_read_deny(
        &pool,
        denied_user,
        "pip368 group class read deny",
        GROUP_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;

    let page = get_json(
        &harness.app,
        &denied_cookie,
        &format!("{CLUSTER_GROUPS}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&page),
        0,
        "a group-class read deny empties the group collection"
    );
    assert!(item_ids(&page).is_empty());
    let searched = get_json(
        &harness.app,
        &denied_cookie,
        &format!("{CLUSTER_GROUPS}?search=group-typed&limit=100"),
    )
    .await?;
    assert_eq!(total(&searched), 0, "denied groups never match search");
    let empty_offset = get_json(
        &harness.app,
        &denied_cookie,
        &format!("{CLUSTER_GROUPS}?limit=1&offset=50"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        0,
        "empty page keeps the filtered total"
    );
    assert_eq!(
        get_status(
            &harness.app,
            &denied_cookie,
            &format!("{CLUSTER_GROUPS}/{first}")
        )
        .await?,
        StatusCode::NOT_FOUND,
        "a denied group reads as missing"
    );

    // Type-class deny must be inert for groups.
    let (control_user, control_username) =
        seed_restricted_user(&pool, "pip368-group-typeclass").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(control_user, "pip368 group control read"),
    )
    .await?;
    typed_read_deny(
        &pool,
        control_user,
        "pip368 type class read deny",
        TYPE_TOKEN,
    )
    .await?;
    let control_cookie = login(&harness.app, &control_username).await?;

    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM virtualization_clustergroup")
        .fetch_one(&pool)
        .await?;
    let control_page = get_json(
        &harness.app,
        &control_cookie,
        &format!("{CLUSTER_GROUPS}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&control_page),
        db_total as u64,
        "a type-class deny must not narrow the group collection"
    );
    assert!(item_ids(&control_page).contains(&first.to_string()));
    assert!(item_ids(&control_page).contains(&second.to_string()));
    assert_eq!(
        get_status(
            &harness.app,
            &control_cookie,
            &format!("{CLUSTER_GROUPS}/{first}")
        )
        .await?,
        StatusCode::OK,
        "a type-class deny leaves the group detail readable"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
