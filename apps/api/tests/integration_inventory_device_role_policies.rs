//! PIP-368: device-role reads are filtered by the caller's typed Inventory row
//! predicate, and create/update/delete are decided on the stored preimage and
//! the effective row by the canonical authorizer inside the write transaction —
//! no coarse Inventory preflight on either path.
//!
//! The route mount is `/api/v1/inventory/device_roles`. Typed `object_type`
//! fixtures are seeded directly and labelled: device-role scoping is coarse in
//! the current policy matrix, so this shape is not publicly authorable and the
//! matrix is unchanged. Every case is `#[ignore]` and needs the isolated
//! PostgreSQL/Redis fixture.
//!
//! `dcim_devicerole.config_template_id` has no owning entity in this product:
//! `0001_init.sql` declares the bare column with no `REFERENCES` and no
//! config-template table/service exists. The fixture therefore proves column
//! conservation of a stored value, not a valid cross-entity reference.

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
use piping_inventory_domain::inventory::domain::DeviceRole;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::repository::DeviceRoleChanges;
use piping_inventory_domain::secrets::application::INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE;
use serde_json::{Map, Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const DEVICE_ROLES: &str = "/api/v1/inventory/device_roles";
const DEVICE_ROLE_TOKEN: &str = "dcim.devicerole";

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

/// A typed policy seeded directly. Device-role scoping is coarse, so the public
/// writer rejects `object_type`-discriminated policies for it; the fixture is
/// labelled for that reason and the cache is bumped.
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

/// A real Tag row; the stored UUID is what a device role's `tags` column keeps.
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

async fn create_role(app: &Router, admin: &str, name: &str) -> TestResult<Uuid> {
    let payload = json!({"name": name, "slug": name}).to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        DEVICE_ROLES,
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("device role create answered {status}").into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Uuid::parse_str(value["id"].as_str().ok_or("role id")?)?)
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

/// A resource-scoped deny hides that row from the page, total, search, empty
/// page and detail; a typed READ allow admits the whole class, a typed READ
/// allow for another class admits no device role, and no applicable grant is
/// refused.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_role_read_scope_filters_page_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_device_role", 8).await?;
    let pool = harness.state.db_pool.clone();
    let visible = create_role(
        &harness.app,
        &harness.cookie,
        &format!("role-visible-{}", unique_suffix()),
    )
    .await?;
    let denied = create_role(
        &harness.app,
        &harness.cookie,
        &format!("role-denied-{}", unique_suffix()),
    )
    .await?;
    let denied_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_devicerole WHERE id = $1")
        .bind(denied)
        .fetch_one(&pool)
        .await?;

    let (resource_user, resource_username) =
        seed_restricted_user(&pool, "pip368-device-role-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(resource_user, "pip368 device role read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(resource_user, "pip368 device role row deny", "READ", denied),
    )
    .await?;
    let cookie = login(&harness.app, &resource_username).await?;

    // The migrated database ships factory-default roles, so the visible total is
    // the stored row count minus this test's denied row.
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_devicerole")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{DEVICE_ROLES}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored role except the denied row is visible"
    );
    assert!(item_ids(&page).contains(&visible.to_string()));
    assert!(!item_ids(&page).contains(&denied.to_string()));

    let searched = get_json(
        &harness.app,
        &cookie,
        &format!("{DEVICE_ROLES}?search={denied_slug}&limit=100"),
    )
    .await?;
    assert_eq!(total(&searched), 0, "denied role must not match search");

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{DEVICE_ROLES}?limit=1&offset=100"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{DEVICE_ROLES}/{denied}")).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{DEVICE_ROLES}/{visible}")).await?,
        StatusCode::OK
    );

    // Class scope: a typed READ allow for this object_type, with no coarse
    // Inventory read, admits every device role.
    let (class_user, class_username) =
        seed_restricted_user(&pool, "pip368-device-role-class").await?;
    typed_policy(
        &pool,
        class_user,
        "pip368 device role class read",
        "allow",
        "READ",
        DEVICE_ROLE_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = get_json(
        &harness.app,
        &class_cookie,
        &format!("{DEVICE_ROLES}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );

    // Class mismatch: a typed READ allow for another class admits no row here.
    let (other_user, other_username) =
        seed_restricted_user(&pool, "pip368-device-role-other").await?;
    typed_policy(
        &pool,
        other_user,
        "pip368 device role other class read",
        "allow",
        "READ",
        "dcim.site",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = get_json(
        &harness.app,
        &other_cookie,
        &format!("{DEVICE_ROLES}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no device role"
    );
    assert!(item_ids(&other_page).is_empty());

    // No applicable grant at all is refused, not rendered as an empty page.
    let (none_user, none_username) = seed_restricted_user(&pool, "pip368-device-role-none").await?;
    let _ = none_user;
    let none_cookie = login(&harness.app, &none_username).await?;
    assert_eq!(
        get_status(&harness.app, &none_cookie, DEVICE_ROLES).await?,
        StatusCode::FORBIDDEN
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is decided on the candidate row: an object-scoped CREATE allowance is
/// enough without a coarse collection Create, while an object-scoped CREATE deny
/// refuses the write and persists nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_role_create_is_conditional_on_typed_create() -> TestResult {
    let harness = isolated_app::harness("pip368_device_role", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (user, username) = seed_restricted_user(&pool, "pip368-device-role-create").await?;
    typed_policy(
        &pool,
        user,
        "pip368 device role conditional create",
        "allow",
        "CREATE",
        DEVICE_ROLE_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let name = format!("role-conditional-{}", unique_suffix());
    let payload = json!({"name": name, "slug": name, "color": "112233"}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        DEVICE_ROLES,
        Some(payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");
    let created: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(created["name"], json!(name));
    assert_eq!(created["color"], json!("112233"));
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_devicerole WHERE slug = $1")
        .bind(&name)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 1, "conditional create persists the row");

    // The same caller with an object-scoped CREATE deny is refused even though a
    // coarse collection Create was separately granted.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-device-role-create-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(denied_user, "pip368 device role coarse create", &["CREATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 device role create deny",
        "deny",
        "CREATE",
        DEVICE_ROLE_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused = format!("role-create-denied-{}", unique_suffix());
    let refused_payload = json!({"name": refused, "slug": refused}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        DEVICE_ROLES,
        Some(refused_payload.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed create deny status");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_devicerole WHERE slug = $1")
        .bind(&refused)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused create persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the stored/candidate row: typed UPDATE and
/// resource-scoped DELETE denies leave the row untouched, while a mutation-only
/// update (no standalone READ) returns the stored row with its tag UUID, stored
/// config-template value, import metadata and masked secret custom field intact.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_role_update_and_delete_authority_keeps_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_device_role", 8).await?;
    let pool = harness.state.db_pool.clone();
    let role_id = create_role(
        &harness.app,
        &harness.cookie,
        &format!("role-mutate-{}", unique_suffix()),
    )
    .await?;
    let deletable = create_role(
        &harness.app,
        &harness.cookie,
        &format!("role-deletable-{}", unique_suffix()),
    )
    .await?;
    let tag = seed_tag(&pool, "pip368-device-role-tag").await?;
    // No config-template entity exists in this product: the column has no
    // reference target, so this value proves column conservation only.
    let config_template_id = Uuid::now_v7();
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    sqlx::query(
        "UPDATE dcim_devicerole \
         SET tags = $2, config_template_id = $3, custom_field_data = $4, external_id = $5, \
             piping_synced_at = $6 \
         WHERE id = $1",
    )
    .bind(role_id)
    .bind(vec![tag.to_string()])
    .bind(config_template_id)
    .bind(json!({"device_role_note": "kept"}))
    .bind(4242_i64)
    .bind(piping_synced_at)
    .execute(&pool)
    .await?;
    let original_slug: String =
        sqlx::query_scalar("SELECT slug FROM dcim_devicerole WHERE id = $1")
            .bind(role_id)
            .fetch_one(&pool)
            .await?;

    // A real secret-backed custom field on the device-role content type, created
    // through the production definition/value services and written as a value
    // the REST payload does not carry.
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'devicerole'",
    )
    .fetch_one(&pool)
    .await?;
    let field = format!("device_role_secret_{}", unique_suffix());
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
    set.insert(field.clone(), json!("device-role-secret-value"));
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token(DEVICE_ROLE_TOKEN, &set, Default::default())
        .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(role_id, outcome.secret_intents)
        .await?;
    let raw_custom_fields: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_devicerole WHERE id = $1")
            .bind(role_id)
            .fetch_one(&pool)
            .await?;

    // The denied caller holds a broad Inventory UPDATE/DELETE allow; every
    // refusal below is the object-scoped deny.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-device-role-denied").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            "pip368 device role denied broad",
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 device role update deny",
        "deny",
        "UPDATE",
        DEVICE_ROLE_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(
            denied_user,
            "pip368 device role delete deny",
            "DELETE",
            deletable,
        ),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;

    let update = json!({"name": "role-renamed-denied", "slug": "role-renamed-denied"}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{DEVICE_ROLES}/{role_id}"),
        Some(update.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let stored_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_devicerole WHERE id = $1")
        .bind(role_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        stored_slug, original_slug,
        "a denied update must not change the row"
    );

    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{DEVICE_ROLES}/{deletable}"),
        None,
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let still_there: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_devicerole WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(still_there, 1, "a denied delete must keep the row");

    // Mutation-only authority: typed UPDATE and DELETE allows, no standalone
    // READ grant for the caller.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-device-role-allowed").await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 device role update allow",
        "allow",
        "UPDATE",
        DEVICE_ROLE_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 device role delete allow",
        "allow",
        "DELETE",
        DEVICE_ROLE_TOKEN,
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let new_slug = format!("role-renamed-{}", unique_suffix());
    let allowed = json!({"name": "role-renamed", "slug": new_slug}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{DEVICE_ROLES}/{role_id}"),
        Some(allowed.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["slug"], json!(new_slug));
    assert_eq!(
        body["tags"],
        json!([tag.to_string()]),
        "the stored response carries the preserved real tag UUID"
    );
    assert_eq!(
        body["config_template_id"],
        json!(config_template_id.to_string()),
        "the stored response carries the preserved config-template value"
    );
    assert_eq!(
        body["custom_fields"][&field],
        json!("****"),
        "the response carries the canonical masked custom-field view"
    );

    let (tags, stored_config_template, custom_fields, external_id, stored_piping): (
        Vec<String>,
        Option<Uuid>,
        Value,
        Option<i64>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT tags, config_template_id, custom_field_data, external_id, piping_synced_at \
         FROM dcim_devicerole WHERE id = $1",
    )
    .bind(role_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(tags, vec![tag.to_string()], "tag UUID preserved");
    assert_eq!(
        stored_config_template,
        Some(config_template_id),
        "config-template value preserved"
    );
    assert_eq!(
        custom_fields["device_role_note"],
        json!("kept"),
        "custom fields absent from the payload are preserved"
    );
    assert_eq!(external_id, Some(4242), "external metadata preserved");
    assert_eq!(
        stored_piping,
        Some(piping_synced_at),
        "piping watermark preserved"
    );
    assert_eq!(
        custom_fields, raw_custom_fields,
        "masking must not rewrite the persisted custom-field column"
    );

    // An omitted slug keeps the stored slug instead of being regenerated.
    let omitted = json!({"name": "role-renamed-again"}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{DEVICE_ROLES}/{role_id}"),
        Some(omitted.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "omitted slug update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["slug"], json!(new_slug), "omitted slug is unchanged");

    // Observation authority is granted after the mutation-only PUT so the masked
    // detail and list views can be inspected.
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(allowed_user, "pip368 device role observation read"),
    )
    .await?;
    let detail = get_json(
        &harness.app,
        &allowed_cookie,
        &format!("{DEVICE_ROLES}/{role_id}"),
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
        &format!("{DEVICE_ROLES}?limit=100"),
    )
    .await?;
    assert_eq!(
        item(&page, role_id)["custom_fields"][&field],
        json!("****"),
        "list page carries the batched canonical masked view"
    );

    // Mutation-only delete.
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{DEVICE_ROLES}/{deletable}"),
        None,
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "allowed delete status");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_devicerole WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "allowed delete removes the row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Bulk keeps one canonical writer per item and reports the real per-item
/// outcome: a validation refusal is an item error beside a persisted sibling,
/// while a policy refusal is an item error carrying the authorization message
/// and persists nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_role_bulk_distinguishes_success_validation_and_policy() -> TestResult {
    let harness = isolated_app::harness("pip368_device_role", 8).await?;
    let pool = harness.state.db_pool.clone();

    let (user, username) = seed_restricted_user(&pool, "pip368-device-role-bulk").await?;
    typed_policy(
        &pool,
        user,
        "pip368 device role bulk create",
        "allow",
        "CREATE",
        DEVICE_ROLE_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let valid = format!("role-bulk-valid-{}", unique_suffix());
    let bulk = json!({"items": [
        {"name": valid, "slug": valid},
        {"name": "   ", "slug": format!("role-bulk-invalid-{}", unique_suffix())},
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{DEVICE_ROLES}/bulk"),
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
        json!("name is required"),
        "the validation outcome is the validation message"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_devicerole WHERE slug = $1")
        .bind(&valid)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 1, "the valid sibling is persisted");

    // The same shape without an object Create reports the authorization message
    // for every item and persists nothing.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-device-role-bulk-denied").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(denied_user, "pip368 device role bulk read only"),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused_a = format!("role-bulk-refused-a-{}", unique_suffix());
    let refused_b = format!("role-bulk-refused-b-{}", unique_suffix());
    let denied_bulk = json!({"items": [
        {"name": refused_a, "slug": refused_a},
        {"name": refused_b, "slug": refused_b},
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{DEVICE_ROLES}/bulk"),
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
        sqlx::query_scalar("SELECT count(*) FROM dcim_devicerole WHERE slug = ANY($1)")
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
async fn device_role_update_refuses_stale_custom_field_base() -> TestResult {
    let harness = isolated_app::harness("pip368_device_role", 8).await?;
    let pool = harness.state.db_pool.clone();
    let role = DeviceRole {
        id: Uuid::now_v7(),
        name: format!("role-stale-{}", unique_suffix()),
        slug: Some(format!("role-stale-{}", unique_suffix())),
        ..DeviceRole::default()
    };
    let mut authorizer = PermitAuthorizer;
    harness
        .state
        .repositories
        .device_roles
        .create_with_secret_intents(&role, Vec::new(), &mut authorizer)
        .await?;

    // The merge base the request validated against, taken before the writes a
    // concurrent request performs.
    let base = harness
        .state
        .services
        .inventory_admin
        .get_device_role(role.id, None)
        .await?
        .and_then(|stored| stored.custom_fields)
        .unwrap_or_else(|| json!({}));

    // Concurrent canonical writes: a plain custom-field value and a real secret
    // reference owned by the existing custom-field/secret services.
    sqlx::query("UPDATE dcim_devicerole SET custom_field_data = $2 WHERE id = $1")
        .bind(role.id)
        .bind(json!({"device_role_note": "concurrent"}))
        .execute(&pool)
        .await?;
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'devicerole'",
    )
    .fetch_one(&pool)
    .await?;
    let field = format!("device_role_stale_secret_{}", unique_suffix());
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
        .write_for_entity_token(DEVICE_ROLE_TOKEN, &set, Default::default())
        .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(role.id, outcome.secret_intents)
        .await?;
    let bindings_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding \
         WHERE consumer_type = $2 AND consumer_id = $1 AND field_key = $3",
    )
    .bind(role.id)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(bindings_before, 1, "the concurrent secret reference exists");

    // The stale merged payload: the base is the pre-concurrent empty map.
    let stale = DeviceRoleChanges {
        name: Some("role-stale-denied".into()),
        custom_fields: Some(base.clone()),
        custom_fields_base: Some(base),
        ..DeviceRoleChanges::default()
    };
    let result = harness
        .state
        .repositories
        .device_roles
        .update_with_secret_intents(role.id, &stale, Vec::new(), &mut authorizer)
        .await;
    assert!(
        matches!(&result, Err(AppError::Conflict(_))),
        "a stale custom-field base must conflict: {result:?}"
    );

    let stored: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_devicerole WHERE id = $1")
            .bind(role.id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored["device_role_note"],
        json!("concurrent"),
        "the concurrent custom-field value survives"
    );
    let stored_name: String = sqlx::query_scalar("SELECT name FROM dcim_devicerole WHERE id = $1")
        .bind(role.id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        stored_name, role.name,
        "a refused stale write changes nothing else"
    );
    let bindings_after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding \
         WHERE consumer_type = $2 AND consumer_id = $1 AND field_key = $3",
    )
    .bind(role.id)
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
        .get_device_role(role.id, None)
        .await?
        .and_then(|stored| stored.custom_fields)
        .unwrap_or_else(|| json!({}));
    let retry = DeviceRoleChanges {
        name: Some("role-stale-retried".into()),
        custom_fields: Some(fresh.clone()),
        custom_fields_base: Some(fresh),
        ..DeviceRoleChanges::default()
    };
    harness
        .state
        .repositories
        .device_roles
        .update_with_secret_intents(role.id, &retry, Vec::new(), &mut authorizer)
        .await?;
    let (stored_name, stored, bindings_after_retry): (String, Value, i64) = sqlx::query_as(
        "SELECT r.name, r.custom_field_data, \
                (SELECT count(*) FROM secret_usage_binding b \
                 WHERE b.consumer_type = $2 AND b.consumer_id = r.id AND b.field_key = $3) \
         FROM dcim_devicerole r WHERE r.id = $1",
    )
    .bind(role.id)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored_name, "role-stale-retried");
    assert_eq!(
        stored["device_role_note"],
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
