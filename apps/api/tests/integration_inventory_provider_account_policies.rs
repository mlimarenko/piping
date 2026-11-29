//! PIP-368: provider-account (`circuits.provideraccount`) reads are filtered by
//! the caller's typed Inventory row predicate, the hydrated `provider_name`
//! label is decided by the referenced provider's own typed predicate, and every
//! mutation is decided by the canonical authorizer inside the repository's write
//! transaction — no coarse Inventory preflight stands in for a per-object
//! decision.
//!
//! The route mount is `/api/v1/inventory/provider-accounts`. The class is a
//! registered coarse public type: the classifier derives its row across the
//! object-reference registry with no attribute keys and there is no explicit
//! policy row, so the typed `object_type` fixtures below are seeded directly and
//! labelled — that shape is not publicly authorable and the matrix is unchanged.
//!
//! The payload owns `account`, `name`, `provider_id`, `description` and
//! `comments` only. `owner_id`, `tags`, the custom-field document and the import
//! watermark (`external_id`, `piping_synced_at`) are not in the request body and
//! are asserted unchanged. `name`, `description` and `comments` are `NOT NULL`
//! without a schema default, so an omitted or explicit-`null` value replaces the
//! stored value with the empty string (this catalog's existing PUT semantics).
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::custom_fields::domain::{
    CustomFieldType, FilterLogic, NewCustomFieldDefinition, UiEditable, UiVisible,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const ACCOUNTS: &str = "/api/v1/inventory/provider-accounts";
const PROVIDERS: &str = "/api/v1/inventory/providers";
const ACCOUNT_TOKEN: &str = "circuits.provideraccount";
const PROVIDER_TOKEN: &str = "circuits.provider";

/// The exact single-object surface: the payload columns, the read-only identity
/// and the canonical masked custom-field view. An account carries no `owner_id`,
/// no `tags` and no derived count on this route.
const ACCOUNT_KEYS: [&str; 7] = [
    "account",
    "comments",
    "custom_fields",
    "description",
    "id",
    "name",
    "provider_id",
];

/// The hydrated list row: the same surface minus the custom-field view (this
/// collection row has no custom-field column) plus the provider label.
const ACCOUNT_LIST_KEYS: [&str; 7] = [
    "account",
    "comments",
    "description",
    "id",
    "name",
    "provider_id",
    "provider_name",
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

async fn publish_policy(app: &Router, admin: &str, body: &Value) -> TestResult<()> {
    let payload = body.to_string();
    let (status, response) = common::request_with_auth(
        app,
        "POST",
        "/api/v1/admin/access-control/policies",
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if !status.is_success() {
        return Err(format!("policy create answered {status}: {response:?}").into());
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

/// A typed policy seeded directly. Provider accounts are scoped coarse, so the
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

async fn create_account(
    app: &Router,
    cookie: &str,
    provider_id: Uuid,
    account: &str,
) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        ACCOUNTS,
        Some(json!({"account": account, "provider_id": provider_id.to_string()})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("provider account create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("account id")?)?)
}

async fn account_rows_named(pool: &sqlx::PgPool, account: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM circuits_provideraccount WHERE account = $1")
            .bind(account)
            .fetch_one(pool)
            .await?,
    )
}

/// The stored metadata this catalog's payload must never rewrite.
async fn account_metadata(
    pool: &sqlx::PgPool,
    id: Uuid,
) -> TestResult<(String, Uuid, Option<Uuid>, Vec<String>, Value, Option<i64>)> {
    Ok(sqlx::query_as(
        "SELECT name, provider_id, owner_id, tags, custom_field_data, external_id \
         FROM circuits_provideraccount WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn provider_account_read_scope_label_and_public_object_read() -> TestResult {
    let harness = isolated_app::harness("pip368_provider_account", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let provider_alpha = create_provider(
        &harness.app,
        &harness.cookie,
        &format!("pa-p-alpha-{suffix}"),
    )
    .await?;
    let provider_beta = create_provider(
        &harness.app,
        &harness.cookie,
        &format!("pa-p-beta-{suffix}"),
    )
    .await?;
    let alpha = create_account(
        &harness.app,
        &harness.cookie,
        provider_alpha,
        &format!("pa-alpha-{suffix}"),
    )
    .await?;
    let beta = create_account(
        &harness.app,
        &harness.cookie,
        provider_beta,
        &format!("pa-beta-{suffix}"),
    )
    .await?;
    let denied = create_account(
        &harness.app,
        &harness.cookie,
        provider_alpha,
        &format!("pa-denied-{suffix}"),
    )
    .await?;
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM circuits_provideraccount")
        .fetch_one(&pool)
        .await?;

    // A resource-level READ plus a row deny: the class is visible except the
    // denied row, and the hidden provider's name is never disclosed.
    let (reader, reader_username) = seed_restricted_user(&pool, "pip368-pa-read").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(reader, &format!("pip368 pa read {reader}"), &["READ"]),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            reader,
            &format!("pip368 pa row deny {reader}"),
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
        &format!("{ACCOUNTS}?limit=100"),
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
        ACCOUNT_LIST_KEYS.to_vec(),
        "the list row is exactly the hydrated provider-account DTO: {row}"
    );
    assert_eq!(row["provider_id"], json!(provider_alpha.to_string()));
    assert_eq!(
        row["provider_name"],
        json!(format!("pa-p-alpha-{suffix}")),
        "a readable provider resolves its label: {row}"
    );

    let searched = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ACCOUNTS}?search=pa-denied-{suffix}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&searched), 0, "the denied row must not match search");

    let empty_offset = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ACCOUNTS}?limit=1&offset=100"),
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
        &format!("{ACCOUNTS}/{denied}"),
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
        &format!("{ACCOUNTS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "an allowed row reads: {detail}");
    assert_eq!(
        response_keys(&detail),
        ACCOUNT_KEYS.to_vec(),
        "the single-object DTO keeps its custom-field column: {detail}"
    );

    // A true public object READ: no resource-level grant at all, only the exact
    // `inventory:<id>` allow, reads that object and its collection page.
    let (object_user, object_username) = seed_restricted_user(&pool, "pip368-pa-object").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            object_user,
            &format!("pip368 pa object read {object_user}"),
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
        &format!("{ACCOUNTS}/{beta}"),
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
        &format!("{ACCOUNTS}?limit=100"),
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
        &format!("{ACCOUNTS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an object outside the grant reads as missing"
    );

    // The provider label has its own read decision: a caller holding only the
    // account class scope keeps the rows and the structural `provider_id` but
    // receives no provider name, and the provider name is not searchable.
    let (label_user, label_username) = seed_restricted_user(&pool, "pip368-pa-label").await?;
    typed_policy(
        &pool,
        label_user,
        &format!("pip368 pa class read {label_user}"),
        "allow",
        "READ",
        ACCOUNT_TOKEN,
    )
    .await?;
    let label_cookie = login(&harness.app, &label_username).await?;
    let hidden_label_page = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{ACCOUNTS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&hidden_label_page),
        db_total as u64,
        "the account class grant sees every account"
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
        &format!("{ACCOUNTS}?search={alpha_provider_name}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&label_search),
        0,
        "the hidden provider name must not be searchable"
    );

    // An independent provider read grant resolves the label, and search/sort then
    // use the projected alias rather than the raw joined name.
    typed_policy(
        &pool,
        label_user,
        &format!("pip368 pa label provider read {label_user}"),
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
        &format!("{ACCOUNTS}?sort=provider&order=asc&limit=100"),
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
        .ok_or("alpha account missing after label grant")?;
    let beta_position = label_ids
        .iter()
        .position(|id| *id == beta.to_string())
        .ok_or("beta account missing after label grant")?;
    assert!(
        alpha_position < beta_position,
        "provider-name ordering is applied through the projected alias: {label_ids:?}"
    );
    let label_search = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{ACCOUNTS}?search={alpha_provider_name}&limit=100"),
        None,
    )
    .await?
    .1;
    assert!(
        item_ids(&label_search).contains(&alpha.to_string()),
        "the readable provider name is searchable"
    );

    // No applicable grant at all is refused, not rendered as an empty page.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-pa-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(&harness.app, &none_cookie, "GET", ACCOUNTS, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no read grant is refused");
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{ACCOUNTS}/{alpha}"),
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
async fn provider_account_create_requires_object_and_provider_read() -> TestResult {
    let harness = isolated_app::harness("pip368_provider_account", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let provider = create_provider(
        &harness.app,
        &harness.cookie,
        &format!("pa-create-p-{suffix}"),
    )
    .await?;

    // Coarse public Create plus the resource-level Read the attached provider
    // needs: the stored row is the response and every column the payload does not
    // own keeps its own default.
    let (public_user, public_username) = seed_restricted_user(&pool, "pip368-pa-public").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            public_user,
            &format!("pip368 pa public create {public_user}"),
            &["CREATE", "READ"],
        ),
    )
    .await?;
    let public_cookie = login(&harness.app, &public_username).await?;
    let account = format!("pa-conditional-{suffix}");
    let (status, created) = request(
        &harness.app,
        &public_cookie,
        "POST",
        ACCOUNTS,
        Some(json!({"account": account, "provider_id": provider.to_string()})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "coarse public create status");
    assert_eq!(created["account"], json!(account));
    assert_eq!(
        response_keys(&created),
        ACCOUNT_KEYS.to_vec(),
        "the create response is exactly the provider-account DTO: {created}"
    );
    assert_eq!(created["name"], json!(""));
    assert_eq!(created["description"], json!(""));
    assert_eq!(created["comments"], json!(""));
    let id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored: (Option<Uuid>, Vec<String>, Value, Option<i64>, bool) = sqlx::query_as(
        "SELECT owner_id, tags, custom_field_data, external_id, piping_synced_at IS NULL \
         FROM circuits_provideraccount WHERE id = $1",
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

    // A duplicate `(provider_id, account)` is the canonical classified conflict.
    let (status, duplicate) = request(
        &harness.app,
        &public_cookie,
        "POST",
        ACCOUNTS,
        Some(json!({"account": account, "provider_id": provider.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a duplicate provider/account pair conflicts: {duplicate}"
    );

    // A class Create grant without Provider READ stores nothing: the newly
    // attached reference needs its own read right.
    let (typed_user, typed_username) = seed_restricted_user(&pool, "pip368-pa-typed").await?;
    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 pa class create {typed_user}"),
        "allow",
        "CREATE",
        ACCOUNT_TOKEN,
    )
    .await?;
    let typed_cookie = login(&harness.app, &typed_username).await?;
    let refused_account = format!("pa-needs-provider-read-{suffix}");
    let (status, refused) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        ACCOUNTS,
        Some(json!({"account": refused_account, "provider_id": provider.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a provider the caller may not read refuses the attachment: {refused}"
    );
    assert_eq!(account_rows_named(&pool, &refused_account).await?, 0);

    // The exact object-scoped Provider READ admits the same create.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &json!({
            "name": format!("pip368 pa provider object read {typed_user}"),
            "effect": "allow",
            "actions": ["READ"],
            "resource_types": ["inventory"],
            "resources": [format!("inventory:{provider}")],
            "subjects": [format!("user:{typed_user}")],
            "enabled": true
        }),
    )
    .await?;
    let (status, allowed) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        ACCOUNTS,
        Some(json!({"account": refused_account, "provider_id": provider.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "an object-scoped provider read admits the attachment: {allowed}"
    );
    assert_eq!(account_rows_named(&pool, &refused_account).await?, 1);

    // No Create grant stores nothing, and an unknown provider is a validation
    // refusal rather than a fabricated reference.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-pa-create-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let none_account = format!("pa-no-create-{suffix}");
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "POST",
        ACCOUNTS,
        Some(json!({"account": none_account, "provider_id": provider.to_string()})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Create grant is refused");
    assert_eq!(account_rows_named(&pool, &none_account).await?, 0);
    let missing_account = format!("pa-missing-provider-{suffix}");
    let (status, missing) = request(
        &harness.app,
        &public_cookie,
        "POST",
        ACCOUNTS,
        Some(json!({"account": missing_account, "provider_id": Uuid::now_v7().to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an unknown provider is refused: {missing}"
    );
    assert_eq!(account_rows_named(&pool, &missing_account).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn provider_account_update_and_delete_keep_metadata_and_mask_secrets() -> TestResult {
    let harness = isolated_app::harness("pip368_provider_account", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("pa-up-p-{suffix}")).await?;
    let other_provider =
        create_provider(&harness.app, &harness.cookie, &format!("pa-up-p2-{suffix}")).await?;
    let account = create_account(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("pa-update-{suffix}"),
    )
    .await?;

    // Stored metadata owned by other domains, on the real row.
    let owner = seed_owner(&pool, "pip368-pa").await?;
    let tag = seed_tag(&pool, "pip368-pa").await?;
    sqlx::query(
        "UPDATE circuits_provideraccount \
         SET owner_id = $2, tags = ARRAY[$3], external_id = 4242, piping_synced_at = now() \
         WHERE id = $1",
    )
    .bind(account)
    .bind(owner)
    .bind(tag.to_string())
    .execute(&pool)
    .await?;

    // A real secret-backed custom field on the provider-account content type,
    // created through the production definition/value services. The definition
    // API cannot author this class (no public CF scope), so the definition is
    // seeded through the owning service: product data, not a policy change.
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'circuits' \
         AND model = 'provideraccount'",
    )
    .fetch_one(&pool)
    .await?;
    let field = format!("provider_account_secret_{}", unique_suffix());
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
    set.insert(field.clone(), json!("provider-account-secret-value"));
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token(ACCOUNT_TOKEN, &set, Default::default())
        .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(account, outcome.secret_intents)
        .await?;
    let raw_before: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM circuits_provideraccount WHERE id = $1")
            .bind(account)
            .fetch_one(&pool)
            .await?;

    // The stored secret is never returned cleartext on the single-object read,
    // and the stored document itself is untouched by any response projection.
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{ACCOUNTS}/{account}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the admin detail read: {detail}");
    assert_eq!(
        response_keys(&detail),
        ACCOUNT_KEYS.to_vec(),
        "the single-object DTO keeps its custom-field column: {detail}"
    );
    assert_eq!(
        detail["custom_fields"][&field],
        json!("****"),
        "the single-object view masks the secret: {detail}"
    );
    let raw_after: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM circuits_provideraccount WHERE id = $1")
            .bind(account)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        raw_after, raw_before,
        "the response projection never rewrites the stored document"
    );

    // Update authority on the class plus a resource-level Read: the stored
    // provider the payload does not change needs no new Provider read right.
    let (update_user, update_username) = seed_restricted_user(&pool, "pip368-pa-update").await?;
    // Class-scoped READ and UPDATE only: a resource-level READ would make every
    // provider readable and hide the reference decision under test.
    typed_policy(
        &pool,
        update_user,
        &format!("pip368 pa class read {update_user}"),
        "allow",
        "READ",
        ACCOUNT_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        update_user,
        &format!("pip368 pa class update {update_user}"),
        "allow",
        "UPDATE",
        ACCOUNT_TOKEN,
    )
    .await?;
    let update_cookie = login(&harness.app, &update_username).await?;

    let renamed = format!("pa-updated-{suffix}");
    let stored_account = format!("pa-account-{suffix}");
    let (status, updated) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{ACCOUNTS}/{account}"),
        Some(json!({
            "account": stored_account,
            "name": renamed,
            "provider_id": provider.to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged provider needs no new read right: {updated}"
    );
    assert_eq!(
        response_keys(&updated),
        ACCOUNT_KEYS.to_vec(),
        "the update response is exactly the provider-account DTO: {updated}"
    );
    assert_eq!(updated["name"], json!(renamed));
    assert_eq!(
        updated["custom_fields"][&field],
        json!("****"),
        "the update view masks the secret: {updated}"
    );
    let stored = account_metadata(&pool, account).await?;
    assert_eq!(stored.0, renamed);
    assert_eq!(stored.1, provider, "the stored provider is unchanged");
    assert_eq!(stored.2, Some(owner), "the owner is conserved");
    assert_eq!(stored.3, vec![tag.to_string()], "tags are conserved");
    assert_eq!(
        stored.4, raw_before,
        "the custom-field document is conserved"
    );
    assert_eq!(stored.5, Some(4242), "the import watermark is conserved");

    // A changed provider is a new reference: without a read right it refuses and
    // changes nothing; an object-scoped allow then applies it.
    let (status, refused) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{ACCOUNTS}/{account}"),
        Some(json!({
            "account": stored_account,
            "provider_id": other_provider.to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a provider the caller may not read refuses the change: {refused}"
    );
    let after_refusal = account_metadata(&pool, account).await?;
    assert_eq!(
        after_refusal.1, provider,
        "the stored FK is unchanged after a refused provider change"
    );

    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            update_user,
            &format!("pip368 pa provider object read {update_user}"),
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
        &format!("{ACCOUNTS}/{account}"),
        Some(json!({
            "account": stored_account,
            "name": renamed,
            "description": "kept description",
            "comments": "kept comment",
            "provider_id": other_provider.to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the narrow provider read applies: {moved}"
    );
    assert_eq!(moved["provider_id"], json!(other_provider.to_string()));

    // This catalog's PUT replaces the payload columns: an explicit `null` and an
    // omission both store the empty string.
    let (status, cleared) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{ACCOUNTS}/{account}"),
        Some(json!({
            "account": stored_account,
            "name": null,
            "comments": null,
            "provider_id": other_provider.to_string()
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "null and omission are accepted");
    assert_eq!(
        cleared["name"],
        json!(""),
        "an explicit null clears the name"
    );
    assert_eq!(
        cleared["comments"],
        json!(""),
        "an explicit null clears the comment"
    );
    assert_eq!(
        cleared["description"],
        json!(""),
        "an omitted description is stored as the empty string"
    );

    // Delete is itself the authority: Delete-only removes the row, a repeat keeps
    // this catalog's authorized 404, and no Delete grant is refused even when the
    // id is absent.
    let (delete_user, delete_username) = seed_restricted_user(&pool, "pip368-pa-delete").await?;
    typed_policy(
        &pool,
        delete_user,
        &format!("pip368 pa class delete {delete_user}"),
        "allow",
        "DELETE",
        ACCOUNT_TOKEN,
    )
    .await?;
    let delete_cookie = login(&harness.app, &delete_username).await?;
    let (status, _) = request(
        &harness.app,
        &delete_cookie,
        "DELETE",
        &format!("{ACCOUNTS}/{account}"),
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
        &format!("{ACCOUNTS}/{account}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an authorized repeat delete keeps this catalog's 404"
    );
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-pa-del-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "DELETE",
        &format!("{ACCOUNTS}/{account}"),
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
async fn provider_account_bulk_is_per_item_and_not_atomic() -> TestResult {
    let harness = isolated_app::harness("pip368_provider_account", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let provider = create_provider(
        &harness.app,
        &harness.cookie,
        &format!("pa-bulk-p-{suffix}"),
    )
    .await?;
    let existing = format!("pa-bulk-existing-{suffix}");
    create_account(&harness.app, &harness.cookie, provider, &existing).await?;

    let first = format!("pa-bulk-a-{suffix}");
    let second = format!("pa-bulk-b-{suffix}");
    let orphan = format!("pa-bulk-orphan-{suffix}");

    // A real `UNIQUE (provider_id, account)` conflict and an unknown provider are
    // per-item outcomes: the allowed siblings keep their rows.
    let (status, body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{ACCOUNTS}/bulk"),
        Some(json!({"items": [
            {"account": first, "provider_id": provider.to_string()},
            {"account": existing, "provider_id": provider.to_string()},
            {"account": second, "provider_id": provider.to_string(), "name": "second"},
            {"account": orphan, "provider_id": Uuid::now_v7().to_string()}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk status: {body}");
    let created = body["created"].as_array().ok_or("created array")?.clone();
    assert_eq!(created.len(), 2, "both allowed items are reported: {body}");
    assert_eq!(
        response_keys(&created[1]),
        ACCOUNT_KEYS.to_vec(),
        "a bulk item is exactly the provider-account DTO: {}",
        created[1]
    );
    assert_eq!(created[1]["name"], json!("second"));
    let errors = body["errors"].as_array().ok_or("errors array")?.clone();
    assert_eq!(errors.len(), 2, "both refusals are indexed: {body}");
    let indices: Vec<u64> = errors
        .iter()
        .filter_map(|error| error["index"].as_u64())
        .collect();
    assert_eq!(indices, vec![2, 4], "errors carry the 1-based row index");
    assert_eq!(account_rows_named(&pool, &first).await?, 1);
    assert_eq!(account_rows_named(&pool, &second).await?, 1);
    assert_eq!(
        account_rows_named(&pool, &orphan).await?,
        0,
        "the missing-provider item stores nothing"
    );

    // Per-item authority: a caller with the class Create decision but no Provider
    // read stores neither item, and the item-level refusal is indexed rather than
    // a collection-wide veto that hides which row failed.
    let (typed_user, typed_username) = seed_restricted_user(&pool, "pip368-pa-bulk").await?;
    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 pa bulk create {typed_user}"),
        "allow",
        "CREATE",
        ACCOUNT_TOKEN,
    )
    .await?;
    let typed_cookie = login(&harness.app, &typed_username).await?;
    let denied_a = format!("pa-bulk-denied-a-{suffix}");
    let denied_b = format!("pa-bulk-denied-b-{suffix}");
    let (status, denied) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        &format!("{ACCOUNTS}/bulk"),
        Some(json!({"items": [
            {"account": denied_a, "provider_id": provider.to_string()},
            {"account": denied_b, "provider_id": provider.to_string()}
        ]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a per-item refusal keeps the batch envelope: {denied}"
    );
    assert!(
        denied["created"].as_array().is_some_and(Vec::is_empty),
        "no item is created: {denied}"
    );
    assert_eq!(
        denied["errors"].as_array().map(Vec::len),
        Some(2),
        "each refused item reports its own index: {denied}"
    );
    assert_eq!(account_rows_named(&pool, &denied_a).await?, 0);
    assert_eq!(account_rows_named(&pool, &denied_b).await?, 0);

    // The same caller with the provider's own Read right creates both items.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            typed_user,
            &format!("pip368 pa bulk provider read {typed_user}"),
            "allow",
            "READ",
            provider,
        ),
    )
    .await?;
    let (status, allowed) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        &format!("{ACCOUNTS}/bulk"),
        Some(json!({"items": [
            {"account": denied_a, "provider_id": provider.to_string()},
            {"account": denied_b, "provider_id": provider.to_string()}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the allowed batch: {allowed}");
    assert_eq!(
        allowed["created"].as_array().map(Vec::len),
        Some(2),
        "both items are created: {allowed}"
    );
    assert_eq!(account_rows_named(&pool, &denied_a).await?, 1);
    assert_eq!(account_rows_named(&pool, &denied_b).await?, 1);

    // Malformed item input is still a request-level validation refusal.
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{ACCOUNTS}/bulk"),
        Some(json!({"items": [{"account": "x", "provider_id": "not-a-uuid"}]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "per-item validation keeps the batch"
    );
    assert_eq!(account_rows_named(&pool, "x").await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn provider_account_delete_blocked_by_real_circuit_and_virtual_circuit() -> TestResult {
    let harness = isolated_app::harness("pip368_provider_account", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("pa-del-p-{suffix}")).await?;
    let account = create_account(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("pa-inbound-{suffix}"),
    )
    .await?;

    // Real NetBox-schema circuit rows through the actual DDL columns; their
    // `provider_account_id` is the real blocking foreign key, never a fabricated
    // UUID.
    let circuit_type_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_circuittype \
         (id, custom_field_data, name, slug, description, color, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '9e9e9e', '')",
    )
    .bind(circuit_type_id)
    .bind(format!("pa-circuit-type-{suffix}"))
    .execute(&pool)
    .await?;
    let circuit_id = Uuid::now_v7();
    let cid = format!("pa-circuit-{suffix}");
    sqlx::query(
        "INSERT INTO circuits_circuit \
         (id, custom_field_data, cid, status, description, comments, provider_id, type_id, \
          provider_account_id) \
         VALUES ($1, '{}'::jsonb, $2, 'active', '', '', $3, $4, $5)",
    )
    .bind(circuit_id)
    .bind(&cid)
    .bind(provider)
    .bind(circuit_type_id)
    .bind(account)
    .execute(&pool)
    .await?;
    let virtual_type_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_virtualcircuittype \
         (id, custom_field_data, name, slug, description, color, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '9e9e9e', '')",
    )
    .bind(virtual_type_id)
    .bind(format!("pa-vc-type-{suffix}"))
    .execute(&pool)
    .await?;
    let network_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_providernetwork \
         (id, custom_field_data, name, provider_id, service_id, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, '', '', '')",
    )
    .bind(network_id)
    .bind(format!("pa-network-{suffix}"))
    .bind(provider)
    .execute(&pool)
    .await?;
    let virtual_id = Uuid::now_v7();
    let virtual_cid = format!("pa-vc-{suffix}");
    sqlx::query(
        "INSERT INTO circuits_virtualcircuit \
         (id, custom_field_data, description, comments, cid, status, provider_network_id, \
          provider_account_id, type_id) \
         VALUES ($1, '{}'::jsonb, '', '', $2, 'active', $3, $4, $5)",
    )
    .bind(virtual_id)
    .bind(&virtual_cid)
    .bind(network_id)
    .bind(account)
    .bind(virtual_type_id)
    .execute(&pool)
    .await?;

    // A caller with Delete authority and no READ: the block is refused privately.
    let (private_user, private_username) =
        seed_restricted_user(&pool, "pip368-pa-del-private").await?;
    typed_policy(
        &pool,
        private_user,
        &format!("pip368 pa delete private {private_user}"),
        "allow",
        "DELETE",
        ACCOUNT_TOKEN,
    )
    .await?;
    let private_cookie = login(&harness.app, &private_username).await?;
    let (status, body) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{ACCOUNTS}/{account}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a referenced account is blocked"
    );
    assert_eq!(body["code"], json!("CONFLICT"), "private refusal: {body}");
    assert!(
        body["details"].is_null(),
        "the private refusal carries no blocker projection: {body}"
    );
    assert!(
        !body.to_string().contains(&circuit_id.to_string())
            && !body.to_string().contains(&cid)
            && !body.to_string().contains(&virtual_id.to_string())
            && !body.to_string().contains(&virtual_cid),
        "the refusal must not expose the referencing circuits: {body}"
    );

    // A caller that may READ the blockers sees the structured groups.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-pa-del-reader").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            reader_user,
            &format!("pip368 pa delete reader {reader_user}"),
            &["READ"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        reader_user,
        &format!("pip368 pa delete reader allow {reader_user}"),
        "allow",
        "DELETE",
        ACCOUNT_TOKEN,
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, body) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{ACCOUNTS}/{account}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "the readable block: {body}");
    let blockers = body["details"]["blockers"]
        .as_array()
        .ok_or_else(|| format!("blocker groups missing: {body}"))?
        .clone();
    for (table, example_id) in [
        ("circuits_circuit", circuit_id),
        ("circuits_virtualcircuit", virtual_id),
    ] {
        assert!(
            blockers.iter().any(|group| group["table"] == json!(table)
                && group["examples"].as_array().is_some_and(|examples| examples
                    .iter()
                    .any(|example| example["id"] == json!(example_id.to_string())))),
            "the readable refusal names the referencing {table}: {body}"
        );
    }
    let account_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_provideraccount WHERE id = $1")
            .bind(account)
            .fetch_one(&pool)
            .await?;
    let circuit_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuit WHERE id = $1")
            .bind(circuit_id)
            .fetch_one(&pool)
            .await?;
    let virtual_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_virtualcircuit WHERE id = $1")
            .bind(virtual_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(account_rows, 1, "the blocked account is retained");
    assert_eq!(circuit_rows, 1, "the inbound circuit is retained");
    assert_eq!(virtual_rows, 1, "the inbound virtual circuit is retained");

    // With no referencing row left, the authorized delete removes the account and
    // a repeat keeps this catalog's 404.
    sqlx::query("DELETE FROM circuits_circuit WHERE id = $1")
        .bind(circuit_id)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM circuits_virtualcircuit WHERE id = $1")
        .bind(virtual_id)
        .execute(&pool)
        .await?;
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{ACCOUNTS}/{account}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "the unreferenced account deletes"
    );
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{ACCOUNTS}/{account}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the authorized missing delete is 404"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
