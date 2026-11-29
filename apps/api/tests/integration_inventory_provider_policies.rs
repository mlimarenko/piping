//! PIP-368: provider (circuit provider) reads are filtered by the caller's typed
//! Inventory row predicate, and every provider mutation is decided by the
//! canonical authorizer inside the repository's write transaction — no coarse
//! Inventory preflight stands in for a per-object decision.
//!
//! The route mount is `/api/v1/inventory/providers`. `circuits.provider` is a
//! registered coarse public type: the classifier derives its row across the
//! object-reference registry with no attribute keys and there is no explicit
//! policy row, so the typed `object_type` fixtures below are seeded directly and
//! labelled — that shape is not publicly authorable and the matrix is unchanged.
//!
//! The payload edits `name`, `slug`, `description` and `comments` only. The
//! `owner_id`, `tags`, the custom-field document and the import watermark
//! (`external_id`, `piping_synced_at`) are not in the request body and are
//! asserted unchanged. `description` and `comments` are `NOT NULL` without a
//! schema default, so the request DTO replaces them and an omitted value is
//! stored as the empty string. The response is the stored row read back inside
//! the write transaction with the canonical masked custom-field view, so a
//! created provider echoes `{}` rather than the old payload echo of `null`.
//! A duplicate name/slug is the canonical classified `409 Conflict`.
//!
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

const PROVIDERS: &str = "/api/v1/inventory/providers";
const PROVIDER_TOKEN: &str = "circuits.provider";
const CIRCUIT_TYPES: &str = "/api/v1/inventory/circuit-types";
const CIRCUITS: &str = "/api/v1/inventory/circuits";

/// The exact response surface: the payload columns plus the read-only identity
/// and the masked custom-field document. A provider carries no `owner_id`, no
/// `tags` and no derived `circuit_count` on this route.
const PROVIDER_KEYS: [&str; 6] = [
    "comments",
    "custom_fields",
    "description",
    "id",
    "name",
    "slug",
];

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

/// A typed policy seeded directly. Provider scoping is derived coarse, so the
/// public writer rejects an `object_type`-discriminated policy for it; the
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

/// One real custom-field definition scoped to the provider content type, created
/// through the production definition service: this is what proves the subject is
/// genuinely registered, never a claim derived from registry absence.
async fn create_provider_field(
    harness: &isolated_app::Harness,
    field: &str,
    is_secret: bool,
) -> TestResult {
    let pool = harness.state.db_pool.clone();
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'circuits' AND model = 'provider'",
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

/// Bind a managed secret to an existing provider through the canonical
/// custom-field writer and secrets owner — the same port the REST writers use.
/// The route itself has no custom-field payload, so this is fixture state on a
/// real stored row, not an invented write API.
async fn bind_provider_secret(
    state: &piping_backend::app::AppState,
    id: Uuid,
    field_name: &str,
) -> TestResult {
    let mut incoming = Map::new();
    incoming.insert(field_name.to_string(), json!("provider-secret-cleartext"));
    let outcome = state
        .services
        .custom_field_values
        .write_for_entity_token(PROVIDER_TOKEN, &incoming, Default::default())
        .await?;
    state
        .services
        .custom_field_values
        .apply_secret_intents(id, outcome.secret_intents)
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

async fn create_provider(app: &Router, cookie: &str, name: &str) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        PROVIDERS,
        Some(json!({"name": name, "slug": name})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("provider create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("provider id")?)?)
}

fn response_keys(body: &Value) -> Vec<String> {
    let mut keys: Vec<String> = body
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys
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

async fn provider_rows_named(pool: &sqlx::PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM circuits_provider WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

/// Reads are scoped by the caller's typed Inventory row predicate: a real
/// object-scoped `inventory:<id>` READ allow without any resource-level read
/// reads that one provider, a broad read keeps the class and a `deny` row
/// hides its own object, another class's typed grant admits nothing, and no
/// applicable grant is refused instead of rendered as an empty page.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn provider_read_scope_page_search_count_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_provider", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let alpha =
        create_provider(&harness.app, &harness.cookie, &format!("p-alpha-{suffix}")).await?;
    let beta = create_provider(&harness.app, &harness.cookie, &format!("p-beta-{suffix}")).await?;
    let gamma =
        create_provider(&harness.app, &harness.cookie, &format!("p-gamma-{suffix}")).await?;
    let denied =
        create_provider(&harness.app, &harness.cookie, &format!("p-denied-{suffix}")).await?;
    let denied_slug: String =
        sqlx::query_scalar("SELECT slug FROM circuits_provider WHERE id = $1")
            .bind(denied)
            .fetch_one(&pool)
            .await?;
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM circuits_provider")
        .fetch_one(&pool)
        .await?;

    // The public writer refuses a typed `circuits.provider` policy: the class is
    // derived coarse, so the typed fixtures below are seeded directly.
    let (user, username) = seed_restricted_user(&pool, "pip368-provider-read").await?;
    let refused = create_policy(
        &harness.app,
        &harness.cookie,
        &json!({
            "name": format!("pip368 provider typed authoring {user}"),
            "effect": "deny",
            "actions": ["READ"],
            "resource_types": ["inventory"],
            "constraints": {"attributes": {"object_type": PROVIDER_TOKEN}},
            "subjects": [format!("user:{user}")],
            "resources": [],
            "enabled": true
        }),
    )
    .await?;
    assert!(
        !refused.is_success(),
        "an object_type-discriminated circuits.provider policy is not publicly authorable: {refused}"
    );
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(user, &format!("pip368 provider read {user}"), &["READ"]),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 provider row deny {user}"),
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
        &format!("{PROVIDERS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored provider except the denied row is visible"
    );
    for visible in [alpha, beta, gamma] {
        assert!(item_ids(&page).contains(&visible.to_string()));
    }
    assert!(!item_ids(&page).contains(&denied.to_string()));
    let row = item(&page, alpha);
    assert_eq!(
        response_keys(&row),
        PROVIDER_KEYS.to_vec(),
        "the list row is exactly the provider DTO: {row}"
    );

    let searched = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{PROVIDERS}?search={denied_slug}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&searched), 0, "the denied row must not match search");

    let empty_offset = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{PROVIDERS}?limit=1&offset=100"),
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
        &format!("{PROVIDERS}/{denied}"),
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
        &format!("{PROVIDERS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a visible single object is readable"
    );
    assert_eq!(detail["id"], json!(alpha.to_string()));
    assert_eq!(
        response_keys(&detail),
        PROVIDER_KEYS.to_vec(),
        "the detail is exactly the provider DTO: {detail}"
    );

    // The true public single-object grant: READ on `inventory:<one id>` with no
    // resource-level read at all.
    let (object_user, object_username) =
        seed_restricted_user(&pool, "pip368-provider-object").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            object_user,
            &format!("pip368 provider object read {object_user}"),
            "allow",
            "READ",
            gamma,
        ),
    )
    .await?;
    let object_cookie = login(&harness.app, &object_username).await?;
    let (status, single) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{PROVIDERS}/{gamma}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an object-scoped read grant reads its object: {single}"
    );
    assert_eq!(single["id"], json!(gamma.to_string()));
    let object_page = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{PROVIDERS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(object_page.0, StatusCode::OK, "the scoped collection read");
    assert_eq!(
        total(&object_page.1),
        1,
        "an object-scoped grant renders exactly its object"
    );
    assert_eq!(item_ids(&object_page.1), vec![gamma.to_string()]);
    let (status, _) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{PROVIDERS}/{beta}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an object outside the grant reads as missing"
    );

    // Class scope: a typed READ allow for this object_type, with no resource-level
    // Inventory read, admits every provider.
    let (class_user, class_username) = seed_restricted_user(&pool, "pip368-provider-class").await?;
    typed_policy(
        &pool,
        class_user,
        &format!("pip368 provider class read {class_user}"),
        "allow",
        "READ",
        PROVIDER_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = request(
        &harness.app,
        &class_cookie,
        "GET",
        &format!("{PROVIDERS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );

    // Class mismatch: another class's typed read grant admits no provider row.
    let (other_user, other_username) = seed_restricted_user(&pool, "pip368-provider-other").await?;
    typed_policy(
        &pool,
        other_user,
        &format!("pip368 provider other class read {other_user}"),
        "allow",
        "READ",
        "circuits.circuittype",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = request(
        &harness.app,
        &other_cookie,
        "GET",
        &format!("{PROVIDERS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no provider"
    );

    // No applicable grant at all is refused, not rendered as an empty page.
    let (none_user, none_username) = seed_restricted_user(&pool, "pip368-provider-none").await?;
    let _ = none_user;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(&harness.app, &none_cookie, "GET", PROVIDERS, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no read grant is refused");
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{PROVIDERS}/{alpha}"),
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

/// Create is decided on the candidate row: a plain resource-level Create grant
/// and an object-scoped Create allow both suffice, an object-scoped deny refuses
/// beside a resource-level allow, a caller with no Create grant stores nothing,
/// and the response is the stored row with no other owner's columns written.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn provider_create_is_conditional_on_create_authority() -> TestResult {
    let harness = isolated_app::harness("pip368_provider", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (public_user, public_username) =
        seed_restricted_user(&pool, "pip368-provider-public").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            public_user,
            &format!("pip368 provider public create {public_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    let public_cookie = login(&harness.app, &public_username).await?;
    let name = format!("p-conditional-{suffix}");
    let (status, created) = request(
        &harness.app,
        &public_cookie,
        "POST",
        PROVIDERS,
        Some(json!({"name": name, "slug": name})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "coarse public create status");
    assert_eq!(created["name"], json!(name));
    assert_eq!(
        response_keys(&created),
        PROVIDER_KEYS.to_vec(),
        "the create response is exactly the provider DTO: {created}"
    );
    // `description` and `comments` are NOT NULL without a schema default, so the
    // request DTO replaces them and an omitted value is stored as the empty
    // string. The custom-field document is the stored read-back (`{}`), not the
    // old payload echo of `null`.
    assert_eq!(created["description"], json!(""));
    assert_eq!(created["comments"], json!(""));
    assert_eq!(
        created["custom_fields"],
        json!({}),
        "the stored custom-field read-back replaces the payload echo"
    );
    let id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored: (
        String,
        String,
        Value,
        Option<Uuid>,
        Vec<String>,
        Option<i64>,
    ) = sqlx::query_as(
        "SELECT description, comments, custom_field_data, owner_id, tags, external_id \
         FROM circuits_provider WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored.0, "", "an omitted description is stored empty");
    assert_eq!(stored.1, "", "an omitted comments is stored empty");
    assert_eq!(
        stored.2,
        json!({}),
        "the custom-field document starts empty"
    );
    assert_eq!(stored.3, None, "the payload never sets the owner");
    assert!(stored.4.is_empty(), "the payload never sets tags");
    assert_eq!(stored.5, None, "the payload never sets the import id");

    // A typed conditional Create allow with no resource-level Create.
    let (typed_user, typed_username) =
        seed_restricted_user(&pool, "pip368-provider-create").await?;
    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 provider conditional create {typed_user}"),
        "allow",
        "CREATE",
        PROVIDER_TOKEN,
    )
    .await?;
    let typed_cookie = login(&harness.app, &typed_username).await?;
    let typed_name = format!("p-typed-{suffix}");
    let (status, body) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        PROVIDERS,
        Some(json!({
            "name": typed_name,
            "slug": typed_name,
            "description": "typed",
            "comments": "typed comment"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "typed create status: {body}");
    assert_eq!(body["description"], json!("typed"));
    assert_eq!(body["comments"], json!("typed comment"));
    assert_eq!(provider_rows_named(&pool, &typed_name).await?, 1);

    // A duplicate name is the canonical classified conflict, not a server error.
    let (status, duplicate_body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        PROVIDERS,
        Some(json!({"name": typed_name, "slug": format!("{typed_name}-dupe")})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a duplicate name is a conflict: {duplicate_body}"
    );
    assert_eq!(duplicate_body["code"], json!("CONFLICT"));

    // An object-scoped typed deny refuses the write even beside a coarse allow.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-provider-create-deny").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            &format!("pip368 provider coarse create {denied_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        &format!("pip368 provider create deny {denied_user}"),
        "deny",
        "CREATE",
        PROVIDER_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused = format!("p-create-denied-{suffix}");
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        PROVIDERS,
        Some(json!({"name": refused, "slug": refused})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed create deny status");
    assert_eq!(
        provider_rows_named(&pool, &refused).await?,
        0,
        "a refused create persists nothing"
    );

    // No Create grant at all: a read-only caller is refused and stores nothing.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-provider-create-none").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            reader_user,
            &format!("pip368 provider create none read {reader_user}"),
            &["READ"],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let unprivileged = format!("p-create-none-{suffix}");
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        PROVIDERS,
        Some(json!({"name": unprivileged, "slug": unprivileged})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Create authority status");
    assert_eq!(provider_rows_named(&pool, &unprivileged).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the stored/candidate row: object-scoped
/// denies leave the row untouched, while a mutation-only update (no standalone
/// READ) replaces exactly the payload columns and returns the stored row with its
/// real tag UUID, owner, custom-field document and import watermark intact.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn provider_update_and_delete_authority_keeps_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_provider", 8).await?;
    let pool = harness.state.db_pool.clone();
    let provider_id = create_provider(
        &harness.app,
        &harness.cookie,
        &format!("p-mutate-{}", unique_suffix()),
    )
    .await?;
    let deletable = create_provider(
        &harness.app,
        &harness.cookie,
        &format!("p-deletable-{}", unique_suffix()),
    )
    .await?;
    let tag = seed_tag(&pool, "pip368-provider").await?;
    let owner = seed_owner(&pool, "pip368-provider").await?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    sqlx::query(
        "UPDATE circuits_provider \
         SET tags = $2, owner_id = $3, external_id = $4, piping_synced_at = $5, \
             comments = 'imported comment', description = 'imported description', \
             custom_field_data = $6 \
         WHERE id = $1",
    )
    .bind(provider_id)
    .bind(vec![tag.to_string()])
    .bind(owner)
    .bind(4242_i64)
    .bind(piping_synced_at)
    // A stored key with no current definition: import metadata this route never
    // understood, which a payload write must not discard.
    .bind(json!({"stored_note": "kept", "retired_import_key": {"keep": true}}))
    .execute(&pool)
    .await?;
    let original: (String, String, String, String) = sqlx::query_as(
        "SELECT name, slug, description, comments FROM circuits_provider WHERE id = $1",
    )
    .bind(provider_id)
    .fetch_one(&pool)
    .await?;

    // The denied caller holds a broad Inventory UPDATE/DELETE allow; every
    // refusal below is the object-scoped or typed deny.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-provider-denied").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            &format!("pip368 provider denied broad {denied_user}"),
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        &format!("pip368 provider update deny {denied_user}"),
        "deny",
        "UPDATE",
        PROVIDER_TOKEN,
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            denied_user,
            &format!("pip368 provider delete deny {denied_user}"),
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
        &format!("{PROVIDERS}/{provider_id}"),
        Some(json!({"name": "p-renamed-denied", "slug": "p-renamed-denied"})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let after_deny: (String, String, String, String) = sqlx::query_as(
        "SELECT name, slug, description, comments FROM circuits_provider WHERE id = $1",
    )
    .bind(provider_id)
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
        &format!("{PROVIDERS}/{deletable}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "scoped delete deny status");
    let still_there: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_provider WHERE id = $1")
            .bind(deletable)
            .fetch_one(&pool)
            .await?;
    assert_eq!(still_there, 1, "a denied delete must keep the row");

    // Missing identity and missing authority: the Delete decision is taken on the
    // requested identity before the row is looked up, so a caller with no Delete
    // grant cannot learn whether the id exists.
    let (no_delete_user, no_delete_username) =
        seed_restricted_user(&pool, "pip368-provider-no-delete").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            no_delete_user,
            &format!("pip368 provider read only {no_delete_user}"),
            &["READ"],
        ),
    )
    .await?;
    let no_delete_cookie = login(&harness.app, &no_delete_username).await?;
    let (status, _) = request(
        &harness.app,
        &no_delete_cookie,
        "DELETE",
        &format!("{PROVIDERS}/{}", Uuid::now_v7()),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a missing id is refused by authority, not confirmed as absent"
    );

    // Mutation-only authority: typed UPDATE and DELETE allows, no standalone
    // READ grant for the caller.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-provider-allowed").await?;
    typed_policy(
        &pool,
        allowed_user,
        &format!("pip368 provider update allow {allowed_user}"),
        "allow",
        "UPDATE",
        PROVIDER_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        allowed_user,
        &format!("pip368 provider delete allow {allowed_user}"),
        "allow",
        "DELETE",
        PROVIDER_TOKEN,
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;

    let new_slug = format!("p-renamed-{}", unique_suffix());
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{PROVIDERS}/{provider_id}"),
        Some(json!({
            "name": "p-renamed",
            "slug": new_slug,
            "description": "changed description",
            "comments": "changed comment"
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "mutation-only update status: {body}"
    );
    assert_eq!(body["slug"], json!(new_slug));
    assert_eq!(body["description"], json!("changed description"));
    assert_eq!(body["comments"], json!("changed comment"));

    let (tags, stored_owner, custom_fields, external_id, stored_piping, comments, description): (
        Vec<String>,
        Option<Uuid>,
        Value,
        Option<i64>,
        Option<chrono::DateTime<chrono::Utc>>,
        String,
        String,
    ) = sqlx::query_as(
        "SELECT tags, owner_id, custom_field_data, external_id, piping_synced_at, comments, \
                description FROM circuits_provider WHERE id = $1",
    )
    .bind(provider_id)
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
    assert_eq!(comments, "changed comment", "the payload owns comments");
    assert_eq!(
        description, "changed description",
        "the payload owns the description"
    );
    assert_eq!(
        custom_fields,
        json!({"stored_note": "kept", "retired_import_key": {"keep": true}}),
        "a payload with no custom fields must not rewrite the stored column"
    );

    // The stored read-back is the response body; the stored document is not the
    // masked view.
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{PROVIDERS}/{provider_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the read-back row reads");
    assert_eq!(detail["comments"], json!("changed comment"));
    assert!(
        detail["custom_fields"].get("retired_import_key").is_none(),
        "the response carries the masked view, not the raw stored document: {detail}"
    );

    // The request DTO replaces the optional columns: an omitted value is stored
    // as the empty string, exactly as before the policy work.
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{PROVIDERS}/{provider_id}"),
        Some(json!({"name": "p-renamed-again", "slug": new_slug})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "omitted column update status: {body}"
    );
    assert_eq!(body["description"], json!(""));
    assert_eq!(body["comments"], json!(""));
    let stored: (String, String) =
        sqlx::query_as("SELECT description, comments FROM circuits_provider WHERE id = $1")
            .bind(provider_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored,
        (String::new(), String::new()),
        "an omitted description/comments is stored empty"
    );

    // Mutation-only delete, then the original 404 for the same absent id (the
    // authorized zero-row delete keeps this route's own contract).
    let (status, _) = request(
        &harness.app,
        &allowed_cookie,
        "DELETE",
        &format!("{PROVIDERS}/{deletable}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "allowed delete status");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM circuits_provider WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "allowed delete removes the row");
    let (status, _) = request(
        &harness.app,
        &allowed_cookie,
        "DELETE",
        &format!("{PROVIDERS}/{deletable}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an authorized absent id keeps the original zero-row 404"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The canonical custom-field service owns the masked view. The provider payload
/// cannot write custom fields, so the definition and the managed secret binding
/// exist on a real stored row; every outward path masks the secret, the stored
/// JSONB never holds the cleartext, and an update without a custom-field payload
/// keeps the stored document.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn provider_custom_fields_mask_stored_definition() -> TestResult {
    let harness = isolated_app::harness("pip368_provider", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let secret_field = format!("p_secret_{suffix}");
    let note_field = format!("p_note_{suffix}");
    create_provider_field(&harness, &secret_field, true).await?;
    create_provider_field(&harness, &note_field, false).await?;
    let definitions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM custom_field d \
         JOIN custom_field_object_type o ON o.custom_field_id = d.id \
         JOIN inventory_content_type c ON c.id = o.content_type_id \
         WHERE c.app_label = 'circuits' AND c.model = 'provider' AND d.is_secret",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        definitions, 1,
        "the provider secret definition is a real registered scope"
    );

    // The route has no custom-field payload: the stored row is the source of the
    // masked view.
    let id = create_provider(&harness.app, &harness.cookie, &format!("p-cf-{suffix}")).await?;
    sqlx::query("UPDATE circuits_provider SET custom_field_data = $2 WHERE id = $1")
        .bind(id)
        .bind(json!({note_field.clone(): "stored-note"}))
        .execute(&pool)
        .await?;
    bind_provider_secret(&harness.state, id, &secret_field).await?;
    let stored: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM circuits_provider WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored[&note_field], json!("stored-note"));
    assert!(
        !stored.to_string().contains("provider-secret-cleartext"),
        "the secret cleartext never enters the JSONB column"
    );

    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{PROVIDERS}/{id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the masked detail read");
    assert_eq!(
        detail["custom_fields"][&secret_field],
        json!("****"),
        "the detail read masks the bound secret: {detail}"
    );
    assert_eq!(detail["custom_fields"][&note_field], json!("stored-note"));
    assert!(
        !detail.to_string().contains("provider-secret-cleartext"),
        "the detail body carries no cleartext"
    );

    let page = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{PROVIDERS}?limit=100"),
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
        json!("stored-note")
    );

    // A payload write (which cannot name custom fields) keeps the stored document
    // and the binding, and its own response is masked.
    let (status, updated) = request(
        &harness.app,
        &harness.cookie,
        "PUT",
        &format!("{PROVIDERS}/{id}"),
        Some(json!({
            "name": format!("p-cf-renamed-{suffix}"),
            "slug": format!("p-cf-renamed-{suffix}"),
            "comments": "renamed"
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the masked update response: {updated}"
    );
    assert_eq!(updated["custom_fields"][&secret_field], json!("****"));
    assert_eq!(updated["custom_fields"][&note_field], json!("stored-note"));
    let stored: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM circuits_provider WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored[&note_field],
        json!("stored-note"),
        "an update without a custom-field payload keeps the stored document"
    );
    let bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding WHERE consumer_id = $1 AND field_key = $2",
    )
    .bind(id)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(bindings, 1, "the secret binding is unchanged");

    // The bulk echo masks the same stored row.
    let bulk = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{PROVIDERS}/bulk"),
        Some(json!({"items": [{
            "name": format!("p-cf-bulk-{suffix}"),
            "slug": format!("p-cf-bulk-{suffix}")
        }]})),
    )
    .await?
    .1;
    let created_bulk = bulk["created"][0].clone();
    assert_eq!(
        response_keys(&created_bulk),
        PROVIDER_KEYS.to_vec(),
        "the bulk echo is exactly the provider DTO: {created_bulk}"
    );
    let mut expected_empty = Map::new();
    expected_empty.insert(secret_field.clone(), Value::Null);
    expected_empty.insert(note_field.clone(), Value::Null);
    assert_eq!(
        created_bulk["custom_fields"],
        Value::Object(expected_empty),
        "a new row has no stored value, so the masked view materialises the declared fields: \
         {created_bulk}"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The bulk route keeps the per-item contract: every item runs the canonical
/// writer in its own transaction, so an allowed sibling survives a conflict and a
/// validation error, and a class-wide deny reports one error per item with no row
/// written.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn provider_bulk_is_per_item_not_atomic() -> TestResult {
    let harness = isolated_app::harness("pip368_provider", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let first = format!("p-bulk-a-{suffix}");
    let second = format!("p-bulk-b-{suffix}");

    let (status, body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{PROVIDERS}/bulk"),
        Some(json!({"items": [
            {"name": first, "slug": first},
            {"name": second, "slug": second, "comments": "second"},
            {"name": first, "slug": format!("{first}-dupe")},
            {"name": "  ", "slug": format!("{first}-blank")}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk status: {body}");
    let created = body["created"].as_array().ok_or("created array")?.clone();
    assert_eq!(created.len(), 2, "both allowed items are reported: {body}");
    let errors = body["errors"].as_array().ok_or("errors array")?.clone();
    assert_eq!(errors.len(), 2, "both refused items are reported: {body}");
    assert_eq!(errors[0]["index"], json!(3), "the duplicate is item 3");
    assert_eq!(errors[1]["index"], json!(4), "the blank name is item 4");
    assert!(
        errors
            .iter()
            .all(|error| error["error"].as_str().is_some_and(|text| !text.is_empty())),
        "each error keeps its message: {errors:?}"
    );
    assert_eq!(provider_rows_named(&pool, &first).await?, 1);
    assert_eq!(provider_rows_named(&pool, &second).await?, 1);

    // A class-wide typed Create deny reports every item and writes no row.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-provider-bulk-deny").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            &format!("pip368 provider bulk coarse {denied_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        &format!("pip368 provider bulk create deny {denied_user}"),
        "deny",
        "CREATE",
        PROVIDER_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused_a = format!("p-bulk-denied-a-{suffix}");
    let refused_b = format!("p-bulk-denied-b-{suffix}");
    let (status, denied) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        &format!("{PROVIDERS}/bulk"),
        Some(json!({"items": [
            {"name": refused_a, "slug": refused_a},
            {"name": refused_b, "slug": refused_b}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "denied bulk status: {denied}");
    assert!(
        denied["created"]
            .as_array()
            .is_some_and(|created| created.is_empty()),
        "a denied batch creates nothing: {denied}"
    );
    assert_eq!(
        denied["errors"].as_array().map(Vec::len),
        Some(2),
        "every denied item is reported: {denied}"
    );
    assert_eq!(provider_rows_named(&pool, &refused_a).await?, 0);
    assert_eq!(provider_rows_named(&pool, &refused_b).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Delete runs the shared FK guard: a real inbound `circuits_circuit` blocks it
/// without detaching anything, the blocker identity is projected only to a caller
/// that may read the circuit, an unregistered `circuits_provider_asns` junction is
/// refused privately even for a broad reader, and both referencing rows survive.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn provider_delete_blocked_by_inbound_circuit_and_asn_junction() -> TestResult {
    let harness = isolated_app::harness("pip368_provider", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let provider_id = create_provider(
        &harness.app,
        &harness.cookie,
        &format!("p-inbound-{suffix}"),
    )
    .await?;

    // A real circuit type and circuit through the canonical routes: the FK target
    // is a stored row, never a fabricated UUID.
    let type_name = format!("ct-for-provider-{suffix}");
    let (status, type_body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        CIRCUIT_TYPES,
        Some(json!({"name": type_name, "slug": type_name})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "circuit type create: {type_body}"
    );
    let type_id = type_body["id"].as_str().ok_or("circuit type id")?;
    let cid = format!("cid-for-provider-{suffix}");
    let (status, circuit) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        CIRCUITS,
        Some(json!({
            "cid": cid,
            "provider_id": provider_id.to_string(),
            "type_id": type_id
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "circuit create: {circuit}");
    let circuit_id = Uuid::parse_str(circuit["id"].as_str().ok_or("circuit id")?)?;

    // A caller with Delete authority and no READ: the block is refused privately.
    let (private_user, private_username) =
        seed_restricted_user(&pool, "pip368-provider-del-private").await?;
    typed_policy(
        &pool,
        private_user,
        &format!("pip368 provider delete private {private_user}"),
        "allow",
        "DELETE",
        PROVIDER_TOKEN,
    )
    .await?;
    let private_cookie = login(&harness.app, &private_username).await?;
    let (status, body) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{PROVIDERS}/{provider_id}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a referenced provider is blocked"
    );
    assert_eq!(body["code"], json!("CONFLICT"), "private refusal: {body}");
    assert!(
        body["details"].is_null(),
        "the private refusal carries no blocker projection: {body}"
    );
    assert!(
        !body.to_string().contains(&circuit_id.to_string()) && !body.to_string().contains(&cid),
        "the refusal must not expose the referencing circuit: {body}"
    );

    // A caller that may READ the circuit sees the structured blocker.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-provider-del-reader").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            reader_user,
            &format!("pip368 provider delete reader {reader_user}"),
            &["READ"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        reader_user,
        &format!("pip368 provider delete reader allow {reader_user}"),
        "allow",
        "DELETE",
        PROVIDER_TOKEN,
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, body) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{PROVIDERS}/{provider_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "the readable block: {body}");
    let blockers = body["details"]["blockers"]
        .as_array()
        .ok_or_else(|| format!("blocker groups missing: {body}"))?
        .clone();
    assert!(
        blockers
            .iter()
            .any(|group| group["table"] == json!("circuits_circuit")
                && group["examples"].as_array().is_some_and(|examples| examples
                    .iter()
                    .any(|example| example["id"] == json!(circuit_id.to_string())))),
        "the readable refusal names the referencing circuit: {body}"
    );
    let provider_row: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_provider WHERE id = $1")
            .bind(provider_id)
            .fetch_one(&pool)
            .await?;
    let circuit_row: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuit WHERE id = $1")
            .bind(circuit_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(provider_row, 1, "the blocked provider is retained");
    assert_eq!(circuit_row, 1, "the inbound circuit is retained");

    // Remove the circuit and add an unregistered ASN junction: the guard still
    // blocks, and its identity stays private even for the broad reader.
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{CIRCUITS}/{circuit_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "circuit delete status");
    let rir_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_rir (id, custom_field_data, name, slug, is_private, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, false, '', '')",
    )
    .bind(rir_id)
    .bind(format!("rir-for-provider-{suffix}"))
    .execute(&pool)
    .await?;
    let asn_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_asn (id, custom_field_data, asn, description, rir_id, comments) \
         VALUES ($1, '{}'::jsonb, 64512, '', $2, '')",
    )
    .bind(asn_id)
    .bind(rir_id)
    .execute(&pool)
    .await?;
    let junction_id = Uuid::now_v7();
    sqlx::query("INSERT INTO circuits_provider_asns (id, provider_id, asn_id) VALUES ($1,$2,$3)")
        .bind(junction_id)
        .bind(provider_id)
        .bind(asn_id)
        .execute(&pool)
        .await?;

    let (status, body) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{PROVIDERS}/{provider_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "the junction block: {body}");
    assert!(
        body["details"].is_null(),
        "an unregistered junction blocker is private even for a broad reader: {body}"
    );
    assert!(
        !body.to_string().contains(&junction_id.to_string())
            && !body.to_string().contains(&asn_id.to_string()),
        "no junction or ASN identity leaks: {body}"
    );
    let junction_row: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_provider_asns WHERE id = $1")
            .bind(junction_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        junction_row, 1,
        "the ASN link survives: the delete never clears it"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
