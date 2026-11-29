//! PIP-368: rack-group reads are filtered by the caller's typed Inventory row
//! predicate, and create/update/delete/bulk are decided on the stored preimage
//! and the effective candidate by the canonical authorizer inside the write
//! transaction — no coarse Inventory preflight on any path.
//!
//! The route mount is `/api/v1/inventory/rack-groups`. Rack-group scoping is
//! coarse in the current policy matrix (`dcim.rackgroup` declares no attribute
//! keys), so the class-scoped fixtures below are seeded directly and labelled:
//! that shape is not publicly authorable and the matrix is unchanged. An
//! object-scoped Inventory read/create grant is a real public shape and is
//! exercised through the admin API.
//!
//! `dcim_rackgroup` carries real tags (`text[]` of tag UUIDs) and a
//! `users_owner` reference, so those payload fields keep their own canonical
//! authority: tag memberships through the request tag authority, owner through
//! an existence check on the write connection (never an Inventory class).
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
    RackGroupRepository, UpdateRackGroup,
};
use piping_inventory_domain::secrets::application::INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE;
use serde_json::{Map, Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const GROUPS: &str = "/api/v1/inventory/rack-groups";
const GROUP_TOKEN: &str = "dcim.rackgroup";
const SITES: &str = "/api/v1/inventory/sites";
const RACKS: &str = "/api/v1/inventory/racks";

/// The direct-writer delta-merge case is data-conservation proof only: it runs
/// the canonical writer with admitted decisions, and the router cases own
/// policy proof.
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

/// A real object-scoped Inventory grant: it is publicly authorable (no typed
/// attribute constraint) and the typed compiler must read it as a per-row set.
fn object_read_allow(user: Uuid, name: &str, resource: Uuid) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": ["READ"],
        "resource_types": ["inventory"],
        "resources": [format!("inventory:{resource}")],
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

/// A typed class policy seeded directly. Rack-group scoping is coarse, so the
/// public writer rejects `object_type`-discriminated policies for it; the
/// fixture is labelled for that reason and the cache is bumped.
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

/// A real Tag row; the stored UUID is what a rack group's `tags` column keeps.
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

/// A real Owner row; `dcim_rackgroup.owner_id` is a foreign key to it.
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

/// One real custom-field definition scoped to the rack-group content type,
/// created through the production definition service.
async fn create_rack_group_field(
    harness: &isolated_app::Harness,
    field: &str,
    is_secret: bool,
) -> TestResult {
    let pool = harness.state.db_pool.clone();
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'rackgroup'",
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

async fn create_json(app: &Router, admin: &str, path: &str, payload: Value) -> TestResult<Uuid> {
    let body = payload.to_string();
    let (status, bytes) =
        common::request_with_auth(app, "POST", path, Some(body.as_str()), Some(admin), None)
            .await?;
    if status != StatusCode::CREATED {
        return Err(format!("{path} create answered {status}").into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Uuid::parse_str(value["id"].as_str().ok_or("created id")?)?)
}

async fn create_group(app: &Router, admin: &str, name: &str) -> TestResult<Uuid> {
    create_json(app, admin, GROUPS, json!({ "name": name, "slug": name })).await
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

async fn send(
    app: &Router,
    cookie: &str,
    method: &str,
    path: &str,
    payload: Option<Value>,
) -> TestResult<(StatusCode, Value)> {
    let body = payload.map(|value| value.to_string());
    let (status, bytes) =
        common::request_with_auth(app, method, path, body.as_deref(), Some(cookie), None).await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    Ok((status, value))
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

/// One real object-scoped Inventory READ grant is a valid rack-group page and
/// detail grant: the same typed row set filters page, search, empty page and
/// detail; a typed class allow admits the whole class, another class admits no
/// row, and no applicable grant is refused.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_group_read_scope_filters_page_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_group", 8).await?;
    let pool = harness.state.db_pool.clone();
    let visible = create_group(
        &harness.app,
        &harness.cookie,
        &format!("rack-group-visible-{}", unique_suffix()),
    )
    .await?;
    let denied = create_group(
        &harness.app,
        &harness.cookie,
        &format!("rack-group-denied-{}", unique_suffix()),
    )
    .await?;
    let denied_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_rackgroup WHERE id = $1")
        .bind(denied)
        .fetch_one(&pool)
        .await?;

    let (resource_user, resource_username) =
        seed_restricted_user(&pool, "pip368-rack-group-read").await?;
    // Public shape: one object resource, no typed attributes.
    create_policy(
        &harness.app,
        &harness.cookie,
        object_read_allow(resource_user, "pip368 rack group row read", visible),
    )
    .await?;
    let cookie = login(&harness.app, &resource_username).await?;

    let page = get_json(&harness.app, &cookie, &format!("{GROUPS}?limit=100")).await?;
    assert_eq!(
        total(&page),
        1,
        "the object-scoped read grant is a valid collection read"
    );
    assert!(item_ids(&page).contains(&visible.to_string()));
    assert!(!item_ids(&page).contains(&denied.to_string()));

    let searched = get_json(
        &harness.app,
        &cookie,
        &format!("{GROUPS}?search={denied_slug}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&searched),
        0,
        "the hidden group must not match search"
    );

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{GROUPS}?limit=1&offset=100"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        1,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{GROUPS}/{denied}")).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{GROUPS}/{visible}")).await?,
        StatusCode::OK
    );

    // Class scope: a typed READ allow for this object_type, with no coarse
    // Inventory read, admits every rack group.
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackgroup")
        .fetch_one(&pool)
        .await?;
    let (class_user, class_username) =
        seed_restricted_user(&pool, "pip368-rack-group-class").await?;
    typed_policy(
        &pool,
        class_user,
        "pip368 rack group class read",
        "allow",
        "READ",
        GROUP_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = get_json(&harness.app, &class_cookie, &format!("{GROUPS}?limit=100")).await?;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );

    // Class mismatch: a typed READ allow for another class admits no row here.
    let (other_user, other_username) =
        seed_restricted_user(&pool, "pip368-rack-group-other").await?;
    typed_policy(
        &pool,
        other_user,
        "pip368 rack group other class read",
        "allow",
        "READ",
        "dcim.site",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = get_json(&harness.app, &other_cookie, &format!("{GROUPS}?limit=100")).await?;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no rack group"
    );
    assert!(item_ids(&other_page).is_empty());

    // No applicable grant at all is refused, not rendered as an empty page.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-rack-group-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    assert_eq!(
        get_status(&harness.app, &none_cookie, GROUPS).await?,
        StatusCode::FORBIDDEN
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is decided on the candidate row: an object-scoped CREATE allowance is
/// enough without a coarse collection Create. The payload's real owner and tags
/// keep their own contracts: the owner must exist and every supplied tag needs
/// the caller's Tag read ceiling.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_group_create_is_conditional_on_typed_create_with_owner_and_tags() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_group", 8).await?;
    let pool = harness.state.db_pool.clone();
    let tag = seed_tag(&pool, "pip368-rack-group-tag").await?;
    let owner = seed_owner(&pool, "pip368-rack-group-owner").await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-rack-group-create").await?;
    typed_policy(
        &pool,
        user,
        "pip368 rack group conditional create",
        "allow",
        "CREATE",
        GROUP_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        object_read_allow(user, "pip368 rack group tag read", tag),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let name = format!("rack-group-conditional-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        GROUPS,
        Some(json!({
            "name": name,
            "slug": name,
            "owner_id": owner,
            "tags": [tag]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["owner_id"], json!(owner.to_string()));
    assert_eq!(body["tags"], json!([tag.to_string()]));
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackgroup WHERE slug = $1")
        .bind(&name)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 1, "conditional create persists the row");

    // A missing owner is the existing reference contract, refused before SQL.
    let missing_owner = Uuid::now_v7();
    let missing_name = format!("rack-group-missing-owner-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        GROUPS,
        Some(json!({
            "name": missing_name,
            "slug": missing_name,
            "owner_id": missing_owner
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], json!("owner_id does not exist"));
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackgroup WHERE slug = $1")
        .bind(&missing_name)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a missing owner persists nothing");

    // A tag this caller may not read is refused by the canonical tag authority
    // even though the rack-group Create decision itself is granted.
    let (tag_user, tag_username) =
        seed_restricted_user(&pool, "pip368-rack-group-tag-denied").await?;
    typed_policy(
        &pool,
        tag_user,
        "pip368 rack group tag denied create",
        "allow",
        "CREATE",
        GROUP_TOKEN,
    )
    .await?;
    let tag_cookie = login(&harness.app, &tag_username).await?;
    let tag_name = format!("rack-group-tag-denied-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &tag_cookie,
        "POST",
        GROUPS,
        Some(json!({"name": tag_name, "slug": tag_name, "tags": [tag]})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackgroup WHERE slug = $1")
        .bind(&tag_name)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a denied tag reference persists nothing");

    // The same caller shape with an object-scoped CREATE deny is refused even
    // though a coarse collection Create was separately granted.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-rack-group-create-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(denied_user, "pip368 rack group coarse create", &["CREATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 rack group create deny",
        "deny",
        "CREATE",
        GROUP_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused = format!("rack-group-create-denied-{}", unique_suffix());
    let (status, _) = send(
        &harness.app,
        &denied_cookie,
        "POST",
        GROUPS,
        Some(json!({"name": refused, "slug": refused})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed create deny status");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackgroup WHERE slug = $1")
        .bind(&refused)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused create persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the stored/candidate row and need no
/// standalone RackGroup READ: typed UPDATE/DELETE allows are enough. The stored
/// response and row keep their real tag, owner, import metadata and masked
/// secret custom field; a payload without custom fields never rewrites the
/// stored map, and an explicit delta only adds its own keys.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_group_update_and_delete_are_mutation_only_and_keep_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_group", 8).await?;
    let pool = harness.state.db_pool.clone();
    let group_id = create_group(
        &harness.app,
        &harness.cookie,
        &format!("rack-group-mutate-{}", unique_suffix()),
    )
    .await?;
    let deletable = create_group(
        &harness.app,
        &harness.cookie,
        &format!("rack-group-deletable-{}", unique_suffix()),
    )
    .await?;
    let tag = seed_tag(&pool, "pip368-rack-group-meta-tag").await?;
    let owner = seed_owner(&pool, "pip368-rack-group-meta-owner").await?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    sqlx::query(
        "UPDATE dcim_rackgroup \
         SET tags = $2, owner_id = $3, external_id = $4, piping_synced_at = $5, \
             comments = 'imported comment', custom_field_data = $6 \
         WHERE id = $1",
    )
    .bind(group_id)
    .bind(vec![tag.to_string()])
    .bind(owner)
    .bind(4242_i64)
    .bind(piping_synced_at)
    // A stored key with no current definition: import metadata this route never
    // understood, which a payload write must not discard.
    .bind(json!({"rack_group_note": "kept", "retired_import_key": {"keep": true}}))
    .execute(&pool)
    .await?;
    let original_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_rackgroup WHERE id = $1")
        .bind(group_id)
        .fetch_one(&pool)
        .await?;

    // Real custom-field definitions on the rack-group content type, written
    // through the production definition/value services: one secret value routed
    // to the secrets context, one plain value kept in the JSONB column.
    let secret_field = format!("rack_group_secret_{}", unique_suffix());
    let note_field = format!("rack_group_field_{}", unique_suffix());
    create_rack_group_field(&harness, &secret_field, true).await?;
    create_rack_group_field(&harness, &note_field, false).await?;
    let mut set = Map::new();
    set.insert(secret_field.clone(), json!("rack-group-secret-value"));
    set.insert(note_field.clone(), json!("kept"));
    let before_write: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_rackgroup WHERE id = $1")
            .bind(group_id)
            .fetch_one(&pool)
            .await?;
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token(
            GROUP_TOKEN,
            &set,
            piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
                existing_values: before_write,
                entity_id: Some(group_id),
                ..Default::default()
            },
        )
        .await?;
    sqlx::query("UPDATE dcim_rackgroup SET custom_field_data = $2 WHERE id = $1")
        .bind(group_id)
        .bind(outcome.custom_field_data.clone())
        .execute(&pool)
        .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(group_id, outcome.secret_intents)
        .await?;
    let raw_custom_fields: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_rackgroup WHERE id = $1")
            .bind(group_id)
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
        seed_restricted_user(&pool, "pip368-rack-group-denied").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            "pip368 rack group denied broad",
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 rack group update deny",
        "deny",
        "UPDATE",
        GROUP_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(
            denied_user,
            "pip368 rack group delete deny",
            "DELETE",
            deletable,
        ),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;

    let update = json!({"name": "rack-group-renamed-denied", "slug": "rack-group-renamed-denied"});
    let (status, _) = send(
        &harness.app,
        &denied_cookie,
        "PUT",
        &format!("{GROUPS}/{group_id}"),
        Some(update),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let stored_slug: String = sqlx::query_scalar("SELECT slug FROM dcim_rackgroup WHERE id = $1")
        .bind(group_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        stored_slug, original_slug,
        "a denied update must not change the row"
    );

    let (status, _) = send(
        &harness.app,
        &denied_cookie,
        "DELETE",
        &format!("{GROUPS}/{deletable}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let still_there: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackgroup WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(still_there, 1, "a denied delete must keep the row");

    // Mutation-only authority: typed UPDATE and DELETE allows, no standalone
    // READ grant for the caller.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-rack-group-allowed").await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 rack group update allow",
        "allow",
        "UPDATE",
        GROUP_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 rack group delete allow",
        "allow",
        "DELETE",
        GROUP_TOKEN,
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let new_slug = format!("rack-group-renamed-{}", unique_suffix());
    // No custom_fields in this payload: the stored map must not be rewritten.
    let (status, body) = send(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{GROUPS}/{group_id}"),
        Some(json!({"name": "rack-group-renamed", "slug": new_slug})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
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
         FROM dcim_rackgroup WHERE id = $1",
    )
    .bind(group_id)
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
    let (status, body) = send(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{GROUPS}/{group_id}"),
        Some(json!({"name": "rack-group-renamed-again"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["slug"], json!(new_slug), "omitted slug is unchanged");

    // An explicit custom-field payload is the validated delta the repository
    // merges into the locked stored object: the current plain value is written,
    // the stored import key survives, and the secret reference is untouched.
    let mut explicit_fields = Map::new();
    explicit_fields.insert(note_field.clone(), json!("updated"));
    let (status, body) = send(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{GROUPS}/{group_id}"),
        Some(json!({"custom_fields": explicit_fields})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["custom_fields"][&note_field], json!("updated"));
    assert_eq!(body["custom_fields"][&secret_field], json!("****"));
    let (stored, bindings): (Value, i64) = sqlx::query_as(
        "SELECT r.custom_field_data, \
                (SELECT count(*) FROM secret_usage_binding b \
                 WHERE b.consumer_type = $2 AND b.consumer_id = r.id AND b.field_key = $3) \
         FROM dcim_rackgroup r WHERE r.id = $1",
    )
    .bind(group_id)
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
        "the stored import key survives a delta custom-field write"
    );
    assert!(
        stored.get(&secret_field).is_none(),
        "the secret value never enters the JSONB column"
    );
    assert_eq!(bindings, 1, "the secret reference is unchanged");

    // Explicit real tag edit and nested-null owner clear keep their own
    // semantics; a later real owner is re-attached only because it exists.
    let (status, body) = send(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{GROUPS}/{group_id}"),
        Some(json!({"tags": []})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tags"], json!([]));
    let stored_tags: Vec<String> =
        sqlx::query_scalar("SELECT tags FROM dcim_rackgroup WHERE id = $1")
            .bind(group_id)
            .fetch_one(&pool)
            .await?;
    assert!(stored_tags.is_empty(), "an explicit empty list clears tags");

    let (status, body) = send(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{GROUPS}/{group_id}"),
        Some(json!({"owner_id": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["owner_id"],
        Value::Null,
        "nested null clears the owner"
    );
    let (status, body) = send(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{GROUPS}/{group_id}"),
        Some(json!({"owner_id": owner})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["owner_id"], json!(owner.to_string()));

    // A missing owner on update keeps the stored owner and writes nothing.
    let (status, body) = send(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{GROUPS}/{group_id}"),
        Some(json!({"owner_id": Uuid::now_v7()})),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], json!("owner_id does not exist"));
    let stored_owner: Option<Uuid> =
        sqlx::query_scalar("SELECT owner_id FROM dcim_rackgroup WHERE id = $1")
            .bind(group_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_owner, Some(owner), "the refusal keeps the owner");

    // Observation authority is granted after the mutation-only PUTs so the
    // masked detail and list views can be inspected.
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(allowed_user, "pip368 rack group observation read"),
    )
    .await?;
    let detail = get_json(
        &harness.app,
        &allowed_cookie,
        &format!("{GROUPS}/{group_id}"),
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
        &format!("{GROUPS}?limit=100"),
    )
    .await?;
    assert_eq!(
        item(&page, group_id)["custom_fields"][&secret_field],
        json!("****"),
        "list page carries the batched canonical masked view"
    );

    // Mutation-only delete.
    let (status, _) = send(
        &harness.app,
        &allowed_cookie,
        "DELETE",
        &format!("{GROUPS}/{deletable}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "allowed delete status");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackgroup WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "allowed delete removes the row");

    // Deleting an absent row reports the missing object instead of answering
    // 204 for a preimage the writer never locked.
    let (status, _) = send(
        &harness.app,
        &allowed_cookie,
        "DELETE",
        &format!("{GROUPS}/{deletable}"),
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

/// The repository update keeps its real delta-merge contract: the payload's
/// custom-field map is merged into the locked stored object, so a concurrent or
/// otherwise unmentioned key survives without a false stale-base conflict.
///
/// This case drives the canonical writer through [`PermitAuthorizer`], so it is
/// data-conservation proof, not policy proof.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_group_repository_delta_merge_preserves_unknown_keys() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_group", 8).await?;
    let pool = harness.state.db_pool.clone();
    let group_id = create_group(
        &harness.app,
        &harness.cookie,
        &format!("rack-group-delta-{}", unique_suffix()),
    )
    .await?;
    sqlx::query("UPDATE dcim_rackgroup SET custom_field_data = $2 WHERE id = $1")
        .bind(group_id)
        .bind(json!({"concurrent": "kept"}))
        .execute(&pool)
        .await?;

    let changes = UpdateRackGroup {
        custom_fields: Some(json!({"delta_note": "added"})),
        ..Default::default()
    };
    let mut authorizer = PermitAuthorizer;
    let stored = harness
        .state
        .repositories
        .rack_groups
        .update(group_id, &changes, Vec::new(), &mut authorizer)
        .await?
        .ok_or("group")?;
    assert_eq!(
        stored.custom_fields,
        json!({"concurrent": "kept", "delta_note": "added"}),
        "the delta merge keeps the unmentioned stored key"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The bulk endpoint keeps the repository-atomic authorization contract: a
/// policy refusal aborts the whole batch before the first insert, while an
/// insert conflict in one savepoint stays a per-item error beside the rows that
/// succeeded. Secret intents are applied only to rows that actually survived,
/// so a skipped duplicate leaves no new secret reference behind. A malformed
/// item is a request validation error, distinct from both.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_group_bulk_is_atomic_for_policy_and_per_item_for_conflicts() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_group", 8).await?;
    let pool = harness.state.db_pool.clone();
    let secret_field = format!("rack_group_bulk_secret_{}", unique_suffix());
    create_rack_group_field(&harness, &secret_field, true).await?;

    // Allowed control: one typed CREATE grant admits the batch without a coarse
    // collection Create.
    let (user, username) = seed_restricted_user(&pool, "pip368-rack-group-bulk").await?;
    typed_policy(
        &pool,
        user,
        "pip368 rack group bulk create",
        "allow",
        "CREATE",
        GROUP_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let first = format!("rack-group-bulk-first-{}", unique_suffix());
    let shared_slug = format!("rack-group-bulk-slug-{}", unique_suffix());
    let duplicate = format!("rack-group-bulk-duplicate-{}", unique_suffix());
    let mut first_fields = Map::new();
    first_fields.insert(secret_field.clone(), json!("first-secret"));
    let mut duplicate_fields = Map::new();
    duplicate_fields.insert(secret_field.clone(), json!("duplicate-secret"));
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        &format!("{GROUPS}/bulk"),
        Some(json!({"items": [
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
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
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
        duplicate_error.contains("Conflict: Record already exists"),
        "the per-item error is the classified insert conflict: {duplicate_error}"
    );
    assert!(
        duplicate_error.contains(&duplicate),
        "the per-item error names the refused row: {duplicate_error}"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackgroup WHERE slug = $1")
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
        seed_restricted_user(&pool, "pip368-rack-group-bulk-denied").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(denied_user, "pip368 rack group bulk read only"),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused_a = format!("rack-group-bulk-refused-a-{}", unique_suffix());
    let refused_b = format!("rack-group-bulk-refused-b-{}", unique_suffix());
    let (status, _) = send(
        &harness.app,
        &denied_cookie,
        "POST",
        &format!("{GROUPS}/bulk"),
        Some(json!({"items": [
            {"name": refused_a, "slug": refused_a},
            {"name": refused_b, "slug": refused_b}
        ]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a policy refusal aborts the whole batch"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_rackgroup WHERE slug = ANY($1)")
            .bind(vec![refused_a, refused_b])
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "a refused batch persists no partial row");

    // Request validation is a different outcome from both: the whole request is
    // rejected before the batch transaction starts, so even the valid sibling is
    // not written.
    let valid = format!("rack-group-bulk-valid-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        &format!("{GROUPS}/bulk"),
        Some(json!({"items": [
            {"name": valid, "slug": valid},
            {"name": "   ", "slug": format!("rack-group-bulk-invalid-{}", unique_suffix())}
        ]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a malformed item is a validation error"
    );
    let message = body["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("name is required"),
        "the validation error names the field: {message}"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackgroup WHERE slug = $1")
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

/// A rack group still referenced by a rack is hard-blocked: the rack keeps its
/// pointer, the blocker is private without the canonical Rack read ceiling, and
/// an unreferenced group deletes with 204.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_group_delete_blocks_on_rack_and_projects_private_blocker() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_group", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let group = create_group(
        &harness.app,
        &harness.cookie,
        &format!("rack-group-blocked-{suffix}"),
    )
    .await?;
    let empty = create_group(
        &harness.app,
        &harness.cookie,
        &format!("rack-group-empty-{suffix}"),
    )
    .await?;
    let site = create_json(
        &harness.app,
        &harness.cookie,
        SITES,
        json!({"name": format!("rack-group-site-{suffix}")}),
    )
    .await?;
    let rack = create_json(
        &harness.app,
        &harness.cookie,
        RACKS,
        json!({
            "name": format!("rack-group-rack-{suffix}"),
            "site_id": site.to_string(),
            "group_id": group,
        }),
    )
    .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-rack-group-delete").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(user, "pip368 rack group delete allow", &["DELETE"]),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // No Inventory READ: the rack blocker is private.
    let (status, body) = send(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{GROUPS}/{group}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let rendered = body.to_string();
    assert!(
        !rendered.contains(&rack.to_string()) && !rendered.contains("dcim_rack"),
        "the hidden rack blocker leaks no pointer or class: {rendered}"
    );
    let still_there: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackgroup WHERE id = $1")
        .bind(group)
        .fetch_one(&pool)
        .await?;
    assert_eq!(still_there, 1, "a blocked delete keeps the group");
    let rack_group_pointer: Option<Uuid> =
        sqlx::query_scalar("SELECT group_id FROM dcim_rack WHERE id = $1")
            .bind(rack)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        rack_group_pointer,
        Some(group),
        "the rack keeps its group pointer"
    );

    // The canonical Inventory read ceiling makes the same blocker detailed; the
    // group and rack still survive.
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 rack group blocker read"),
    )
    .await?;
    let (status, body) = send(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{GROUPS}/{group}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let rendered = body.to_string();
    assert!(
        rendered.contains("dcim_rack") && rendered.contains(&rack.to_string()),
        "a readable blocker is named: {rendered}"
    );
    let still_there: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackgroup WHERE id = $1")
        .bind(group)
        .fetch_one(&pool)
        .await?;
    assert_eq!(still_there, 1, "the detailed blocker still keeps the group");

    // An unreferenced group deletes with 204.
    let (status, body) = send(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{GROUPS}/{empty}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rackgroup WHERE id = $1")
        .bind(empty)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "an unreferenced group is deleted");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
