//! PIP-368: circuit-type reads are filtered by the caller's typed Inventory row
//! predicate, and every circuit-type mutation is decided by the canonical
//! authorizer inside the repository's write transaction — no coarse Inventory
//! preflight stands in for a per-object decision.
//!
//! The route mount is `/api/v1/inventory/circuit-types`. `circuits.circuittype`
//! is a registered coarse public type: the classifier derives its row across the
//! object-reference registry with no attribute keys and there is no explicit
//! policy row, so the typed `object_type` fixtures below are seeded directly and
//! labelled — that shape is not publicly authorable and the matrix is unchanged.
//!
//! The payload edits `name`, `slug`, `color`, `description` and the entity's own
//! custom-field values only. The `owner_id`, `tags`, `comments` and the import
//! watermark (`external_id`, `piping_synced_at`) belong to other owners and are
//! asserted unchanged. `color` and `description` are `NOT NULL` without a schema
//! default, so an omitted value is stored — and echoed — as the empty string.
//! Single-row writes report a duplicate name/slug as `409 Conflict` through the
//! canonical SQLx classifier.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use chrono::SubsecRound;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::custom_fields::application::CustomFieldWriteContext;
use piping_inventory_domain::custom_fields::domain::{
    CustomFieldType, FilterLogic, NewCustomFieldDefinition, UiEditable, UiVisible,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::application::InventoryMutationAuthorizer;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    CircuitTypeCustomFieldMerge, CircuitTypeRepository, MergedCustomFields, UpdateCircuitType,
};
use piping_inventory_domain::secrets::application::INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE;
use serde_json::{Map, Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const CIRCUIT_TYPES: &str = "/api/v1/inventory/circuit-types";
const CIRCUIT_TYPE_TOKEN: &str = "circuits.circuittype";
const PROVIDERS: &str = "/api/v1/inventory/providers";
const CIRCUITS: &str = "/api/v1/inventory/circuits";

/// The repository-level cases drive the single canonical writer directly, so
/// this authorizer admits. The router cases own the decision behaviour.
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

/// Refuses like the canonical authorizer: used to prove the object decision is
/// taken before a data-dependent guard such as the stale custom-field base.
struct DenyAuthorizer;

impl InventoryMutationAuthorizer for DenyAuthorizer {
    fn authorize<'a>(
        &'a mut self,
        _connection: &'a mut sqlx::PgConnection,
        _action: piping_inventory_domain::access_control::domain::Action,
        _id: Uuid,
        _attributes: Value,
    ) -> futures_util::future::BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async { Err(AppError::Forbidden("Access denied".to_string())) })
    }
}

/// The canonical custom-field owner, borrowed by the repository-level cases so
/// the merge they exercise is the production service, not a stand-in.
struct TestCustomFieldMerge<'a> {
    state: &'a piping_backend::app::AppState,
}

impl CircuitTypeCustomFieldMerge for TestCustomFieldMerge<'_> {
    fn merge<'a>(
        &'a self,
        id: Uuid,
        stored: &'a Value,
        incoming: Value,
    ) -> futures_util::future::BoxFuture<'a, Result<MergedCustomFields, AppError>> {
        Box::pin(async move {
            let incoming = incoming.as_object().cloned().unwrap_or_default();
            let outcome = self
                .state
                .services
                .custom_field_values
                .write_for_entity_token(
                    CIRCUIT_TYPE_TOKEN,
                    &incoming,
                    CustomFieldWriteContext {
                        existing_values: stored.clone(),
                        entity_id: Some(id),
                        require_complete: true,
                        ..Default::default()
                    },
                )
                .await?;
            let secret_intents = self
                .state
                .services
                .custom_field_values
                .prepare_secret_intents(id, outcome.secret_intents)?;
            Ok(MergedCustomFields {
                custom_fields: outcome.custom_field_data,
                secret_intents,
            })
        })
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

async fn create_policy(app: &Router, admin: &str, body: &Value) -> TestResult<StatusCode> {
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
    Ok(status)
}

async fn publish_policy(app: &Router, admin: &str, body: Value) -> TestResult<()> {
    let status = create_policy(app, admin, &body).await?;
    if !status.is_success() {
        return Err(format!("policy create answered {status}").into());
    }
    Ok(())
}

/// The resource-level Inventory grant: no typed constraint.
fn inventory_allow(user: Uuid, name: &str, actions: &[&str]) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": actions,
        "resource_types": ["inventory"],
        "resources": ["*"],
        "subjects": [format!("user:{user}")],
        "enabled": true
    })
}

/// An object-scoped allow/deny on one `inventory:<id>`.
fn inventory_scoped(user: Uuid, name: &str, effect: &str, action: &str, resource: Uuid) -> Value {
    json!({
        "name": name,
        "effect": effect,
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

/// A typed policy seeded directly. Circuit-type scoping is derived coarse, so
/// the public writer rejects an `object_type`-discriminated policy for it; the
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

async fn seed_owner(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-owner-{}", unique_suffix());
    sqlx::query("INSERT INTO users_owner (id, name, description) VALUES ($1, $2, '')")
        .bind(id)
        .bind(&name)
        .execute(pool)
        .await?;
    Ok(id)
}

async fn seed_tag(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-tag-{}", unique_suffix());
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

/// One real custom-field definition scoped to the circuit-type content type,
/// created through the production definition service: this is what proves the
/// subject is genuinely registered, never a claim derived from registry absence.
async fn create_circuit_type_field(
    harness: &isolated_app::Harness,
    field: &str,
    is_secret: bool,
    required: bool,
) -> TestResult {
    let pool = harness.state.db_pool.clone();
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'circuits' AND model = 'circuittype'",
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
            required,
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

async fn create_type(app: &Router, cookie: &str, name: &str) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        CIRCUIT_TYPES,
        Some(json!({"name": name, "slug": name})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("circuit type create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(
        body["id"].as_str().ok_or("circuit type id")?,
    )?)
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

async fn stored_custom_fields(pool: &sqlx::PgPool, id: Uuid) -> TestResult<Value> {
    Ok(
        sqlx::query_scalar("SELECT custom_field_data FROM circuits_circuittype WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

async fn secret_bindings(pool: &sqlx::PgPool, id: Uuid, field: &str) -> TestResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding \
         WHERE consumer_type = $2 AND consumer_id = $1 AND field_key = $3",
    )
    .bind(id)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(field)
    .fetch_one(pool)
    .await?)
}

/// A page, its total, an empty offset page, search, the detail read and the
/// owner filter all describe the same visible candidate set: an object-scoped
/// deny hides one row from every view, a labelled class-level typed allow admits
/// the whole class, another class's grant admits nothing, and no grant at all is
/// refused instead of answered with an empty collection.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_type_read_scope_page_search_count_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_type", 8).await?;
    let pool = harness.state.db_pool.clone();

    let alpha = create_type(
        &harness.app,
        &harness.cookie,
        &format!("ct-alpha-{}", unique_suffix()),
    )
    .await?;
    let beta = create_type(
        &harness.app,
        &harness.cookie,
        &format!("ct-beta-{}", unique_suffix()),
    )
    .await?;
    let gamma = create_type(
        &harness.app,
        &harness.cookie,
        &format!("ct-gamma-{}", unique_suffix()),
    )
    .await?;
    let denied = create_type(
        &harness.app,
        &harness.cookie,
        &format!("ct-denied-{}", unique_suffix()),
    )
    .await?;
    let denied_slug: String =
        sqlx::query_scalar("SELECT slug FROM circuits_circuittype WHERE id = $1")
            .bind(denied)
            .fetch_one(&pool)
            .await?;
    let owner = seed_owner(&pool, "pip368-circuit-type").await?;
    sqlx::query("UPDATE circuits_circuittype SET owner_id = $2 WHERE id = $1")
        .bind(beta)
        .bind(owner)
        .execute(&pool)
        .await?;
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM circuits_circuittype")
        .fetch_one(&pool)
        .await?;

    // The public writer refuses a typed `circuits.circuittype` policy: the class
    // is derived coarse, so the typed fixtures below are seeded directly.
    let (user, username) = seed_restricted_user(&pool, "pip368-circuit-type-read").await?;
    let refused = create_policy(
        &harness.app,
        &harness.cookie,
        &json!({
            "name": format!("pip368 circuit type typed authoring {user}"),
            "effect": "deny",
            "actions": ["READ"],
            "resource_types": ["inventory"],
            "constraints": {"attributes": {"object_type": CIRCUIT_TYPE_TOKEN}},
            "subjects": [format!("user:{user}")],
            "resources": [],
            "enabled": true
        }),
    )
    .await?;
    assert!(
        !refused.is_success(),
        "an object_type-discriminated circuits.circuittype policy is not publicly authorable: {refused}"
    );
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(user, &format!("pip368 circuit type read {user}"), &["READ"]),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 circuit type row deny {user}"),
            "deny",
            "READ",
            denied,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let expected_visible = (db_total - 1) as u64;
    let page = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{CIRCUIT_TYPES}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored type except the denied row is visible"
    );
    assert!(item_ids(&page).contains(&alpha.to_string()));
    assert!(item_ids(&page).contains(&beta.to_string()));
    assert!(item_ids(&page).contains(&gamma.to_string()));
    assert!(!item_ids(&page).contains(&denied.to_string()));

    let searched = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{CIRCUIT_TYPES}?search={denied_slug}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&searched), 0, "the denied row must not match search");

    let empty_offset = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{CIRCUIT_TYPES}?limit=1&offset=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    let (status, _) = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{CIRCUIT_TYPES}/{denied}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a hidden row reads as missing"
    );
    let (status, detail) = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{CIRCUIT_TYPES}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a visible single object is readable"
    );
    assert_eq!(detail["id"], json!(alpha.to_string()));

    // The plain resource-level read grant alone reads one object: this is the
    // public single-object allow control, distinct from the typed class fixture
    // below and carrying no object-scoped rule.
    let (object_user, object_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-object").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            object_user,
            &format!("pip368 circuit type object read {object_user}"),
            &["READ"],
        ),
    )
    .await?;
    let object_cookie = login(&harness.app, &object_username).await?;
    let (status, single) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{CIRCUIT_TYPES}/{gamma}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a plain read grant reads one object"
    );
    assert_eq!(single["id"], json!(gamma.to_string()));

    // A real object-scoped grant: READ on `inventory:<one id>` with no
    // resource-level read. That object's detail is allowed, the collection
    // renders exactly that row, and any other object reads as missing.
    let (scoped_user, scoped_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-scoped").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            scoped_user,
            &format!("pip368 circuit type object scope {scoped_user}"),
            "allow",
            "READ",
            gamma,
        ),
    )
    .await?;
    let scoped_cookie = login(&harness.app, &scoped_username).await?;
    let (status, scoped_detail) = request(
        &harness.app,
        &scoped_cookie,
        "GET",
        &format!("{CIRCUIT_TYPES}/{gamma}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an object-scoped read grant reads its object: {scoped_detail}"
    );
    assert_eq!(scoped_detail["id"], json!(gamma.to_string()));
    let scoped_page = request(
        &harness.app,
        &scoped_cookie,
        "GET",
        &format!("{CIRCUIT_TYPES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(scoped_page.0, StatusCode::OK, "the scoped collection read");
    assert_eq!(
        total(&scoped_page.1),
        1,
        "an object-scoped grant renders exactly its object"
    );
    assert_eq!(item_ids(&scoped_page.1), vec![gamma.to_string()]);
    let (status, _) = request(
        &harness.app,
        &scoped_cookie,
        "GET",
        &format!("{CIRCUIT_TYPES}/{beta}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an object outside the grant reads as missing"
    );

    // The real stored owner column filters the collection (no owner label is
    // synthesized: only the `owner_id` the row already holds).
    let owned = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{CIRCUIT_TYPES}?owner_id={owner}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&owned), 1, "the owner filter selects the owned row");
    assert_eq!(item_ids(&owned), vec![beta.to_string()]);

    // Class scope: a typed READ allow for this object_type, with no resource-level
    // Inventory read, admits every circuit type.
    let (class_user, class_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-class").await?;
    typed_policy(
        &pool,
        class_user,
        &format!("pip368 circuit type class read {class_user}"),
        "allow",
        "READ",
        CIRCUIT_TYPE_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = request(
        &harness.app,
        &class_cookie,
        "GET",
        &format!("{CIRCUIT_TYPES}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );

    // Class mismatch: a typed READ allow for another class admits no row here.
    let (other_user, other_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-other").await?;
    typed_policy(
        &pool,
        other_user,
        &format!("pip368 circuit type other class read {other_user}"),
        "allow",
        "READ",
        "dcim.site",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = request(
        &harness.app,
        &other_cookie,
        "GET",
        &format!("{CIRCUIT_TYPES}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no circuit type"
    );
    assert!(item_ids(&other_page).is_empty());

    // No applicable grant at all is refused, not rendered as an empty page.
    let (none_user, none_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-none").await?;
    let _ = none_user;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(&harness.app, &none_cookie, "GET", CIRCUIT_TYPES, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no read grant is refused");
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{CIRCUIT_TYPES}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the detail read is refused by the same decision"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is decided on the candidate row. The class is a coarse public type, so
/// a plain resource-level Create grant authorizes it; an object-scoped Create
/// allow alone also suffices; an object-scoped deny refuses even beside a
/// resource-level allow; and a caller with no Create grant stores nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_type_create_is_conditional_on_create_authority() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_type", 8).await?;
    let pool = harness.state.db_pool.clone();

    // The coarse public positive: a resource-level Inventory Create grant is the
    // canonical authority for a type the classifier derives coarse.
    let (public_user, public_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-public").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            public_user,
            &format!("pip368 circuit type public create {public_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    let public_cookie = login(&harness.app, &public_username).await?;
    let name = format!("ct-conditional-{}", unique_suffix());
    let (status, created) = request(
        &harness.app,
        &public_cookie,
        "POST",
        CIRCUIT_TYPES,
        Some(json!({"name": name, "slug": name})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "coarse public create status");
    assert_eq!(created["name"], json!(name));
    assert_eq!(
        created["owner_id"],
        Value::Null,
        "the route pins the owner to None"
    );
    // `color` and `description` are NOT NULL without a schema default, so an
    // omitted value is stored and echoed as the empty string.
    assert_eq!(created["color"], json!(""));
    assert_eq!(created["description"], json!(""));
    let stored: (String, String) =
        sqlx::query_as("SELECT color, description FROM circuits_circuittype WHERE id = $1")
            .bind(Uuid::parse_str(
                created["id"].as_str().ok_or("created id")?,
            )?)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored,
        (String::new(), String::new()),
        "an omitted color/description is stored as the empty string"
    );

    // The object-scoped allow alone, with no resource-level Create.
    let (typed_user, typed_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-create").await?;
    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 circuit type conditional create {typed_user}"),
        "allow",
        "CREATE",
        CIRCUIT_TYPE_TOKEN,
    )
    .await?;
    let typed_cookie = login(&harness.app, &typed_username).await?;
    let typed_name = format!("ct-typed-{}", unique_suffix());
    let (status, body) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        CIRCUIT_TYPES,
        Some(json!({"name": typed_name, "slug": typed_name, "color": "112233"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "typed create status");
    assert_eq!(body["color"], json!("112233"));
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuittype WHERE slug = $1")
            .bind(&typed_name)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 1, "a typed create persists the row");

    // A duplicate name is the canonical classified conflict, not a server error.
    let (status, duplicate_body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        CIRCUIT_TYPES,
        Some(json!({"name": typed_name, "slug": format!("{typed_name}-dupe")})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a duplicate name is a conflict: {duplicate_body}"
    );
    assert_eq!(duplicate_body["code"], json!("CONFLICT"));

    // An object-scoped deny refuses the write even beside a resource-level allow.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-create-deny").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            &format!("pip368 circuit type coarse create {denied_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        &format!("pip368 circuit type create deny {denied_user}"),
        "deny",
        "CREATE",
        CIRCUIT_TYPE_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused = format!("ct-create-denied-{}", unique_suffix());
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        CIRCUIT_TYPES,
        Some(json!({"name": refused, "slug": refused})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed create deny status");
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuittype WHERE slug = $1")
            .bind(&refused)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "a refused create persists nothing");

    // No Create grant at all: a read-only caller is refused and stores nothing.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-create-none").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            reader_user,
            &format!("pip368 circuit type create none read {reader_user}"),
            &["READ"],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let unprivileged = format!("ct-create-none-{}", unique_suffix());
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        CIRCUIT_TYPES,
        Some(json!({"name": unprivileged, "slug": unprivileged})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Create authority status");
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuittype WHERE slug = $1")
            .bind(&unprivileged)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "a caller without Create stores nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the stored/candidate row: object-scoped
/// denies leave the row untouched, while a mutation-only update (no standalone
/// READ) returns the stored row with its real tag UUID, owner, comments, import
/// metadata and custom-field document intact. An omitted or explicitly null
/// column keeps its stored value; a first delete of an authorized absent id
/// keeps the original zero-row 204.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_type_update_and_delete_authority_keeps_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let type_id = create_type(
        &harness.app,
        &harness.cookie,
        &format!("ct-mutate-{}", unique_suffix()),
    )
    .await?;
    let deletable = create_type(
        &harness.app,
        &harness.cookie,
        &format!("ct-deletable-{}", unique_suffix()),
    )
    .await?;
    let tag = seed_tag(&pool, "pip368-circuit-type").await?;
    let owner = seed_owner(&pool, "pip368-circuit-type").await?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    sqlx::query(
        "UPDATE circuits_circuittype \
         SET tags = $2, owner_id = $3, external_id = $4, piping_synced_at = $5, \
             comments = 'imported comment', \
             custom_field_data = $6 \
         WHERE id = $1",
    )
    .bind(type_id)
    .bind(vec![tag.to_string()])
    .bind(owner)
    .bind(4242_i64)
    .bind(piping_synced_at)
    // A stored key with no current definition: import metadata this route never
    // understood, which a payload write must not discard.
    .bind(json!({"ct_note": "kept", "retired_import_key": {"keep": true}}))
    .execute(&pool)
    .await?;
    let original: (String, String, String) =
        sqlx::query_as("SELECT slug, color, description FROM circuits_circuittype WHERE id = $1")
            .bind(type_id)
            .fetch_one(&pool)
            .await?;

    // The denied caller holds a broad Inventory UPDATE/DELETE allow; every
    // refusal below is the object-scoped deny.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-denied").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            &format!("pip368 circuit type denied broad {denied_user}"),
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        &format!("pip368 circuit type update deny {denied_user}"),
        "deny",
        "UPDATE",
        CIRCUIT_TYPE_TOKEN,
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            denied_user,
            &format!("pip368 circuit type delete deny {denied_user}"),
            "deny",
            "DELETE",
            deletable,
        ),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;

    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "PUT",
        &format!("{CIRCUIT_TYPES}/{type_id}"),
        Some(json!({"name": "ct-renamed-denied", "slug": "ct-renamed-denied"})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let after_deny: (String, String, String) =
        sqlx::query_as("SELECT slug, color, description FROM circuits_circuittype WHERE id = $1")
            .bind(type_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        after_deny, original,
        "a denied update must not change the row"
    );

    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "DELETE",
        &format!("{CIRCUIT_TYPES}/{deletable}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "scoped delete deny status");
    let still_there: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuittype WHERE id = $1")
            .bind(deletable)
            .fetch_one(&pool)
            .await?;
    assert_eq!(still_there, 1, "a denied delete must keep the row");

    // Mutation-only authority: typed UPDATE and DELETE allows, no standalone
    // READ grant for the caller.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-allowed").await?;
    typed_policy(
        &pool,
        allowed_user,
        &format!("pip368 circuit type update allow {allowed_user}"),
        "allow",
        "UPDATE",
        CIRCUIT_TYPE_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        allowed_user,
        &format!("pip368 circuit type delete allow {allowed_user}"),
        "allow",
        "DELETE",
        CIRCUIT_TYPE_TOKEN,
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;

    let new_slug = format!("ct-renamed-{}", unique_suffix());
    // No custom_fields in this payload: the stored map must not be rewritten.
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{CIRCUIT_TYPES}/{type_id}"),
        Some(json!({
            "name": "ct-renamed",
            "slug": new_slug,
            "color": "00ff00",
            "description": "changed"
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "mutation-only update status: {body}"
    );
    assert_eq!(body["slug"], json!(new_slug));
    assert_eq!(body["color"], json!("00ff00"));
    assert_eq!(body["description"], json!("changed"));
    assert_eq!(
        body["owner_id"],
        json!(owner.to_string()),
        "the stored response carries the preserved owner"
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
         FROM circuits_circuittype WHERE id = $1",
    )
    .bind(type_id)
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
        custom_fields,
        json!({"ct_note": "kept", "retired_import_key": {"keep": true}}),
        "a payload without custom fields must not rewrite the stored column"
    );

    // An omitted slug keeps the stored slug instead of being regenerated, and an
    // omitted or explicitly null column keeps its stored value.
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{CIRCUIT_TYPES}/{type_id}"),
        Some(json!({"name": "ct-renamed-again"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "omitted column update status: {body}"
    );
    assert_eq!(body["slug"], json!(new_slug), "omitted slug is unchanged");
    assert_eq!(body["color"], json!("00ff00"), "omitted color is unchanged");
    assert_eq!(
        body["description"],
        json!("changed"),
        "omitted description is unchanged"
    );
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{CIRCUIT_TYPES}/{type_id}"),
        Some(json!({"description": null, "color": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "null column update status: {body}");
    assert_eq!(
        body["description"],
        json!("changed"),
        "an explicit null description keeps the stored value"
    );
    assert_eq!(
        body["color"],
        json!("00ff00"),
        "an explicit null color keeps the stored value"
    );

    // Mutation-only delete, then the preserved zero-row 204 for the same absent
    // id (delete authority is decided on the requested identity).
    let (status, _) = request(
        &harness.app,
        &allowed_cookie,
        "DELETE",
        &format!("{CIRCUIT_TYPES}/{deletable}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "allowed delete status");
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuittype WHERE id = $1")
            .bind(deletable)
            .fetch_one(&pool)
            .await?;
    assert_eq!(remaining, 0, "allowed delete removes the row");
    let (status, _) = request(
        &harness.app,
        &allowed_cookie,
        "DELETE",
        &format!("{CIRCUIT_TYPES}/{deletable}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "an authorized absent id keeps the original zero-row 204"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The canonical custom-field service owns validation, secret routing and the
/// masked view. The subject scope is created through the production definition
/// service for `circuits.circuittype`; every outward path masks, an unknown key
/// is rejected, an absent payload keeps the stored document, the secret value
/// never enters the JSONB column, and a stale merge base is refused under the
/// row lock after the object decision.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_type_custom_fields_validate_mask_and_conserve() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let secret_field = format!("ct_secret_{suffix}");
    let note_field = format!("ct_note_{suffix}");
    create_circuit_type_field(&harness, &secret_field, true, false).await?;
    create_circuit_type_field(&harness, &note_field, false, false).await?;
    let definitions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM custom_field d \
         JOIN custom_field_object_type o ON o.custom_field_id = d.id \
         JOIN inventory_content_type c ON c.id = o.content_type_id \
         WHERE c.app_label = 'circuits' AND c.model = 'circuittype' AND d.is_secret",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        definitions, 1,
        "the circuit-type secret definition is a real registered scope"
    );

    // Create through the production path: the secret value is routed to the
    // secrets context, the plain value stays in the JSONB document, and the
    // stored response carries the canonical masked view.
    let name = format!("ct-cf-{}", suffix);
    let mut payload_fields = Map::new();
    payload_fields.insert(secret_field.clone(), json!("ct-secret-cleartext"));
    payload_fields.insert(note_field.clone(), json!("v1"));
    let (status, created) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        CIRCUIT_TYPES,
        Some(json!({"name": name, "slug": name, "custom_fields": payload_fields})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "custom-field create: {created}"
    );
    let id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    assert_eq!(
        created["custom_fields"][&secret_field],
        json!("****"),
        "the create response masks the secret"
    );
    assert_eq!(created["custom_fields"][&note_field], json!("v1"));
    let stored = stored_custom_fields(&pool, id).await?;
    assert_eq!(stored[&note_field], json!("v1"));
    assert!(
        stored.get(&secret_field).is_none(),
        "the secret value never enters the JSONB column"
    );
    assert!(
        !stored.to_string().contains("ct-secret-cleartext"),
        "no cleartext is persisted"
    );
    assert_eq!(
        secret_bindings(&pool, id, &secret_field).await?,
        1,
        "one real managed secret binding exists"
    );

    // A stored key with no current definition must survive every custom-field
    // write that does not name it.
    sqlx::query(
        "UPDATE circuits_circuittype \
         SET custom_field_data = custom_field_data || $2::jsonb WHERE id = $1",
    )
    .bind(id)
    .bind(json!({"retired_import_key": {"keep": true}}))
    .execute(&pool)
    .await?;

    let mut explicit = Map::new();
    explicit.insert(note_field.clone(), json!("v2"));
    let (status, body) = request(
        &harness.app,
        &harness.cookie,
        "PUT",
        &format!("{CIRCUIT_TYPES}/{id}"),
        Some(json!({"custom_fields": explicit})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "explicit custom-field update: {body}"
    );
    assert_eq!(body["custom_fields"][&note_field], json!("v2"));
    assert_eq!(body["custom_fields"][&secret_field], json!("****"));
    let stored = stored_custom_fields(&pool, id).await?;
    assert_eq!(
        stored[&note_field],
        json!("v2"),
        "the explicit value stored"
    );
    assert_eq!(
        stored["retired_import_key"],
        json!({"keep": true}),
        "an unknown stored key survives a canonical custom-field write"
    );
    assert_eq!(
        secret_bindings(&pool, id, &secret_field).await?,
        1,
        "the secret reference is unchanged by a payload that does not name it"
    );

    // The batched page mask is the same canonical view as the single object.
    let page = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{CIRCUIT_TYPES}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        item(&page, id)["custom_fields"][&secret_field],
        json!("****"),
        "the list page carries the batched masked view"
    );
    assert_eq!(
        item(&page, id)["custom_fields"][&note_field],
        json!("v2"),
        "the list page carries the plain value"
    );

    // The single-object read masks the same secret field and never renders the
    // stored cleartext.
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{CIRCUIT_TYPES}/{id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the masked detail read");
    assert_eq!(
        detail["custom_fields"][&secret_field],
        json!("****"),
        "the detail read masks the secret field"
    );
    assert!(
        !detail.to_string().contains("ct-secret-cleartext"),
        "the detail body carries no cleartext secret: {detail}"
    );

    // An unknown incoming key is rejected by the canonical validator and the row
    // keeps its document.
    let before_reject = stored_custom_fields(&pool, id).await?;
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "PUT",
        &format!("{CIRCUIT_TYPES}/{id}"),
        Some(json!({"custom_fields": {"ct_not_a_field": "x"}})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an unknown custom-field key is a validation error"
    );
    assert_eq!(
        stored_custom_fields(&pool, id).await?,
        before_reject,
        "a rejected payload leaves the stored document untouched"
    );

    // The same invalid payload from a caller without Update authority is
    // refused by the object decision, never by the merge: the validation now
    // runs inside the authorized transaction, so no stored state can be probed.
    let (probe_user, probe_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-cf-probe").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            probe_user,
            &format!("pip368 circuit type cf probe read {probe_user}"),
            &["READ"],
        ),
    )
    .await?;
    let probe_cookie = login(&harness.app, &probe_username).await?;
    let (status, probe_body) = request(
        &harness.app,
        &probe_cookie,
        "PUT",
        &format!("{CIRCUIT_TYPES}/{id}"),
        Some(json!({"custom_fields": {"ct_not_a_field": "x"}})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unauthorized invalid custom-field payload is refused by authority: {probe_body}"
    );
    assert_eq!(
        stored_custom_fields(&pool, id).await?,
        before_reject,
        "the unauthorized payload writes nothing"
    );

    // A payload without custom fields never rewrites the column.
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "PUT",
        &format!("{CIRCUIT_TYPES}/{id}"),
        Some(json!({"color": "abcdef"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        stored_custom_fields(&pool, id).await?,
        before_reject,
        "a payload without custom fields keeps the stored document byte for byte"
    );

    // The merge runs inside the write transaction against the locked document,
    // so an unauthorized caller never reaches the stored-state-dependent
    // validation: a payload whose validation would fail (an unknown key) still
    // answers Forbidden with the canonical authorizer, and nothing is written.
    let merge = TestCustomFieldMerge {
        state: &harness.state,
    };
    let before_deny = stored_custom_fields(&pool, id).await?;
    let mut denied_fields = Map::new();
    denied_fields.insert("ct_not_a_field".to_string(), json!("x"));
    let denied_changes = UpdateCircuitType {
        name: Some("ct-denied-merge".to_string()),
        ..UpdateCircuitType::default()
    };
    let denied = harness
        .state
        .repositories
        .circuit_types
        .update(
            id,
            &denied_changes,
            Some(Value::Object(denied_fields)),
            &merge,
            &mut DenyAuthorizer,
        )
        .await;
    assert!(
        matches!(&denied, Err(AppError::Forbidden(_))),
        "the object decision precedes the stored-document validation: {denied:?}"
    );
    assert_eq!(
        stored_custom_fields(&pool, id).await?,
        before_deny,
        "a refused merge leaves the stored document untouched"
    );

    // A concurrent writer changes a stored key before this request runs: the
    // merge is taken from the locked document, so the payload's own key is
    // written while the concurrent key and the unknown import key survive, with
    // no stale-base refusal.
    sqlx::query(
        "UPDATE circuits_circuittype SET custom_field_data = custom_field_data || $2::jsonb \
         WHERE id = $1",
    )
    .bind(id)
    .bind(json!({&note_field: "concurrent"}))
    .execute(&pool)
    .await?;
    let merged_changes = UpdateCircuitType {
        name: Some("ct-merged".to_string()),
        ..UpdateCircuitType::default()
    };
    harness
        .state
        .repositories
        .circuit_types
        .update(
            id,
            &merged_changes,
            Some(json!({&note_field: "v3"})),
            &merge,
            &mut PermitAuthorizer,
        )
        .await?
        .ok_or("the merged update must return the stored row")?;
    let stored = stored_custom_fields(&pool, id).await?;
    assert_eq!(
        stored[&note_field],
        json!("v3"),
        "the payload's own value is written"
    );
    assert_eq!(
        stored["retired_import_key"],
        json!({"keep": true}),
        "the unknown stored key survives the locked merge"
    );
    assert_eq!(
        secret_bindings(&pool, id, &secret_field).await?,
        1,
        "the secret reference is untouched by a payload that does not name it"
    );

    // An explicit blank value is the clear intent for that present field only.
    let mut clear = Map::new();
    clear.insert(secret_field.clone(), json!(""));
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "PUT",
        &format!("{CIRCUIT_TYPES}/{id}"),
        Some(json!({"custom_fields": clear})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "secret clear status");
    assert_eq!(
        secret_bindings(&pool, id, &secret_field).await?,
        0,
        "the named blank secret clears its binding"
    );
    assert_eq!(
        stored_custom_fields(&pool, id).await?[&note_field],
        json!("v3"),
        "the unnamed plain value is kept"
    );

    // The canonical validator owns required enforcement: a required definition
    // refuses a create that omits it and stores nothing.
    let required_field = format!("ct_required_{suffix}");
    create_circuit_type_field(&harness, &required_field, false, true).await?;
    let missing = format!("ct-cf-required-{}", unique_suffix());
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        CIRCUIT_TYPES,
        Some(json!({"name": missing, "slug": missing})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a required custom field is enforced by the canonical validator"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuittype WHERE slug = $1")
            .bind(&missing)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "a refused create persists nothing");

    // The same required definition refuses a bulk item that omits it: the
    // canonical validator owns the rule on every create path.
    let bulk_missing = format!("ct-cf-bulk-required-{}", unique_suffix());
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{CIRCUIT_TYPES}/bulk"),
        Some(json!({"items": [{"name": bulk_missing, "slug": bulk_missing}]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a bulk item missing a required field is refused by the same validator"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuittype WHERE slug = $1")
            .bind(&bulk_missing)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "a refused bulk item persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The update route hands the custom-field payload to the writer, which takes
/// the row lock and the `Update` decision before borrowing the custom-field
/// service for the stored-document merge. Only a payload that actually writes
/// custom fields is validated, and that validation depends on the stored
/// document through required-field completeness: an unauthorized caller must not
/// be able to read that state out of a validation error.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_type_update_refuses_unauthorized_before_stored_state_validation() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let type_id = create_type(
        &harness.app,
        &harness.cookie,
        &format!("ct-oracle-{}", unique_suffix()),
    )
    .await?;
    // Two real definitions on the circuit-type scope: a plain value the payload
    // can send, and a required one created after the row exists so the stored
    // document does not satisfy it.
    let suffix = unique_suffix();
    let plain = format!("ct_probe_{suffix}");
    let required = format!("ct_required_{suffix}");
    create_circuit_type_field(&harness, &plain, false, false).await?;
    create_circuit_type_field(&harness, &required, false, true).await?;
    let original_name: String =
        sqlx::query_scalar("SELECT name FROM circuits_circuittype WHERE id = $1")
            .bind(type_id)
            .fetch_one(&pool)
            .await?;
    let mut probe_fields = Map::new();
    probe_fields.insert(plain.clone(), json!("x"));

    // A caller with read authority and no Update authority.
    let (probe_user, probe_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-oracle").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            probe_user,
            &format!("pip368 circuit type oracle read {probe_user}"),
            &["READ"],
        ),
    )
    .await?;
    let probe_cookie = login(&harness.app, &probe_username).await?;
    let (status, body) = request(
        &harness.app,
        &probe_cookie,
        "PUT",
        &format!("{CIRCUIT_TYPES}/{type_id}"),
        Some(json!({"name": "ct-oracle-renamed", "custom_fields": probe_fields})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unauthorized custom-field update is refused before the stored-state validation: {body}"
    );
    let stored_name: String =
        sqlx::query_scalar("SELECT name FROM circuits_circuittype WHERE id = $1")
            .bind(type_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_name, original_name,
        "the refused update changes nothing"
    );

    // Authorized control: the same payload reaches the canonical validator,
    // whose required-field decision depends on the stored document, and a
    // complete payload succeeds.
    let (writer_user, writer_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-oracle-writer").await?;
    typed_policy(
        &pool,
        writer_user,
        &format!("pip368 circuit type oracle update {writer_user}"),
        "allow",
        "UPDATE",
        CIRCUIT_TYPE_TOKEN,
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_username).await?;
    let (status, body) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{CIRCUIT_TYPES}/{type_id}"),
        Some(json!({"name": "ct-oracle-renamed", "custom_fields": probe_fields})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the authorized caller sees the canonical required-field validation: {body}"
    );
    let mut fields = probe_fields.clone();
    fields.insert(required.clone(), json!("set"));
    let (status, body) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{CIRCUIT_TYPES}/{type_id}"),
        Some(json!({"name": "ct-oracle-renamed", "custom_fields": fields})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the authorized update with the required value succeeds: {body}"
    );
    assert_eq!(body["custom_fields"][&required], json!("set"));
    assert_eq!(body["custom_fields"][&plain], json!("x"));
    assert_eq!(
        stored_custom_fields(&pool, type_id).await?[&required],
        json!("set"),
        "the required value is stored"
    );

    // A payload without custom fields writes no custom-field data, so it is not
    // held back by a stored document that predates the required definition.
    let (status, body) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{CIRCUIT_TYPES}/{type_id}"),
        Some(json!({"color": "123456"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a scalar-only update is not blocked by stored custom-field state: {body}"
    );
    assert_eq!(body["color"], json!("123456"));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Bulk keeps the canonical per-item savepoint contract: every candidate is
/// decided before the first insert, a SQL conflict stays a per-item error beside
/// a persisted sibling, a policy refusal rolls the whole batch back, and a
/// failed item never leaves an orphaned secret binding behind.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_type_bulk_reports_authority_conflict_and_validation() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let secret_field = format!("ct_bulk_secret_{suffix}");
    create_circuit_type_field(&harness, &secret_field, true, false).await?;

    let duplicate = format!("ct-bulk-duplicate-{suffix}");
    create_type(&harness.app, &harness.cookie, &duplicate).await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-circuit-type-bulk").await?;
    typed_policy(
        &pool,
        user,
        &format!("pip368 circuit type bulk create {user}"),
        "allow",
        "CREATE",
        CIRCUIT_TYPE_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let valid = format!("ct-bulk-valid-{suffix}");
    let mut valid_fields = Map::new();
    valid_fields.insert(secret_field.clone(), json!("ct-bulk-cleartext"));
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{CIRCUIT_TYPES}/bulk"),
        Some(json!({"items": [
            {"name": valid, "slug": valid, "custom_fields": valid_fields},
            {"name": duplicate, "slug": duplicate},
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk envelope status: {body}");
    let created = body["created"].as_array().cloned().unwrap_or_default();
    assert_eq!(created.len(), 1, "the valid item is created: {body}");
    assert_eq!(
        created[0]["custom_fields"][&secret_field],
        json!("****"),
        "the created item carries the masked view"
    );
    let created_id = Uuid::parse_str(created[0]["id"].as_str().ok_or("created id")?)?;
    let errors = body["errors"].as_array().cloned().unwrap_or_default();
    assert_eq!(errors.len(), 1, "the duplicate is one item error: {body}");
    let duplicate_error = errors[0].as_str().unwrap_or_default();
    assert!(
        duplicate_error.contains("already exists") && duplicate_error.contains(&duplicate),
        "the conflict is reported per item: {duplicate_error}"
    );
    assert_eq!(
        secret_bindings(&pool, created_id, &secret_field).await?,
        1,
        "the created item owns its secret binding"
    );
    let orphaned: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding \
         WHERE consumer_type = $1 AND field_key = $2 AND consumer_id <> $3",
    )
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&secret_field)
    .bind(created_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        orphaned, 0,
        "a rolled-back item leaves no secret binding behind"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM circuits_circuittype WHERE name = $1")
        .bind(&duplicate)
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 1, "the conflicting item inserts no second row");

    // A caller with no Create authority: the whole batch is rolled back and no
    // binding is created for any candidate.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-bulk-denied").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            &format!("pip368 circuit type bulk read only {denied_user}"),
            &["READ"],
        ),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let denied_field = format!("ct_bulk_denied_{suffix}");
    create_circuit_type_field(&harness, &denied_field, true, false).await?;
    let refused_a = format!("ct-bulk-refused-a-{suffix}");
    let refused_b = format!("ct-bulk-refused-b-{suffix}");
    let mut denied_fields = Map::new();
    denied_fields.insert(denied_field.clone(), json!("ct-bulk-denied-cleartext"));
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        &format!("{CIRCUIT_TYPES}/bulk"),
        Some(json!({"items": [
            {"name": refused_a, "slug": refused_a, "custom_fields": denied_fields},
            {"name": refused_b, "slug": refused_b},
        ]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a refused batch is a request error"
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuittype WHERE slug = ANY($1)")
            .bind(vec![refused_a.clone(), refused_b.clone()])
            .fetch_one(&pool)
            .await?;
    assert_eq!(rows, 0, "a refused batch persists no partial row");
    let bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding WHERE consumer_type = $1 AND field_key = $2",
    )
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&denied_field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(bindings, 0, "a refused batch leaves no secret binding");

    // A payload validation failure is a request error and nothing is persisted.
    let invalid = format!("ct-bulk-invalid-{suffix}");
    let (status, _) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{CIRCUIT_TYPES}/bulk"),
        Some(json!({"items": [
            {"name": "   ", "slug": invalid},
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "bulk validation status");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM circuits_circuittype WHERE slug = $1")
        .bind(&invalid)
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 0, "a rejected bulk persists nothing");

    // Deleting the created row detaches its own secret binding through the
    // canonical delete guard: the committed item leaves no orphan behind, and the
    // field-managed secret is retired with its last usage.
    let secret_id: Uuid = sqlx::query_scalar(
        "SELECT secret_id FROM secret_usage_binding \
         WHERE consumer_type = $1 AND consumer_id = $2 AND field_key = $3",
    )
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(created_id)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{CIRCUIT_TYPES}/{created_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "delete of the created row");
    assert_eq!(
        secret_bindings(&pool, created_id, &secret_field).await?,
        0,
        "the delete detaches the row's own secret binding"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM circuits_circuittype WHERE id = $1")
        .bind(created_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 0, "the created row is removed");
    let retained_variable: i64 =
        sqlx::query_scalar("SELECT count(*) FROM secrets_variable WHERE id = $1")
            .bind(secret_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        retained_variable, 0,
        "the field-managed secret is retired with its last usage, leaving no orphan ciphertext"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Delete is decided on the requested identity and then through the shared FK
/// guard: a real inbound `circuits_circuit.type_id` blocks it without detaching
/// or cascading anything, the blocker identity is projected only to a caller
/// that may read the circuit, and an unreferenced type is removed.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_type_delete_blocked_by_inbound_circuit() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_type", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let type_name = format!("ct-inbound-{suffix}");
    let type_id = create_type(&harness.app, &harness.cookie, &type_name).await?;

    // A real provider and a real circuit through the canonical routes: the FK
    // target is a stored row, never a fabricated UUID.
    let provider_name = format!("ct-provider-{suffix}");
    let (status, provider) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        PROVIDERS,
        Some(json!({"name": provider_name, "slug": provider_name})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "provider create: {provider}");
    let provider_id = provider["id"].as_str().ok_or("provider id")?.to_string();
    let cid = format!("ct-cid-{suffix}");
    let (status, circuit) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        CIRCUITS,
        Some(json!({
            "cid": cid,
            "provider_id": provider_id,
            "type_id": type_id.to_string()
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "circuit create: {circuit}");
    let circuit_id = Uuid::parse_str(circuit["id"].as_str().ok_or("circuit id")?)?;

    // A caller with Delete authority and no READ: the guard's block is refused
    // privately, without naming the referencing circuit.
    let (private_user, private_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-del-private").await?;
    typed_policy(
        &pool,
        private_user,
        &format!("pip368 circuit type delete private {private_user}"),
        "allow",
        "DELETE",
        CIRCUIT_TYPE_TOKEN,
    )
    .await?;
    let private_cookie = login(&harness.app, &private_username).await?;
    let (status, body) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{CIRCUIT_TYPES}/{type_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "a referenced type is blocked");
    assert_eq!(body["code"], json!("CONFLICT"), "private refusal: {body}");
    assert!(
        body["details"].is_null(),
        "the private refusal carries no blocker projection: {body}"
    );
    assert!(
        !body.to_string().contains(&circuit_id.to_string()) && !body.to_string().contains(&cid),
        "the refusal must not expose the referencing circuit: {body}"
    );

    // A caller that may also read the circuit sees the structured blocker.
    let (status, body) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{CIRCUIT_TYPES}/{type_id}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "readable blocker status: {body}"
    );
    assert_eq!(body["code"], json!("DELETE_BLOCKED"));
    assert_eq!(body["details"]["total_count"], json!(1));
    assert_eq!(
        body["details"]["blockers"][0]["table"],
        json!("circuits_circuit")
    );
    assert_eq!(
        body["details"]["blockers"][0]["examples"][0]["id"],
        json!(circuit_id.to_string()),
        "the readable blocker names the circuit that holds the type: {body}"
    );

    // The database anchor: the type and the circuit keep their link.
    let retained: (i64, Option<Uuid>, String) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM circuits_circuittype WHERE id = $1), \
                (SELECT type_id FROM circuits_circuit WHERE id = $2), \
                (SELECT name FROM circuits_circuittype WHERE id = $1)",
    )
    .bind(type_id)
    .bind(circuit_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        retained,
        (1, Some(type_id), type_name.clone()),
        "a blocked delete keeps the type and an unchanged foreign key"
    );

    // Delete authority is decided on the requested identity: an unauthorized
    // caller is refused before the row lookup, an authorized caller keeps the
    // zero-row 204 for an absent id.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-circuit-type-del-none").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            reader_user,
            &format!("pip368 circuit type delete none read {reader_user}"),
            &["READ"],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let missing = Uuid::now_v7();
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{CIRCUIT_TYPES}/{missing}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "no Delete authority is refused before the row lookup"
    );
    let (status, _) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{CIRCUIT_TYPES}/{missing}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized missing id");

    // With the referencing circuit gone the same authorized delete succeeds.
    sqlx::query("DELETE FROM circuits_circuit WHERE id = $1")
        .bind(circuit_id)
        .execute(&pool)
        .await?;
    let (status, _) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{CIRCUIT_TYPES}/{type_id}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "the unreferenced type is removed"
    );
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuittype WHERE id = $1")
            .bind(type_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(remaining, 0, "the delete removed the type row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
