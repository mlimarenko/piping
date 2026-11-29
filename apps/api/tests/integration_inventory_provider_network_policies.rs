//! PIP-368: provider-network (`circuits.providernetwork`) reads are filtered by
//! the caller's typed Inventory row predicate, the hydrated `provider_name`
//! label is decided by the referenced provider's own typed predicate, and every
//! mutation is decided by the canonical authorizer inside the repository's write
//! transaction — no coarse Inventory preflight stands in for a per-object
//! decision.
//!
//! The route mount is `/api/v1/inventory/provider-networks`. The class is a
//! registered coarse public type: the classifier derives its row across the
//! object-reference registry with no attribute keys and there is no explicit
//! policy row, so the typed `object_type` fixtures below are seeded directly and
//! labelled — that shape is not publicly authorable and the matrix is unchanged.
//!
//! The payload owns `name`, `provider_id`, `service_id`, `description` and
//! `comments` only. `owner_id`, `tags`, the custom-field document and the import
//! watermark (`external_id`, `piping_synced_at`) are not in the request body and
//! are asserted unchanged. `service_id`, `description` and `comments` are
//! `NOT NULL` without a schema default, so an omitted value is stored as the
//! empty string. A duplicate `(provider_id, name)` is the canonical classified
//! `409 Conflict`.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const NETWORKS: &str = "/api/v1/inventory/provider-networks";
const PROVIDERS: &str = "/api/v1/inventory/providers";
const NETWORK_TOKEN: &str = "circuits.providernetwork";
const PROVIDER_TOKEN: &str = "circuits.provider";

/// The exact response surface: the payload columns plus the read-only identity.
/// A provider network carries no `owner_id`, no `tags`, no `custom_fields` and
/// no derived `circuit_count` on this route.
const NETWORK_KEYS: [&str; 6] = [
    "comments",
    "description",
    "id",
    "name",
    "provider_id",
    "service_id",
];

/// The hydrated list row: the same surface plus the provider label.
const NETWORK_LIST_KEYS: [&str; 7] = [
    "comments",
    "description",
    "id",
    "name",
    "provider_id",
    "provider_name",
    "service_id",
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

/// A typed policy seeded directly. Provider networks are scoped coarse, so the
/// public writer rejects an `object_type`-discriminated policy for the class; the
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

async fn create_network(
    app: &Router,
    cookie: &str,
    provider_id: Uuid,
    name: &str,
) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        NETWORKS,
        Some(json!({"provider_id": provider_id.to_string(), "name": name})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("provider network create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("network id")?)?)
}

async fn network_rows_named(pool: &sqlx::PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM circuits_providernetwork WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn provider_network_read_scope_label_and_provider_label() -> TestResult {
    let harness = isolated_app::harness("pip368_provider_network", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let provider_alpha = create_provider(
        &harness.app,
        &harness.cookie,
        &format!("pn-p-alpha-{suffix}"),
    )
    .await?;
    let provider_beta = create_provider(
        &harness.app,
        &harness.cookie,
        &format!("pn-p-beta-{suffix}"),
    )
    .await?;
    let alpha = create_network(
        &harness.app,
        &harness.cookie,
        provider_alpha,
        &format!("pn-alpha-{suffix}"),
    )
    .await?;
    let beta = create_network(
        &harness.app,
        &harness.cookie,
        provider_beta,
        &format!("pn-beta-{suffix}"),
    )
    .await?;
    let denied = create_network(
        &harness.app,
        &harness.cookie,
        provider_alpha,
        &format!("pn-denied-{suffix}"),
    )
    .await?;
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM circuits_providernetwork")
        .fetch_one(&pool)
        .await?;

    // A resource-level READ plus a row deny: the class is visible except the
    // denied row, and the hidden provider's name is never disclosed.
    let (reader, reader_username) = seed_restricted_user(&pool, "pip368-pn-read").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(reader, &format!("pip368 pn read {reader}"), &["READ"]),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            reader,
            &format!("pip368 pn row deny {reader}"),
            "deny",
            "READ",
            denied,
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;

    let expected_visible = (db_total - 1) as u64;
    let page = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{NETWORKS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&page), expected_visible, "the denied row is hidden");
    assert!(item_ids(&page).contains(&alpha.to_string()));
    assert!(item_ids(&page).contains(&beta.to_string()));
    assert!(!item_ids(&page).contains(&denied.to_string()));
    let row = item(&page, alpha);
    assert_eq!(
        response_keys(&row),
        NETWORK_LIST_KEYS.to_vec(),
        "the list row is exactly the hydrated provider-network DTO: {row}"
    );
    assert_eq!(row["provider_id"], json!(provider_alpha.to_string()));

    let searched = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{NETWORKS}?search=pn-denied-{suffix}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&searched), 0, "the denied row must not match search");

    let empty_offset = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{NETWORKS}?limit=1&offset=100"),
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
        &reader_cookie,
        "GET",
        &format!("{NETWORKS}/{denied}"),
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
        &reader_cookie,
        "GET",
        &format!("{NETWORKS}/{alpha}"),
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
        NETWORK_KEYS.to_vec(),
        "the detail is exactly the provider-network DTO: {detail}"
    );

    // The true public single-object grant: READ on `inventory:<one id>` with no
    // resource-level read at all. The collection renders exactly that row.
    let (object_user, object_username) = seed_restricted_user(&pool, "pip368-pn-object").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            object_user,
            &format!("pip368 pn object read {object_user}"),
            "allow",
            "READ",
            beta,
        ),
    )
    .await?;
    let object_cookie = login(&harness.app, &object_username).await?;
    let (status, single) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{NETWORKS}/{beta}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an object-scoped read grant reads its object: {single}"
    );
    assert_eq!(single["id"], json!(beta.to_string()));
    let object_page = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{NETWORKS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(object_page.0, StatusCode::OK, "the scoped collection read");
    assert_eq!(
        total(&object_page.1),
        1,
        "an object-scoped grant renders exactly its object"
    );
    assert_eq!(item_ids(&object_page.1), vec![beta.to_string()]);
    let (status, _) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{NETWORKS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an object outside the grant reads as missing"
    );

    // The provider label has its own read decision: a caller holding only the
    // network class scope keeps the rows and the structural `provider_id` but
    // receives no provider name, and the provider name is not searchable.
    let (label_user, label_username) = seed_restricted_user(&pool, "pip368-pn-label").await?;
    typed_policy(
        &pool,
        label_user,
        &format!("pip368 pn class read {label_user}"),
        "allow",
        "READ",
        NETWORK_TOKEN,
    )
    .await?;
    let label_cookie = login(&harness.app, &label_username).await?;
    let hidden_label_page = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{NETWORKS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&hidden_label_page),
        db_total as u64,
        "the network class grant sees every network"
    );
    let hidden_row = item(&hidden_label_page, alpha);
    assert_eq!(
        hidden_row["provider_id"],
        json!(provider_alpha.to_string()),
        "the structural provider id stays visible: {hidden_row}"
    );
    assert!(
        hidden_row["provider_name"].is_null(),
        "a provider the caller may not read contributes no label: {hidden_row}"
    );
    let alpha_provider_name: String =
        sqlx::query_scalar("SELECT name FROM circuits_provider WHERE id = $1")
            .bind(provider_alpha)
            .fetch_one(&pool)
            .await?;
    let label_search = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{NETWORKS}?search={alpha_provider_name}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&label_search),
        0,
        "the hidden provider name must not be searchable"
    );

    // An independent provider read grant resolves the label, and search/sort
    // then use the projected alias rather than the raw joined name.
    typed_policy(
        &pool,
        label_user,
        &format!("pip368 pn label provider read {label_user}"),
        "allow",
        "READ",
        PROVIDER_TOKEN,
    )
    .await?;
    bump_policy_cache().await?;
    let labelled_page = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{NETWORKS}?sort=provider&order=asc&limit=100"),
        None,
    )
    .await?
    .1;
    let labelled_row = item(&labelled_page, alpha);
    assert_eq!(
        labelled_row["provider_name"],
        json!(alpha_provider_name),
        "the readable provider resolves its label: {labelled_row}"
    );
    let label_ids = item_ids(&labelled_page);
    let alpha_position = label_ids
        .iter()
        .position(|id| *id == alpha.to_string())
        .ok_or("alpha network missing after label grant")?;
    let beta_position = label_ids
        .iter()
        .position(|id| *id == beta.to_string())
        .ok_or("beta network missing after label grant")?;
    assert!(
        alpha_position < beta_position,
        "provider-name ordering is applied through the projected alias: {label_ids:?}"
    );
    let label_search = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{NETWORKS}?search={alpha_provider_name}&limit=100"),
        None,
    )
    .await?
    .1;
    assert!(
        item_ids(&label_search).contains(&alpha.to_string()),
        "the readable provider name is searchable"
    );

    // No applicable grant at all is refused, not rendered as an empty page.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-pn-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(&harness.app, &none_cookie, "GET", NETWORKS, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no read grant is refused");
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{NETWORKS}/{alpha}"),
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

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn provider_network_create_requires_object_and_provider_read() -> TestResult {
    let harness = isolated_app::harness("pip368_provider_network", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let provider = create_provider(
        &harness.app,
        &harness.cookie,
        &format!("pn-create-p-{suffix}"),
    )
    .await?;

    // Coarse public Create plus the resource-level Read the attached provider
    // needs: the stored row is the response and every column the payload does not
    // own keeps its own default.
    let (public_user, public_username) = seed_restricted_user(&pool, "pip368-pn-public").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            public_user,
            &format!("pip368 pn public create {public_user}"),
            &["CREATE", "READ"],
        ),
    )
    .await?;
    let public_cookie = login(&harness.app, &public_username).await?;
    let name = format!("pn-conditional-{suffix}");
    let (status, created) = request(
        &harness.app,
        &public_cookie,
        "POST",
        NETWORKS,
        Some(json!({"provider_id": provider.to_string(), "name": name})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "coarse public create status");
    assert_eq!(created["name"], json!(name));
    assert_eq!(
        response_keys(&created),
        NETWORK_KEYS.to_vec(),
        "the create response is exactly the provider-network DTO: {created}"
    );
    assert_eq!(created["service_id"], json!(""));
    assert_eq!(created["description"], json!(""));
    assert_eq!(created["comments"], json!(""));
    let id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored: (Option<Uuid>, Vec<String>, Value, Option<i64>, bool) = sqlx::query_as(
        "SELECT owner_id, tags, custom_field_data, external_id, piping_synced_at IS NULL \
         FROM circuits_providernetwork WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored.0, None, "the payload does not write an owner");
    assert!(stored.1.is_empty(), "the payload does not write tags");
    assert_eq!(
        stored.2,
        json!({}),
        "the payload does not write custom fields"
    );
    assert_eq!(
        stored.3, None,
        "the payload does not write the import watermark"
    );
    assert!(stored.4, "the import watermark stays unset");

    // A duplicate `(provider_id, name)` is the canonical classified conflict.
    let (status, duplicate) = request(
        &harness.app,
        &public_cookie,
        "POST",
        NETWORKS,
        Some(json!({"provider_id": provider.to_string(), "name": name})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a duplicate provider/name pair conflicts: {duplicate}"
    );

    // A class Create grant without Provider READ stores nothing: the newly
    // attached reference needs its own read right.
    let (typed_user, typed_username) = seed_restricted_user(&pool, "pip368-pn-typed").await?;
    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 pn class create {typed_user}"),
        "allow",
        "CREATE",
        NETWORK_TOKEN,
    )
    .await?;
    let typed_cookie = login(&harness.app, &typed_username).await?;
    let refused_name = format!("pn-needs-provider-read-{suffix}");
    let (status, refused) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        NETWORKS,
        Some(json!({"provider_id": provider.to_string(), "name": refused_name})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a provider the caller may not read refuses the attachment: {refused}"
    );
    assert_eq!(network_rows_named(&pool, &refused_name).await?, 0);

    // The exact object-scoped Provider READ admits the same create.
    let read_provider = json!({
        "name": format!("pip368 pn provider object read {typed_user}"),
        "effect": "allow",
        "actions": ["READ"],
        "resource_types": ["inventory"],
        "resources": [format!("inventory:{provider}")],
        "subjects": [format!("user:{typed_user}")],
        "enabled": true
    });
    publish_policy(&harness.app, &harness.cookie, read_provider).await?;
    let (status, allowed) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        NETWORKS,
        Some(json!({"provider_id": provider.to_string(), "name": refused_name})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "an object-scoped provider read admits the attachment: {allowed}"
    );
    assert_eq!(network_rows_named(&pool, &refused_name).await?, 1);

    // No Create grant stores nothing, and an unknown provider is a validation
    // refusal rather than a fabricated reference.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-pn-create-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let none_name = format!("pn-no-create-{suffix}");
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "POST",
        NETWORKS,
        Some(json!({"provider_id": provider.to_string(), "name": none_name})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Create grant is refused");
    assert_eq!(network_rows_named(&pool, &none_name).await?, 0);
    let missing_provider = Uuid::now_v7();
    let missing_name = format!("pn-missing-provider-{suffix}");
    let (status, missing) = request(
        &harness.app,
        &public_cookie,
        "POST",
        NETWORKS,
        Some(json!({"provider_id": missing_provider.to_string(), "name": missing_name})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an unknown provider is refused: {missing}"
    );
    assert_eq!(network_rows_named(&pool, &missing_name).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn provider_network_update_and_delete_keep_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_provider_network", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("pn-up-p-{suffix}")).await?;
    let other_provider =
        create_provider(&harness.app, &harness.cookie, &format!("pn-up-p2-{suffix}")).await?;
    let network = create_network(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("pn-update-{suffix}"),
    )
    .await?;

    // Stored metadata owned by other domains, on the real row.
    let owner = seed_owner(&pool, "pip368-pn").await?;
    let tag = seed_tag(&pool, "pip368-pn").await?;
    sqlx::query(
        "UPDATE circuits_providernetwork \
         SET owner_id = $2, tags = ARRAY[$3], custom_field_data = $4::jsonb, \
             external_id = 4242, piping_synced_at = now() \
         WHERE id = $1",
    )
    .bind(network)
    .bind(owner)
    .bind(tag.to_string())
    .bind(json!({"kept": "stored"}))
    .execute(&pool)
    .await?;

    let (update_user, update_username) = seed_restricted_user(&pool, "pip368-pn-update").await?;
    typed_policy(
        &pool,
        update_user,
        &format!("pip368 pn class update {update_user}"),
        "allow",
        "UPDATE",
        NETWORK_TOKEN,
    )
    .await?;
    let update_cookie = login(&harness.app, &update_username).await?;

    let renamed = format!("pn-updated-{suffix}");
    let (status, updated) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{NETWORKS}/{network}"),
        Some(json!({"name": renamed, "comments": "new comment"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "an Update grant applies: {updated}");
    assert_eq!(updated["name"], json!(renamed));
    assert_eq!(
        response_keys(&updated),
        NETWORK_KEYS.to_vec(),
        "the update response is exactly the provider-network DTO: {updated}"
    );
    let stored: (
        String,
        String,
        String,
        Uuid,
        Option<Uuid>,
        Vec<String>,
        Value,
        Option<i64>,
    ) = sqlx::query_as(
        "SELECT name, comments, description, provider_id, owner_id, tags, \
             custom_field_data, external_id FROM circuits_providernetwork WHERE id = $1",
    )
    .bind(network)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored.0, renamed);
    assert_eq!(stored.1, "new comment");
    assert_eq!(stored.3, provider, "the stored provider is unchanged");
    assert_eq!(stored.4, Some(owner), "the owner is conserved");
    assert_eq!(stored.5, vec![tag.to_string()], "tags are conserved");
    assert_eq!(
        stored.6,
        json!({"kept": "stored"}),
        "custom fields are conserved"
    );
    assert_eq!(stored.7, Some(4242), "the import watermark is conserved");

    // Explicit `null` and omission both keep the stored value; an explicit
    // `service_id` is free text and is stored verbatim.
    let (status, _) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{NETWORKS}/{network}"),
        Some(json!({"comments": null, "service_id": "svc-1"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "null and omission are accepted");
    let kept: (String, String, String) = sqlx::query_as(
        "SELECT comments, service_id, name FROM circuits_providernetwork WHERE id = $1",
    )
    .bind(network)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        kept.0, "new comment",
        "an explicit null keeps the stored comment"
    );
    assert_eq!(kept.1, "svc-1", "service_id is stored as free text");
    assert_eq!(kept.2, renamed);

    // A changed provider is a new reference: without a read right it refuses and
    // changes nothing; an object-scoped allow then applies it.
    let (status, refused) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{NETWORKS}/{network}"),
        Some(json!({"provider_id": other_provider.to_string(), "name": "should-not-apply"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a provider the caller may not read refuses the change: {refused}"
    );
    let after_refusal: (Uuid, String) =
        sqlx::query_as("SELECT provider_id, name FROM circuits_providernetwork WHERE id = $1")
            .bind(network)
            .fetch_one(&pool)
            .await?;
    assert_eq!(after_refusal.0, provider, "the stored FK is unchanged");
    assert_eq!(after_refusal.1, renamed, "the stored name is unchanged");

    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            update_user,
            &format!("pip368 pn provider object read {update_user}"),
            "allow",
            "READ",
            other_provider,
        ),
    )
    .await?;
    let (status, moved) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{NETWORKS}/{network}"),
        Some(json!({"provider_id": other_provider.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the narrow provider read applies: {moved}"
    );
    assert_eq!(moved["provider_id"], json!(other_provider.to_string()));

    // Delete is itself the authority: Delete-only removes the row, repeats as
    // 204, and no Delete grant is refused even when the id is absent.
    let (delete_user, delete_username) = seed_restricted_user(&pool, "pip368-pn-delete").await?;
    typed_policy(
        &pool,
        delete_user,
        &format!("pip368 pn class delete {delete_user}"),
        "allow",
        "DELETE",
        NETWORK_TOKEN,
    )
    .await?;
    let delete_cookie = login(&harness.app, &delete_username).await?;
    let (status, _) = request(
        &harness.app,
        &delete_cookie,
        "DELETE",
        &format!("{NETWORKS}/{network}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "an authorized delete removes the row"
    );
    let (status, _) = request(
        &harness.app,
        &delete_cookie,
        "DELETE",
        &format!("{NETWORKS}/{network}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "an authorized repeat delete keeps the existing 204"
    );
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-pn-del-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "DELETE",
        &format!("{NETWORKS}/{network}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "no Delete grant is refused even for an absent id"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn provider_network_bulk_preauthorizes_and_reports_conflicts() -> TestResult {
    let harness = isolated_app::harness("pip368_provider_network", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let provider = create_provider(
        &harness.app,
        &harness.cookie,
        &format!("pn-bulk-p-{suffix}"),
    )
    .await?;
    let first = format!("pn-bulk-a-{suffix}");
    let second = format!("pn-bulk-b-{suffix}");
    let existing = format!("pn-bulk-existing-{suffix}");
    let existing_id = create_network(&harness.app, &harness.cookie, provider, &existing).await?;

    // Real `UNIQUE (provider_id, name)` conflict stays a per-item outcome while
    // the allowed siblings persist.
    let (status, body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{NETWORKS}/bulk"),
        Some(json!({"items": [
            {"provider_id": provider.to_string(), "name": first},
            {"provider_id": provider.to_string(), "name": second, "service_id": "svc"},
            {"provider_id": provider.to_string(), "name": existing}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk status: {body}");
    let created = body["created"].as_array().ok_or("created array")?.clone();
    assert_eq!(created.len(), 2, "both allowed items are reported: {body}");
    assert_eq!(created[1]["service_id"], json!("svc"));
    let errors = body["errors"].as_array().ok_or("errors array")?.clone();
    assert_eq!(
        errors.len(),
        1,
        "the real unique conflict is reported per item: {body}"
    );
    assert!(
        errors[0].as_str().is_some_and(|text| !text.is_empty()),
        "the per-item error keeps its message: {errors:?}"
    );
    assert_eq!(network_rows_named(&pool, &first).await?, 1);
    assert_eq!(network_rows_named(&pool, &second).await?, 1);
    let existing_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_providernetwork WHERE id = $1")
            .bind(existing_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(existing_rows, 1, "the pre-existing row is untouched");

    // The provider reference of every candidate is pre-authorized before the
    // first insert: an unknown provider refuses the whole batch and stores no
    // sibling.
    let orphan_name = format!("pn-bulk-orphan-{suffix}");
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{NETWORKS}/bulk"),
        Some(json!({"items": [
            {"provider_id": provider.to_string(), "name": orphan_name},
            {"provider_id": Uuid::now_v7().to_string(), "name": format!("pn-bulk-missing-{suffix}")}
        ]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an unknown provider refuses the whole batch"
    );
    assert_eq!(
        network_rows_named(&pool, &orphan_name).await?,
        0,
        "no sibling is stored when the batch is refused"
    );

    // Every candidate is authorized before the first insert: a class deny stores
    // no row at all, including the items that would otherwise be valid.
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-pn-bulk-deny").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            &format!("pip368 pn bulk coarse {denied_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        &format!("pip368 pn bulk create deny {denied_user}"),
        "deny",
        "CREATE",
        NETWORK_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused_a = format!("pn-bulk-denied-a-{suffix}");
    let refused_b = format!("pn-bulk-denied-b-{suffix}");
    let (status, denied) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        &format!("{NETWORKS}/bulk"),
        Some(json!({"items": [
            {"provider_id": provider.to_string(), "name": refused_a},
            {"provider_id": provider.to_string(), "name": refused_b}
        ]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a denied candidate rolls the whole batch back: {denied}"
    );
    assert_eq!(network_rows_named(&pool, &refused_a).await?, 0);
    assert_eq!(network_rows_named(&pool, &refused_b).await?, 0);

    // Malformed item input is still a request-level validation refusal.
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{NETWORKS}/bulk"),
        Some(json!({"items": [{"provider_id": "not-a-uuid", "name": "x"}]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a malformed item is rejected"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn provider_network_delete_blocked_by_inbound_virtual_circuit() -> TestResult {
    let harness = isolated_app::harness("pip368_provider_network", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("pn-del-p-{suffix}")).await?;
    let network = create_network(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("pn-inbound-{suffix}"),
    )
    .await?;

    // A real NetBox-schema virtual circuit type and virtual circuit through the
    // actual DDL columns; its `provider_network_id` is the real blocking foreign
    // key, never a fabricated UUID.
    let type_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_virtualcircuittype \
         (id, custom_field_data, name, slug, description, color, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '9e9e9e', '')",
    )
    .bind(type_id)
    .bind(format!("pn-vc-type-{suffix}"))
    .execute(&pool)
    .await?;
    let circuit_id = Uuid::now_v7();
    let cid = format!("pn-vc-{suffix}");
    sqlx::query(
        "INSERT INTO circuits_virtualcircuit \
         (id, custom_field_data, description, comments, cid, status, provider_network_id, type_id) \
         VALUES ($1, '{}'::jsonb, '', '', $2, 'active', $3, $4)",
    )
    .bind(circuit_id)
    .bind(&cid)
    .bind(network)
    .bind(type_id)
    .execute(&pool)
    .await?;

    // A caller with Delete authority and no READ: the block is refused privately.
    let (private_user, private_username) =
        seed_restricted_user(&pool, "pip368-pn-del-private").await?;
    typed_policy(
        &pool,
        private_user,
        &format!("pip368 pn delete private {private_user}"),
        "allow",
        "DELETE",
        NETWORK_TOKEN,
    )
    .await?;
    let private_cookie = login(&harness.app, &private_username).await?;
    let (status, body) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{NETWORKS}/{network}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a referenced network is blocked"
    );
    assert_eq!(body["code"], json!("CONFLICT"), "private refusal: {body}");
    assert!(
        body["details"].is_null(),
        "the private refusal carries no blocker projection: {body}"
    );
    assert!(
        !body.to_string().contains(&circuit_id.to_string()) && !body.to_string().contains(&cid),
        "the refusal must not expose the referencing virtual circuit: {body}"
    );

    // A caller that may READ the blocker sees the structured group.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-pn-del-reader").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            reader_user,
            &format!("pip368 pn delete reader {reader_user}"),
            &["READ"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        reader_user,
        &format!("pip368 pn delete reader allow {reader_user}"),
        "allow",
        "DELETE",
        NETWORK_TOKEN,
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, body) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{NETWORKS}/{network}"),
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
            .any(|group| group["table"] == json!("circuits_virtualcircuit")
                && group["examples"].as_array().is_some_and(|examples| examples
                    .iter()
                    .any(|example| example["id"] == json!(circuit_id.to_string())))),
        "the readable refusal names the referencing virtual circuit: {body}"
    );
    let network_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_providernetwork WHERE id = $1")
            .bind(network)
            .fetch_one(&pool)
            .await?;
    let circuit_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_virtualcircuit WHERE id = $1")
            .bind(circuit_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(network_rows, 1, "the blocked network is retained");
    assert_eq!(circuit_rows, 1, "the inbound virtual circuit is retained");

    // With no referencing row left, the authorized delete removes the network
    // and a repeat keeps the existing 204.
    sqlx::query("DELETE FROM circuits_virtualcircuit WHERE id = $1")
        .bind(circuit_id)
        .execute(&pool)
        .await?;
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{NETWORKS}/{network}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "the unreferenced network deletes"
    );
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{NETWORKS}/{network}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "the authorized missing delete is 204"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
