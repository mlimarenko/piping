//! PIP-368: rack-role reads are filtered by the caller's typed Inventory row
//! predicate, and create/update/delete/bulk are decided on the stored preimage
//! and the effective candidate by the canonical authorizer inside the write
//! transaction — no coarse Inventory preflight on any path.
//!
//! The route mount is `/api/v1/inventory/rack_roles`. Rack-role scoping is coarse
//! in the current policy matrix (`dcim.rackrole` declares no attribute keys), so
//! the typed fixtures below are seeded directly and labelled: this shape is not
//! publicly authorable and the matrix is unchanged.
//!
//! `dcim.rackrole` carries `owner_id`, `tags`, `external_id`,
//! `piping_synced_at` and `comments` outside the REST payload. The payload can
//! edit name/slug/color/description/custom_fields only, so those columns belong
//! to other owners and must survive every payload write.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use chrono::SubsecRound;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::access_control::domain::Action;
use piping_inventory_domain::custom_fields::domain::{
    CustomFieldType, FilterLogic, NewCustomFieldDefinition, UiEditable, UiVisible,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::application::InventoryMutationAuthorizer;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    NewRackRole, RackRoleRepository, UpdateRackRole,
};
use piping_inventory_domain::secrets::application::INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE;
use serde_json::{Map, Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const RACK_ROLES: &str = "/api/v1/inventory/rack_roles";
const RACK_ROLE_TOKEN: &str = "dcim.rackrole";

/// The stale-base regression drives the single canonical writer directly, so
/// this authorizer admits. It is not policy proof: the decisions it replaces are
/// covered by the router cases, and the case only measures data conservation.
struct PermitAuthorizer;

impl InventoryMutationAuthorizer for PermitAuthorizer {
    fn authorize<'a>(
        &'a mut self,
        _connection: &'a mut sqlx::PgConnection,
        _action: Action,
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

/// A typed policy seeded directly. Rack-role scoping is coarse, so the public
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

/// A real Tag row; the stored UUID is what a rack role's `tags` column keeps.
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

/// A real Owner row; `dcim_rackrole.owner_id` is a foreign key to it.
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

/// One real custom-field definition scoped to the rack-role content type,
/// created through the production definition service.
async fn create_rack_role_field(
    harness: &isolated_app::Harness,
    field: &str,
    is_secret: bool,
) -> TestResult {
    let pool = harness.state.db_pool.clone();
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'rackrole'",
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

async fn create_role(app: &Router, admin: &str, name: &str) -> TestResult<Uuid> {
    let payload = json!({"name": name, "slug": name}).to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        RACK_ROLES,
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("rack role create answered {status}").into());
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
/// allow for another class admits no rack role, and no applicable grant is
/// refused.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_role_read_scope_filters_page_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_role", 8).await?;
    let pool = harness.state.db_pool.clone();
    let visible = create_role(
        &harness.app,
        &harness.cookie,
        &format!("rack-role-visible-{}", unique_suffix()),
    )
    .await?;
    let denied = create_role(
        &harness.app,
        &harness.cookie,
        &format!("rack-role-denied-{}", unique_suffix()),
    )
    .await?;
    let denied_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_rackrole WHERE id = $1")
        .bind(denied)
        .fetch_one(&pool)
        .await?;

    let (resource_user, resource_username) =
        seed_restricted_user(&pool, "pip368-rack-role-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(resource_user, "pip368 rack role read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(resource_user, "pip368 rack role row deny", "READ", denied),
    )
    .await?;
    let cookie = login(&harness.app, &resource_username).await?;

    // The migrated database ships factory-default roles, so the visible total is
    // the stored row count minus this test's denied row.
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackrole")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{RACK_ROLES}?limit=100")).await?;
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
        &format!("{RACK_ROLES}?search={denied_slug}&limit=100"),
    )
    .await?;
    assert_eq!(total(&searched), 0, "denied role must not match search");

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{RACK_ROLES}?limit=1&offset=100"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{RACK_ROLES}/{denied}")).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{RACK_ROLES}/{visible}")).await?,
        StatusCode::OK
    );

    // Class scope: a typed READ allow for this object_type, with no coarse
    // Inventory read, admits every rack role.
    let (class_user, class_username) =
        seed_restricted_user(&pool, "pip368-rack-role-class").await?;
    typed_policy(
        &pool,
        class_user,
        "pip368 rack role class read",
        "allow",
        "READ",
        RACK_ROLE_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = get_json(
        &harness.app,
        &class_cookie,
        &format!("{RACK_ROLES}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );

    // Class mismatch: a typed READ allow for another class admits no row here.
    let (other_user, other_username) =
        seed_restricted_user(&pool, "pip368-rack-role-other").await?;
    typed_policy(
        &pool,
        other_user,
        "pip368 rack role other class read",
        "allow",
        "READ",
        "dcim.site",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = get_json(
        &harness.app,
        &other_cookie,
        &format!("{RACK_ROLES}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no rack role"
    );
    assert!(item_ids(&other_page).is_empty());

    // No applicable grant at all is refused, not rendered as an empty page.
    let (none_user, none_username) = seed_restricted_user(&pool, "pip368-rack-role-none").await?;
    let _ = none_user;
    let none_cookie = login(&harness.app, &none_username).await?;
    assert_eq!(
        get_status(&harness.app, &none_cookie, RACK_ROLES).await?,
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
async fn rack_role_create_is_conditional_on_typed_create() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_role", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (user, username) = seed_restricted_user(&pool, "pip368-rack-role-create").await?;
    typed_policy(
        &pool,
        user,
        "pip368 rack role conditional create",
        "allow",
        "CREATE",
        RACK_ROLE_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let name = format!("rack-role-conditional-{}", unique_suffix());
    let payload = json!({"name": name, "slug": name, "color": "112233"}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        RACK_ROLES,
        Some(payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");
    let created: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(created["name"], json!(name));
    assert_eq!(created["color"], json!("112233"));
    assert_eq!(
        created["owner_id"],
        Value::Null,
        "the route pins the owner to None"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackrole WHERE slug = $1")
        .bind(&name)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 1, "conditional create persists the row");

    // The same caller shape with an object-scoped CREATE deny is refused even
    // though a coarse collection Create was separately granted.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-rack-role-create-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(denied_user, "pip368 rack role coarse create", &["CREATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 rack role create deny",
        "deny",
        "CREATE",
        RACK_ROLE_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused = format!("rack-role-create-denied-{}", unique_suffix());
    let refused_payload = json!({"name": refused, "slug": refused}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        RACK_ROLES,
        Some(refused_payload.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed create deny status");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackrole WHERE slug = $1")
        .bind(&refused)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused create persists nothing");

    // No Create grant at all: a read-only caller is refused and stores nothing.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-rack-role-create-none").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(reader_user, "pip368 rack role create none read"),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let unprivileged = format!("rack-role-create-none-{}", unique_suffix());
    let unprivileged_payload = json!({"name": unprivileged, "slug": unprivileged}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        RACK_ROLES,
        Some(unprivileged_payload.as_str()),
        Some(&reader_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no-create status");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackrole WHERE slug = $1")
        .bind(&unprivileged)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "no-create persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the stored/candidate row: typed UPDATE and
/// resource-scoped DELETE denies leave the row untouched, while a mutation-only
/// update (no standalone READ) returns the stored row with its real tag UUID,
/// owner, import metadata and masked secret custom field intact.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_role_update_and_delete_authority_keeps_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_role", 8).await?;
    let pool = harness.state.db_pool.clone();
    let role_id = create_role(
        &harness.app,
        &harness.cookie,
        &format!("rack-role-mutate-{}", unique_suffix()),
    )
    .await?;
    let deletable = create_role(
        &harness.app,
        &harness.cookie,
        &format!("rack-role-deletable-{}", unique_suffix()),
    )
    .await?;
    let tag = seed_tag(&pool, "pip368-rack-role-tag").await?;
    let owner = seed_owner(&pool, "pip368-rack-role-owner").await?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    sqlx::query(
        "UPDATE dcim_rackrole \
         SET tags = $2, owner_id = $3, external_id = $4, piping_synced_at = $5, \
             comments = 'imported comment', custom_field_data = $6 \
         WHERE id = $1",
    )
    .bind(role_id)
    .bind(vec![tag.to_string()])
    .bind(owner)
    .bind(4242_i64)
    .bind(piping_synced_at)
    // A stored key with no current definition: import metadata this route never
    // understood, which a payload write must not discard.
    .bind(json!({"rack_role_note": "kept", "retired_import_key": {"keep": true}}))
    .execute(&pool)
    .await?;
    let original_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_rackrole WHERE id = $1")
        .bind(role_id)
        .fetch_one(&pool)
        .await?;

    // Real custom-field definitions on the rack-role content type, written
    // through the production definition/value services: one secret value routed
    // to the secrets context, one plain value kept in the JSONB column.
    let secret_field = format!("rack_role_secret_{}", unique_suffix());
    let note_field = format!("rack_role_field_{}", unique_suffix());
    create_rack_role_field(&harness, &secret_field, true).await?;
    create_rack_role_field(&harness, &note_field, false).await?;
    let mut set = Map::new();
    set.insert(secret_field.clone(), json!("rack-role-secret-value"));
    set.insert(note_field.clone(), json!("kept"));
    let before_write: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_rackrole WHERE id = $1")
            .bind(role_id)
            .fetch_one(&pool)
            .await?;
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token(
            RACK_ROLE_TOKEN,
            &set,
            piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
                existing_values: before_write,
                entity_id: Some(role_id),
                ..Default::default()
            },
        )
        .await?;
    sqlx::query("UPDATE dcim_rackrole SET custom_field_data = $2 WHERE id = $1")
        .bind(role_id)
        .bind(outcome.custom_field_data.clone())
        .execute(&pool)
        .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(role_id, outcome.secret_intents)
        .await?;
    let raw_custom_fields: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_rackrole WHERE id = $1")
            .bind(role_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        raw_custom_fields["retired_import_key"],
        json!({"keep": true}),
        "the canonical service keeps stored keys it has no definition for"
    );

    // The denied caller holds a broad Inventory UPDATE/DELETE allow; every
    // refusal below is the object-scoped deny.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-rack-role-denied").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            "pip368 rack role denied broad",
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 rack role update deny",
        "deny",
        "UPDATE",
        RACK_ROLE_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(
            denied_user,
            "pip368 rack role delete deny",
            "DELETE",
            deletable,
        ),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;

    let update =
        json!({"name": "rack-role-renamed-denied", "slug": "rack-role-renamed-denied"}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RACK_ROLES}/{role_id}"),
        Some(update.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let stored_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_rackrole WHERE id = $1")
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
        &format!("{RACK_ROLES}/{deletable}"),
        None,
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let still_there: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackrole WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(still_there, 1, "a denied delete must keep the row");

    // Mutation-only authority: typed UPDATE and DELETE allows, no standalone
    // READ grant for the caller.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-rack-role-allowed").await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 rack role update allow",
        "allow",
        "UPDATE",
        RACK_ROLE_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 rack role delete allow",
        "allow",
        "DELETE",
        RACK_ROLE_TOKEN,
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let new_slug = format!("rack-role-renamed-{}", unique_suffix());
    // No custom_fields in this payload: the stored map must not be rewritten.
    let allowed = json!({"name": "rack-role-renamed", "slug": new_slug}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RACK_ROLES}/{role_id}"),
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
        body["custom_fields"][&secret_field],
        json!("****"),
        "the response carries the canonical masked secret value"
    );
    assert_eq!(
        body["custom_fields"][&note_field],
        json!("kept"),
        "the response carries the canonical plain value"
    );

    let (tags, stored_owner, custom_fields, external_id, stored_piping, comments): (
        Vec<String>,
        Option<Uuid>,
        Value,
        Option<i64>,
        Option<chrono::DateTime<chrono::Utc>>,
        String,
    ) = sqlx::query_as(
        "SELECT tags, owner_id, custom_field_data, external_id, piping_synced_at, comments \
         FROM dcim_rackrole WHERE id = $1",
    )
    .bind(role_id)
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
        custom_fields, raw_custom_fields,
        "a payload without custom fields must not rewrite the stored column"
    );

    // An omitted slug keeps the stored slug instead of being regenerated.
    let omitted = json!({"name": "rack-role-renamed-again"}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RACK_ROLES}/{role_id}"),
        Some(omitted.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "omitted slug update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["slug"], json!(new_slug), "omitted slug is unchanged");

    // An explicit custom-field payload merges into the stored map: the current
    // plain value is written, the stored import key survives, and the secret
    // reference is untouched because the payload does not name it.
    let mut explicit_fields = Map::new();
    explicit_fields.insert(note_field.clone(), json!("updated"));
    let explicit = json!({"custom_fields": explicit_fields}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RACK_ROLES}/{role_id}"),
        Some(explicit.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "explicit custom-field update status"
    );
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["custom_fields"][&note_field], json!("updated"));
    assert_eq!(body["custom_fields"][&secret_field], json!("****"));
    let (stored, bindings): (Value, i64) = sqlx::query_as(
        "SELECT r.custom_field_data, \
                (SELECT count(*) FROM secret_usage_binding b \
                 WHERE b.consumer_type = $2 AND b.consumer_id = r.id AND b.field_key = $3) \
         FROM dcim_rackrole r WHERE r.id = $1",
    )
    .bind(role_id)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored[&note_field],
        json!("updated"),
        "explicit value stored"
    );
    assert_eq!(
        stored["retired_import_key"],
        json!({"keep": true}),
        "the stored import key survives a canonical custom-field write"
    );
    assert!(
        stored.get(&secret_field).is_none(),
        "the secret value never enters the JSONB column"
    );
    assert_eq!(bindings, 1, "the secret reference is unchanged");

    // Observation authority is granted after the mutation-only PUT so the masked
    // detail and list views can be inspected.
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(allowed_user, "pip368 rack role observation read"),
    )
    .await?;
    let detail = get_json(
        &harness.app,
        &allowed_cookie,
        &format!("{RACK_ROLES}/{role_id}"),
    )
    .await?;
    assert_eq!(
        detail["custom_fields"][&secret_field],
        json!("****"),
        "detail carries the canonical masked secret value"
    );
    let page = get_json(
        &harness.app,
        &allowed_cookie,
        &format!("{RACK_ROLES}?limit=100"),
    )
    .await?;
    assert_eq!(
        item(&page, role_id)["custom_fields"][&secret_field],
        json!("****"),
        "list page carries the batched canonical masked view"
    );

    // Mutation-only delete.
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{RACK_ROLES}/{deletable}"),
        None,
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "allowed delete status");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackrole WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "allowed delete removes the row");

    // Deleting an absent row reports the missing object instead of answering
    // 204 for a preimage the writer never locked.
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{RACK_ROLES}/{deletable}"),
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

/// The canonical custom-field service validates outside the write transaction.
/// A merge built from a snapshot a concurrent writer has already superseded must
/// not overwrite that newer value or drop its real secret reference: the writer
/// refuses the stale base under the row lock, and a retry against the current
/// value succeeds.
///
/// This case drives the canonical writer through [`PermitAuthorizer`], so it is
/// data-conservation proof, not policy proof.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_role_update_refuses_stale_custom_field_base() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_role", 8).await?;
    let pool = harness.state.db_pool.clone();
    let role = NewRackRole {
        id: Uuid::now_v7(),
        name: format!("rack-role-stale-{}", unique_suffix()),
        slug: format!("rack-role-stale-{}", unique_suffix()),
        color: None,
        description: None,
        owner_id: None,
        custom_fields: None,
    };
    let mut authorizer = PermitAuthorizer;
    harness
        .state
        .repositories
        .rack_roles
        .create(&role, Vec::new(), &mut authorizer)
        .await?;

    // The merge base the request validated against, taken before the writes a
    // concurrent request performs.
    let base = harness
        .state
        .repositories
        .rack_roles
        .get_by_id(role.id, None)
        .await?
        .and_then(|stored| stored.custom_fields)
        .unwrap_or_else(|| json!({}));

    // Concurrent canonical writes: a plain custom-field value and a real secret
    // reference owned by the existing custom-field/secret services.
    sqlx::query("UPDATE dcim_rackrole SET custom_field_data = $2 WHERE id = $1")
        .bind(role.id)
        .bind(json!({"rack_role_stale_note": "concurrent"}))
        .execute(&pool)
        .await?;
    let field = format!("rack_role_stale_secret_{}", unique_suffix());
    create_rack_role_field(&harness, &field, true).await?;
    let mut set = Map::new();
    set.insert(field.clone(), json!("concurrent-secret"));
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token(RACK_ROLE_TOKEN, &set, Default::default())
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
    let stale = UpdateRackRole {
        name: Some("rack-role-stale-denied".into()),
        slug: None,
        color: None,
        description: None,
        custom_fields: Some(base.clone()),
        custom_fields_base: Some(base),
    };
    let result = harness
        .state
        .repositories
        .rack_roles
        .update(role.id, &stale, Vec::new(), &mut authorizer)
        .await;
    assert!(
        matches!(&result, Err(AppError::Conflict(_))),
        "a stale custom-field base must conflict: {result:?}"
    );

    let stored: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_rackrole WHERE id = $1")
            .bind(role.id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored["rack_role_stale_note"],
        json!("concurrent"),
        "the concurrent custom-field value survives"
    );
    let stored_name: String = sqlx::query_scalar("SELECT name FROM dcim_rackrole WHERE id = $1")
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
        .repositories
        .rack_roles
        .get_by_id(role.id, None)
        .await?
        .and_then(|stored| stored.custom_fields)
        .unwrap_or_else(|| json!({}));
    let retry = UpdateRackRole {
        name: Some("rack-role-stale-retried".into()),
        slug: None,
        color: None,
        description: None,
        custom_fields: Some(fresh.clone()),
        custom_fields_base: Some(fresh),
    };
    harness
        .state
        .repositories
        .rack_roles
        .update(role.id, &retry, Vec::new(), &mut authorizer)
        .await?;
    let (stored_name, stored, bindings_after_retry): (String, Value, i64) = sqlx::query_as(
        "SELECT r.name, r.custom_field_data, \
                (SELECT count(*) FROM secret_usage_binding b \
                 WHERE b.consumer_type = $2 AND b.consumer_id = r.id AND b.field_key = $3) \
         FROM dcim_rackrole r WHERE r.id = $1",
    )
    .bind(role.id)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored_name, "rack-role-stale-retried");
    assert_eq!(
        stored["rack_role_stale_note"],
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

/// The bulk endpoint keeps the repository-atomic contract: a policy refusal
/// aborts the whole batch before the first insert, while an insert conflict in
/// one savepoint stays a per-item error beside the rows that succeeded. Secret
/// intents are applied only to the rows that actually survived, so a skipped
/// duplicate leaves no new secret reference behind. A malformed item is a
/// request validation error, distinct from both.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_role_bulk_is_atomic_for_policy_and_per_item_for_conflicts() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_role", 8).await?;
    let pool = harness.state.db_pool.clone();
    let secret_field = format!("rack_role_bulk_secret_{}", unique_suffix());
    create_rack_role_field(&harness, &secret_field, true).await?;

    // Allowed control: one typed CREATE grant admits the batch without a coarse
    // collection Create.
    let (user, username) = seed_restricted_user(&pool, "pip368-rack-role-bulk").await?;
    typed_policy(
        &pool,
        user,
        "pip368 rack role bulk create",
        "allow",
        "CREATE",
        RACK_ROLE_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let first = format!("rack-role-bulk-first-{}", unique_suffix());
    let shared_slug = format!("rack-role-bulk-slug-{}", unique_suffix());
    let duplicate = format!("rack-role-bulk-duplicate-{}", unique_suffix());
    let mut first_fields = Map::new();
    first_fields.insert(secret_field.clone(), json!("first-secret"));
    let mut duplicate_fields = Map::new();
    duplicate_fields.insert(secret_field.clone(), json!("duplicate-secret"));
    let bulk = json!({"items": [
        {
            "name": first,
            "slug": shared_slug,
            "custom_fields": first_fields
        },
        {
            "name": duplicate,
            "slug": shared_slug,
            "custom_fields": duplicate_fields
        }
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{RACK_ROLES}/bulk"),
        Some(bulk.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk envelope status");
    let body: Value = serde_json::from_slice(&bytes)?;
    let created = body["created"].as_array().cloned().unwrap_or_default();
    assert_eq!(created.len(), 1, "the first candidate is created");
    assert_eq!(
        created[0]["custom_fields"][&secret_field],
        json!("****"),
        "the created row carries the canonical masked secret value"
    );
    let created_id = Uuid::parse_str(created[0]["id"].as_str().ok_or("created id")?)?;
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
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackrole WHERE slug = $1")
        .bind(&shared_slug)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 1, "the duplicate left no second row");
    // Only the successful candidate's secret intent was applied: the skipped
    // row would otherwise own an orphaned reference.
    let (created_bindings, field_bindings): (i64, i64) = sqlx::query_as(
        "SELECT \
            count(*) FILTER (WHERE consumer_id = $1), \
            count(*) \
         FROM secret_usage_binding WHERE consumer_type = $2 AND field_key = $3",
    )
    .bind(created_id)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        created_bindings, 1,
        "the successful row owns its secret reference"
    );
    assert_eq!(
        field_bindings, 1,
        "the skipped duplicate created no orphan secret reference"
    );

    // Policy refusal: the batch is decided before the first insert, so a caller
    // without object Create gets one refusal and no row at all.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-rack-role-bulk-denied").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(denied_user, "pip368 rack role bulk read only"),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused_a = format!("rack-role-bulk-refused-a-{}", unique_suffix());
    let refused_b = format!("rack-role-bulk-refused-b-{}", unique_suffix());
    let denied_bulk = json!({"items": [
        {"name": refused_a, "slug": refused_a},
        {"name": refused_b, "slug": refused_b}
    ]})
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{RACK_ROLES}/bulk"),
        Some(denied_bulk.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a policy refusal aborts the whole batch"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_rackrole WHERE slug = ANY($1)")
            .bind(vec![refused_a, refused_b])
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "a refused batch persists no partial row");

    // Request validation is a different outcome from both: the whole request is
    // rejected before the batch transaction starts, so even the valid sibling is
    // not written.
    let valid = format!("rack-role-bulk-valid-{}", unique_suffix());
    let invalid_bulk = json!({"items": [
        {"name": valid, "slug": valid},
        {"name": "   ", "slug": format!("rack-role-bulk-invalid-{}", unique_suffix())}
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{RACK_ROLES}/bulk"),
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
        message.contains("item 1") && message.contains("name is required"),
        "the validation error names the row and the field: {message}"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackrole WHERE slug = $1")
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
