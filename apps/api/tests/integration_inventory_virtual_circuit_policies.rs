//! PIP-368: virtual-circuit (`circuits.virtualcircuit`) reads are filtered by the
//! caller's typed Inventory row predicate, each hydrated reference label
//! (`provider_network_name`, `type_name`, `provider_account_name`, `tenant_name`)
//! is decided by the referenced class's own typed predicate, and every mutation
//! is decided by the canonical authorizer inside the repository's write
//! transaction — no coarse Inventory preflight stands in for a per-object
//! decision.
//!
//! The route mount is `/api/v1/inventory/virtual-circuits`. The class is a
//! registered coarse public type: the classifier derives its row across the
//! object-reference registry with no attribute keys and there is no explicit
//! policy row, so the typed `object_type` fixtures below are seeded directly and
//! labelled — that shape is not publicly authorable and the matrix is unchanged.
//!
//! The payload owns `cid`, `status`, `provider_network_id`, `type_id`,
//! `provider_account_id`, `tenant_id`, `description` and `comments` only.
//! `owner_id`, `tags`, the custom-field document and the import watermark
//! (`external_id`, `piping_synced_at`) are not in the request body and are
//! asserted unchanged. `description` and `comments` are `NOT NULL` without a
//! schema default, so an omitted or explicit-`null` value replaces the stored
//! value with the empty string (this catalog's existing PUT semantics).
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

const CIRCUITS: &str = "/api/v1/inventory/virtual-circuits";
const PROVIDERS: &str = "/api/v1/inventory/providers";
const NETWORKS: &str = "/api/v1/inventory/provider-networks";
const ACCOUNTS: &str = "/api/v1/inventory/provider-accounts";
const TYPES: &str = "/api/v1/inventory/virtual-circuit-types";
const TENANTS: &str = "/api/v1/inventory/tenants";
const GROUPS: &str = "/api/v1/inventory/circuit-groups";
const ASSIGNMENTS: &str = "/api/v1/inventory/circuit-group-assignments";
const TERMINATIONS: &str = "/api/v1/inventory/virtual-circuit-terminations";
const CIRCUIT_TOKEN: &str = "circuits.virtualcircuit";
const NETWORK_TOKEN: &str = "circuits.providernetwork";
const TYPE_TOKEN: &str = "circuits.virtualcircuittype";
const ACCOUNT_TOKEN: &str = "circuits.provideraccount";
const TENANT_TOKEN: &str = "tenancy.tenant";

/// The exact single-object surface: the payload columns, the read-only identity
/// and the canonical masked custom-field view. A virtual circuit carries no
/// `owner_id`, no `tags` and no derived count on this route.
const CIRCUIT_KEYS: [&str; 10] = [
    "cid",
    "comments",
    "custom_fields",
    "description",
    "id",
    "provider_account_id",
    "provider_network_id",
    "status",
    "tenant_id",
    "type_id",
];

/// The hydrated list row: the same surface minus the custom-field view (this
/// collection row has no custom-field column) plus the four reference labels.
const CIRCUIT_LIST_KEYS: [&str; 13] = [
    "cid",
    "comments",
    "description",
    "id",
    "provider_account_id",
    "provider_account_name",
    "provider_network_id",
    "provider_network_name",
    "status",
    "tenant_id",
    "tenant_name",
    "type_id",
    "type_name",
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

/// A typed policy seeded directly. Virtual circuits are scoped coarse, so the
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
        Some(json!({
            "account": account,
            "name": account,
            "provider_id": provider_id.to_string()
        })),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("provider account create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("account id")?)?)
}

async fn create_type(app: &Router, cookie: &str, name: &str) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        TYPES,
        Some(json!({"name": name, "slug": name})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("virtual circuit type create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("type id")?)?)
}

async fn create_tenant(app: &Router, cookie: &str, name: &str) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        TENANTS,
        Some(json!({"name": name, "slug": name})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("tenant create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("tenant id")?)?)
}

struct CircuitRefs {
    network: Uuid,
    r#type: Uuid,
    account: Option<Uuid>,
    tenant: Option<Uuid>,
}

async fn create_circuit(
    app: &Router,
    cookie: &str,
    cid: &str,
    refs: &CircuitRefs,
) -> TestResult<Uuid> {
    let mut body = json!({
        "cid": cid,
        "status": "active",
        "provider_network_id": refs.network.to_string(),
        "type_id": refs.r#type.to_string(),
    });
    if let Some(account) = refs.account {
        body["provider_account_id"] = json!(account.to_string());
    }
    if let Some(tenant) = refs.tenant {
        body["tenant_id"] = json!(tenant.to_string());
    }
    let (status, created) = request(app, cookie, "POST", CIRCUITS, Some(body)).await?;
    if status != StatusCode::CREATED {
        return Err(format!("virtual circuit create answered {status}: {created}").into());
    }
    Ok(Uuid::parse_str(
        created["id"].as_str().ok_or("circuit id")?,
    )?)
}

async fn circuit_rows_with_cid(pool: &sqlx::PgPool, cid: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM circuits_virtualcircuit WHERE cid = $1")
            .bind(cid)
            .fetch_one(pool)
            .await?,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_circuit_read_scope_and_reference_labels() -> TestResult {
    let harness = isolated_app::harness("pip368_virtual_circuit", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let provider_alpha =
        create_provider(&harness.app, &harness.cookie, &format!("vc-p-a-{suffix}")).await?;
    let provider_beta =
        create_provider(&harness.app, &harness.cookie, &format!("vc-p-b-{suffix}")).await?;
    let network_alpha = create_network(
        &harness.app,
        &harness.cookie,
        provider_alpha,
        &format!("vc-net-alpha-{suffix}"),
    )
    .await?;
    let network_beta = create_network(
        &harness.app,
        &harness.cookie,
        provider_beta,
        &format!("vc-net-beta-{suffix}"),
    )
    .await?;
    let type_alpha = create_type(
        &harness.app,
        &harness.cookie,
        &format!("vc-type-a-{suffix}"),
    )
    .await?;
    let type_beta = create_type(
        &harness.app,
        &harness.cookie,
        &format!("vc-type-b-{suffix}"),
    )
    .await?;
    let account_alpha = create_account(
        &harness.app,
        &harness.cookie,
        provider_alpha,
        &format!("vc-acc-a-{suffix}"),
    )
    .await?;
    let tenant_alpha = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("vc-tenant-a-{suffix}"),
    )
    .await?;
    let tenant_beta = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("vc-tenant-b-{suffix}"),
    )
    .await?;

    let alpha = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("vc-alpha-{suffix}"),
        &CircuitRefs {
            network: network_alpha,
            r#type: type_alpha,
            account: Some(account_alpha),
            tenant: Some(tenant_alpha),
        },
    )
    .await?;
    let beta = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("vc-beta-{suffix}"),
        &CircuitRefs {
            network: network_beta,
            r#type: type_beta,
            account: None,
            tenant: Some(tenant_beta),
        },
    )
    .await?;
    let denied = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("vc-denied-{suffix}"),
        &CircuitRefs {
            network: network_alpha,
            r#type: type_alpha,
            account: Some(account_alpha),
            tenant: Some(tenant_alpha),
        },
    )
    .await?;
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM circuits_virtualcircuit")
        .fetch_one(&pool)
        .await?;

    // A resource-level READ plus a row deny: the class is visible except the
    // denied row, and no reference label is disclosed through it.
    let (reader, reader_username) = seed_restricted_user(&pool, "pip368-vc-read").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(reader, &format!("pip368 vc read {reader}"), &["READ"]),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            reader,
            &format!("pip368 vc row deny {reader}"),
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
        &format!("{CIRCUITS}?limit=100"),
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
        CIRCUIT_LIST_KEYS.to_vec(),
        "the list row is exactly the hydrated virtual-circuit DTO: {row}"
    );
    assert_eq!(row["provider_network_id"], json!(network_alpha.to_string()));
    assert_eq!(row["type_id"], json!(type_alpha.to_string()));
    assert_eq!(row["provider_account_id"], json!(account_alpha.to_string()));
    assert_eq!(row["tenant_id"], json!(tenant_alpha.to_string()));

    let searched = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CIRCUITS}?search=vc-denied-{suffix}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&searched), 0, "the denied row must not match search");

    let empty_offset = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CIRCUITS}?limit=1&offset=100"),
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
        &format!("{CIRCUITS}/{denied}"),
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
        &format!("{CIRCUITS}/{alpha}"),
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
        CIRCUIT_KEYS.to_vec(),
        "the detail is exactly the virtual-circuit DTO: {detail}"
    );

    // The true public single-object grant: READ on `inventory:<one id>` with no
    // resource-level read at all. The collection renders exactly that row.
    let (object_user, object_username) = seed_restricted_user(&pool, "pip368-vc-object").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            object_user,
            &format!("pip368 vc object read {object_user}"),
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
        &format!("{CIRCUITS}/{beta}"),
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
        &format!("{CIRCUITS}?limit=100"),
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
        &format!("{CIRCUITS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an object outside the grant reads as missing"
    );

    // Each label has its own read decision: a caller holding only the
    // virtual-circuit class scope keeps the rows and every structural reference id
    // but receives no reference name, and no reference name is searchable.
    let (label_user, label_username) = seed_restricted_user(&pool, "pip368-vc-label").await?;
    typed_policy(
        &pool,
        label_user,
        &format!("pip368 vc class read {label_user}"),
        "allow",
        "READ",
        CIRCUIT_TOKEN,
    )
    .await?;
    let label_cookie = login(&harness.app, &label_username).await?;
    let hidden_labels = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{CIRCUITS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&hidden_labels),
        db_total as u64,
        "the class grant sees every virtual circuit"
    );
    let hidden_row = item(&hidden_labels, alpha);
    assert_eq!(
        hidden_row["provider_network_id"],
        json!(network_alpha.to_string()),
        "the structural network id stays visible: {hidden_row}"
    );
    assert_eq!(hidden_row["type_id"], json!(type_alpha.to_string()));
    assert_eq!(
        hidden_row["provider_account_id"],
        json!(account_alpha.to_string())
    );
    assert_eq!(hidden_row["tenant_id"], json!(tenant_alpha.to_string()));
    for label in [
        "provider_network_name",
        "type_name",
        "provider_account_name",
        "tenant_name",
    ] {
        assert!(
            hidden_row[label].is_null(),
            "{label} must stay hidden without its own grant: {hidden_row}"
        );
    }
    let network_name: String =
        sqlx::query_scalar("SELECT name FROM circuits_providernetwork WHERE id = $1")
            .bind(network_alpha)
            .fetch_one(&pool)
            .await?;
    let hidden_search = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{CIRCUITS}?search={network_name}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&hidden_search),
        0,
        "the hidden network name must not be searchable"
    );
    let tenant_name: String = sqlx::query_scalar("SELECT name FROM tenancy_tenant WHERE id = $1")
        .bind(tenant_alpha)
        .fetch_one(&pool)
        .await?;
    let hidden_tenant_search = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{CIRCUITS}?search={tenant_name}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&hidden_tenant_search),
        0,
        "the hidden tenant name must not be searchable"
    );

    // Independent grants for two reference classes resolve exactly those two
    // labels; search and ordering then use the projected aliases rather than the
    // raw joined names.
    typed_policy(
        &pool,
        label_user,
        &format!("pip368 vc label network read {label_user}"),
        "allow",
        "READ",
        NETWORK_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        label_user,
        &format!("pip368 vc label tenant read {label_user}"),
        "allow",
        "READ",
        TENANT_TOKEN,
    )
    .await?;
    bump_policy_cache().await?;
    let labelled_page = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{CIRCUITS}?sort=provider_network&order=asc&limit=100"),
        None,
    )
    .await?
    .1;
    let labelled_row = item(&labelled_page, alpha);
    assert_eq!(
        labelled_row["provider_network_name"],
        json!(network_name),
        "the readable network resolves its label: {labelled_row}"
    );
    assert_eq!(labelled_row["tenant_name"], json!(tenant_name));
    assert!(
        labelled_row["type_name"].is_null() && labelled_row["provider_account_name"].is_null(),
        "an unreadable reference class still contributes no label: {labelled_row}"
    );
    let listed = item_ids(&labelled_page);
    let alpha_position = listed
        .iter()
        .position(|id| *id == alpha.to_string())
        .ok_or("alpha circuit missing after label grant")?;
    let beta_position = listed
        .iter()
        .position(|id| *id == beta.to_string())
        .ok_or("beta circuit missing after label grant")?;
    let alpha_network: String =
        sqlx::query_scalar("SELECT name FROM circuits_providernetwork WHERE id = $1")
            .bind(network_alpha)
            .fetch_one(&pool)
            .await?;
    let beta_network: String =
        sqlx::query_scalar("SELECT name FROM circuits_providernetwork WHERE id = $1")
            .bind(network_beta)
            .fetch_one(&pool)
            .await?;
    assert!(
        alpha_network < beta_network,
        "the fixture network names must order deterministically"
    );
    assert!(
        alpha_position < beta_position,
        "network-name ordering is applied through the projected alias: {listed:?}"
    );
    let label_search = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{CIRCUITS}?search={network_name}&limit=100"),
        None,
    )
    .await?
    .1;
    assert!(
        item_ids(&label_search).contains(&alpha.to_string()),
        "the readable network name is searchable"
    );

    // No applicable grant at all is refused, not rendered as an empty page.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-vc-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(&harness.app, &none_cookie, "GET", CIRCUITS, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no read grant is refused");
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{CIRCUITS}/{alpha}"),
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
async fn virtual_circuit_create_requires_object_and_every_reference_read() -> TestResult {
    let harness = isolated_app::harness("pip368_virtual_circuit", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("vc-c-p-{suffix}")).await?;
    let network = create_network(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("vc-c-net-{suffix}"),
    )
    .await?;
    let other_network = create_network(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("vc-c-net2-{suffix}"),
    )
    .await?;
    let circuit_type = create_type(
        &harness.app,
        &harness.cookie,
        &format!("vc-c-type-{suffix}"),
    )
    .await?;
    let account = create_account(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("vc-c-acc-{suffix}"),
    )
    .await?;
    let tenant = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("vc-c-tenant-{suffix}"),
    )
    .await?;

    // Coarse public Create plus the resource-level Read every attached reference
    // needs: the stored row is the response and every column the payload does not
    // own keeps its own default.
    let (public_user, public_username) = seed_restricted_user(&pool, "pip368-vc-public").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            public_user,
            &format!("pip368 vc public create {public_user}"),
            &["CREATE", "READ"],
        ),
    )
    .await?;
    let public_cookie = login(&harness.app, &public_username).await?;
    let cid = format!("vc-conditional-{suffix}");
    let (status, created) = request(
        &harness.app,
        &public_cookie,
        "POST",
        CIRCUITS,
        Some(json!({
            "cid": cid,
            "status": "active",
            "provider_network_id": network.to_string(),
            "type_id": circuit_type.to_string()
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "coarse public create status");
    assert_eq!(created["cid"], json!(cid));
    assert_eq!(
        response_keys(&created),
        CIRCUIT_KEYS.to_vec(),
        "the create response is exactly the virtual-circuit DTO: {created}"
    );
    assert_eq!(created["description"], json!(""));
    assert_eq!(created["comments"], json!(""));
    assert!(created["provider_account_id"].is_null());
    assert!(created["tenant_id"].is_null());
    assert!(
        created["custom_fields"].is_object(),
        "the empty custom-field view is an object: {created}"
    );
    let id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored: (Option<Uuid>, Vec<String>, Value, Option<i64>, bool) = sqlx::query_as(
        "SELECT owner_id, tags, custom_field_data, external_id, piping_synced_at IS NULL \
         FROM circuits_virtualcircuit WHERE id = $1",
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

    // The real DDL uniqueness is `(provider_network_id, cid)`: a duplicate on the
    // same network conflicts, the same cid on another network is stored.
    let (status, duplicate) = request(
        &harness.app,
        &public_cookie,
        "POST",
        CIRCUITS,
        Some(json!({
            "cid": cid,
            "status": "active",
            "provider_network_id": network.to_string(),
            "type_id": circuit_type.to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a duplicate network/cid pair conflicts: {duplicate}"
    );
    let (status, same_cid) = request(
        &harness.app,
        &public_cookie,
        "POST",
        CIRCUITS,
        Some(json!({
            "cid": cid,
            "status": "planned",
            "provider_network_id": other_network.to_string(),
            "type_id": circuit_type.to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the same cid on another network is a distinct circuit: {same_cid}"
    );

    // A class Create grant without the reference reads stores nothing: every
    // newly attached reference needs its own read right.
    let (typed_user, typed_username) = seed_restricted_user(&pool, "pip368-vc-typed").await?;
    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 vc class create {typed_user}"),
        "allow",
        "CREATE",
        CIRCUIT_TOKEN,
    )
    .await?;
    let typed_cookie = login(&harness.app, &typed_username).await?;
    let refused_cid = format!("vc-needs-reference-read-{suffix}");
    let full_payload = json!({
        "cid": refused_cid,
        "status": "active",
        "provider_network_id": network.to_string(),
        "type_id": circuit_type.to_string(),
        "provider_account_id": account.to_string(),
        "tenant_id": tenant.to_string()
    });
    let (status, refused) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        CIRCUITS,
        Some(full_payload.clone()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable network refuses the attachment: {refused}"
    );
    assert_eq!(circuit_rows_with_cid(&pool, &refused_cid).await?, 0);

    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 vc class create network read {typed_user}"),
        "allow",
        "READ",
        NETWORK_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 vc class create type read {typed_user}"),
        "allow",
        "READ",
        TYPE_TOKEN,
    )
    .await?;
    bump_policy_cache().await?;
    let (status, refused) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        CIRCUITS,
        Some(full_payload.clone()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable provider account refuses the attachment: {refused}"
    );
    assert_eq!(circuit_rows_with_cid(&pool, &refused_cid).await?, 0);

    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 vc class create account read {typed_user}"),
        "allow",
        "READ",
        ACCOUNT_TOKEN,
    )
    .await?;
    bump_policy_cache().await?;
    let (status, refused) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        CIRCUITS,
        Some(full_payload.clone()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable tenant refuses the attachment: {refused}"
    );
    assert_eq!(circuit_rows_with_cid(&pool, &refused_cid).await?, 0);

    // An independent exact grant on the tenant completes the set of independent
    // reference reads; only then is the row stored.
    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 vc class create tenant read {typed_user}"),
        "allow",
        "READ",
        TENANT_TOKEN,
    )
    .await?;
    bump_policy_cache().await?;
    let (status, allowed) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        CIRCUITS,
        Some(full_payload),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "every independent reference read admits the attachment: {allowed}"
    );
    assert_eq!(allowed["provider_network_id"], json!(network.to_string()));
    assert_eq!(allowed["type_id"], json!(circuit_type.to_string()));
    assert_eq!(allowed["provider_account_id"], json!(account.to_string()));
    assert_eq!(allowed["tenant_id"], json!(tenant.to_string()));
    assert_eq!(circuit_rows_with_cid(&pool, &refused_cid).await?, 1);

    // An unknown reference is a validation refusal rather than a fabricated
    // reference, and it stores nothing.
    let missing_cid = format!("vc-missing-network-{suffix}");
    let (status, missing) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        CIRCUITS,
        Some(json!({
            "cid": missing_cid,
            "status": "active",
            "provider_network_id": Uuid::now_v7().to_string(),
            "type_id": circuit_type.to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an unknown provider network is refused: {missing}"
    );
    assert_eq!(circuit_rows_with_cid(&pool, &missing_cid).await?, 0);

    // No Create grant stores nothing at all.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-vc-create-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let none_cid = format!("vc-no-create-{suffix}");
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "POST",
        CIRCUITS,
        Some(json!({
            "cid": none_cid,
            "status": "active",
            "provider_network_id": network.to_string(),
            "type_id": circuit_type.to_string()
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Create grant is refused");
    assert_eq!(circuit_rows_with_cid(&pool, &none_cid).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_circuit_update_and_delete_keep_metadata_and_mask_secrets() -> TestResult {
    let harness = isolated_app::harness("pip368_virtual_circuit", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("vc-u-p-{suffix}")).await?;
    let network = create_network(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("vc-u-net-{suffix}"),
    )
    .await?;
    let circuit_type = create_type(
        &harness.app,
        &harness.cookie,
        &format!("vc-u-type-{suffix}"),
    )
    .await?;
    let account = create_account(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("vc-u-acc-{suffix}"),
    )
    .await?;
    let other_account = create_account(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("vc-u-acc2-{suffix}"),
    )
    .await?;
    let tenant = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("vc-u-tenant-{suffix}"),
    )
    .await?;
    let circuit = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("vc-update-{suffix}"),
        &CircuitRefs {
            network,
            r#type: circuit_type,
            account: Some(account),
            tenant: Some(tenant),
        },
    )
    .await?;

    // Stored metadata owned by other domains, on the real row.
    let owner = seed_owner(&pool, "pip368-vc").await?;
    let tag = seed_tag(&pool, "pip368-vc").await?;
    sqlx::query(
        "UPDATE circuits_virtualcircuit \
         SET owner_id = $2, tags = ARRAY[$3], external_id = 4242, piping_synced_at = now() \
         WHERE id = $1",
    )
    .bind(circuit)
    .bind(owner)
    .bind(tag.to_string())
    .execute(&pool)
    .await?;

    // A real secret-backed custom field on the virtual-circuit content type,
    // created through the production definition/value services: product data, not
    // a policy change.
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'circuits' \
         AND model = 'virtualcircuit'",
    )
    .fetch_one(&pool)
    .await?;
    let field = format!("virtual_circuit_secret_{}", unique_suffix());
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
    set.insert(field.clone(), json!("virtual-circuit-secret-value"));
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token(CIRCUIT_TOKEN, &set, Default::default())
        .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(circuit, outcome.secret_intents)
        .await?;
    let raw_before: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM circuits_virtualcircuit WHERE id = $1")
            .bind(circuit)
            .fetch_one(&pool)
            .await?;

    // The stored secret is never returned cleartext on the single-object read, and
    // the stored document itself is untouched by any response projection.
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{CIRCUITS}/{circuit}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the admin detail read: {detail}");
    assert_eq!(
        response_keys(&detail),
        CIRCUIT_KEYS.to_vec(),
        "the single-object DTO keeps its custom-field column: {detail}"
    );
    assert_eq!(
        detail["custom_fields"][&field],
        json!("****"),
        "the single-object view masks the stored secret: {detail}"
    );
    let raw_after: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM circuits_virtualcircuit WHERE id = $1")
            .bind(circuit)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        raw_after, raw_before,
        "the response projection never rewrites the stored document"
    );

    // Update authority on the class plus class Read only: a resource-level Read
    // would make every reference readable and hide the reference decision.
    let (update_user, update_username) = seed_restricted_user(&pool, "pip368-vc-update").await?;
    typed_policy(
        &pool,
        update_user,
        &format!("pip368 vc class read {update_user}"),
        "allow",
        "READ",
        CIRCUIT_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        update_user,
        &format!("pip368 vc class update {update_user}"),
        "allow",
        "UPDATE",
        CIRCUIT_TOKEN,
    )
    .await?;
    let update_cookie = login(&harness.app, &update_username).await?;

    let renamed = format!("vc-updated-{suffix}");
    let (status, updated) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{CIRCUITS}/{circuit}"),
        Some(json!({
            "cid": renamed,
            "status": "active",
            "provider_network_id": network.to_string(),
            "type_id": circuit_type.to_string(),
            "provider_account_id": account.to_string(),
            "tenant_id": tenant.to_string(),
            "description": "new description",
            "comments": "new comment"
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "unchanged references need no new read right: {updated}"
    );
    assert_eq!(
        response_keys(&updated),
        CIRCUIT_KEYS.to_vec(),
        "the update response is exactly the virtual-circuit DTO: {updated}"
    );
    assert_eq!(updated["cid"], json!(renamed));
    assert_eq!(
        updated["custom_fields"][&field],
        json!("****"),
        "the update view masks the stored secret: {updated}"
    );
    let stored: (
        String,
        String,
        String,
        Uuid,
        Uuid,
        Option<Uuid>,
        Option<Uuid>,
        Option<Uuid>,
        Vec<String>,
        Value,
        Option<i64>,
    ) = sqlx::query_as(
        "SELECT cid, description, comments, provider_network_id, type_id, \
             provider_account_id, tenant_id, owner_id, tags, custom_field_data, external_id \
         FROM circuits_virtualcircuit WHERE id = $1",
    )
    .bind(circuit)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored.0, renamed);
    assert_eq!(stored.1, "new description");
    assert_eq!(stored.2, "new comment");
    assert_eq!(stored.3, network, "the stored network is unchanged");
    assert_eq!(stored.4, circuit_type, "the stored type is unchanged");
    assert_eq!(stored.5, Some(account));
    assert_eq!(stored.6, Some(tenant));
    assert_eq!(stored.7, Some(owner), "the owner is conserved");
    assert_eq!(stored.8, vec![tag.to_string()], "tags are conserved");
    assert_eq!(
        stored.9, raw_before,
        "custom fields are conserved by the payload"
    );
    assert_eq!(stored.10, Some(4242), "the import watermark is conserved");

    // A changed reference is a new read decision: without a right it refuses and
    // changes nothing.
    let (status, refused) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{CIRCUITS}/{circuit}"),
        Some(json!({
            "cid": renamed,
            "status": "active",
            "provider_network_id": network.to_string(),
            "type_id": circuit_type.to_string(),
            "provider_account_id": other_account.to_string(),
            "tenant_id": tenant.to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable account refuses the change: {refused}"
    );
    let after_refusal: (Option<Uuid>, String) = sqlx::query_as(
        "SELECT provider_account_id, cid FROM circuits_virtualcircuit WHERE id = $1",
    )
    .bind(circuit)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        after_refusal.0,
        Some(account),
        "the stored account FK is unchanged"
    );
    assert_eq!(after_refusal.1, renamed, "the stored cid is unchanged");

    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            update_user,
            &format!("pip368 vc account object read {update_user}"),
            "allow",
            "READ",
            other_account,
        ),
    )
    .await?;
    let (status, moved) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{CIRCUITS}/{circuit}"),
        Some(json!({
            "cid": renamed,
            "status": "active",
            "provider_network_id": network.to_string(),
            "type_id": circuit_type.to_string(),
            "provider_account_id": other_account.to_string(),
            "tenant_id": tenant.to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the narrow account read applies: {moved}"
    );
    assert_eq!(
        moved["provider_account_id"],
        json!(other_account.to_string())
    );

    // Explicit `null` detaches an optional reference and attaches nothing, so no
    // new read right is demanded; omission of `description`/`comments` keeps the
    // existing PUT replacement semantics and stores the empty string.
    let (status, detached) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{CIRCUITS}/{circuit}"),
        Some(json!({
            "cid": renamed,
            "status": "active",
            "provider_network_id": network.to_string(),
            "type_id": circuit_type.to_string(),
            "provider_account_id": null,
            "tenant_id": null
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a null optional reference is accepted: {detached}"
    );
    assert!(detached["provider_account_id"].is_null());
    assert!(detached["tenant_id"].is_null());
    let replaced: (String, String, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT description, comments, provider_account_id, tenant_id \
         FROM circuits_virtualcircuit WHERE id = $1",
    )
    .bind(circuit)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        replaced.0, "",
        "an omitted description replaces the stored value with the empty string"
    );
    assert_eq!(
        replaced.1, "",
        "an omitted comment replaces the stored value with the empty string"
    );
    assert_eq!(replaced.2, None);
    assert_eq!(replaced.3, None);

    // Delete is itself the authority: Delete-only removes the row and retires its
    // own custom-field secret consumer, a repeat is the existing 404, and no
    // Delete grant is refused even when the id is absent.
    let (delete_user, delete_username) = seed_restricted_user(&pool, "pip368-vc-delete").await?;
    typed_policy(
        &pool,
        delete_user,
        &format!("pip368 vc class delete {delete_user}"),
        "allow",
        "DELETE",
        CIRCUIT_TOKEN,
    )
    .await?;
    let delete_cookie = login(&harness.app, &delete_username).await?;
    let (status, _) = request(
        &harness.app,
        &delete_cookie,
        "DELETE",
        &format!("{CIRCUITS}/{circuit}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "an authorized delete removes the row"
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_virtualcircuit WHERE id = $1")
            .bind(circuit)
            .fetch_one(&pool)
            .await?;
    assert_eq!(rows, 0, "the deleted row is gone");
    let bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding \
         WHERE consumer_id = $1 AND consumer_type = 'inventory_custom_field'",
    )
    .bind(circuit)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        bindings, 0,
        "the row's own custom-field secret consumer is retired with it"
    );
    let (status, _) = request(
        &harness.app,
        &delete_cookie,
        "DELETE",
        &format!("{CIRCUITS}/{circuit}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an authorized repeat delete keeps the existing missing-row contract"
    );
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-vc-del-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "DELETE",
        &format!("{CIRCUITS}/{}", Uuid::now_v7()),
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
async fn virtual_circuit_bulk_reports_per_item_outcomes() -> TestResult {
    let harness = isolated_app::harness("pip368_virtual_circuit", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("vc-b-p-{suffix}")).await?;
    let network = create_network(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("vc-b-net-{suffix}"),
    )
    .await?;
    let circuit_type = create_type(
        &harness.app,
        &harness.cookie,
        &format!("vc-b-type-{suffix}"),
    )
    .await?;
    let account = create_account(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("vc-b-acc-{suffix}"),
    )
    .await?;
    let existing = format!("vc-bulk-existing-{suffix}");
    let existing_id = create_circuit(
        &harness.app,
        &harness.cookie,
        &existing,
        &CircuitRefs {
            network,
            r#type: circuit_type,
            account: None,
            tenant: None,
        },
    )
    .await?;

    // The retained per-item contract: the real `(provider_network_id, cid)`
    // uniqueness stays one indexed outcome while allowed siblings persist.
    let first = format!("vc-bulk-a-{suffix}");
    let second = format!("vc-bulk-b-{suffix}");
    let (status, body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{CIRCUITS}/bulk"),
        Some(json!({"items": [
            {
                "cid": first,
                "status": "active",
                "provider_network_id": network.to_string(),
                "type_id": circuit_type.to_string()
            },
            {
                "cid": second,
                "status": "planned",
                "provider_network_id": network.to_string(),
                "type_id": circuit_type.to_string(),
                "description": "bulk description"
            },
            {
                "cid": existing,
                "status": "active",
                "provider_network_id": network.to_string(),
                "type_id": circuit_type.to_string()
            }
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk status: {body}");
    let created = body["created"].as_array().ok_or("created array")?.clone();
    assert_eq!(created.len(), 2, "both allowed items are reported: {body}");
    assert_eq!(created[0]["cid"], json!(first));
    assert_eq!(created[1]["cid"], json!(second));
    assert_eq!(created[1]["description"], json!("bulk description"));
    assert_eq!(
        response_keys(&created[0]),
        CIRCUIT_KEYS.to_vec(),
        "an allowed bulk item is the virtual-circuit DTO: {}",
        created[0]
    );
    let errors = body["errors"].as_array().ok_or("errors array")?.clone();
    assert_eq!(
        errors.len(),
        1,
        "the real unique conflict is reported per item: {body}"
    );
    assert_eq!(
        errors[0]["index"],
        json!(3),
        "the per-item error names its 1-based row: {errors:?}"
    );
    assert!(
        errors[0]["error"]
            .as_str()
            .is_some_and(|text| !text.is_empty()),
        "the per-item error keeps its message: {errors:?}"
    );
    assert_eq!(circuit_rows_with_cid(&pool, &first).await?, 1);
    assert_eq!(circuit_rows_with_cid(&pool, &second).await?, 1);
    let existing_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_virtualcircuit WHERE id = $1")
            .bind(existing_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(existing_rows, 1, "the pre-existing row is untouched");

    // One actor with a class Create and only two of the four reference reads: the
    // item that attaches an unreadable account fails alone, the sibling is stored,
    // and no batch-wide veto refuses the allowed item.
    let (typed_user, typed_username) = seed_restricted_user(&pool, "pip368-vc-bulk-typed").await?;
    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 vc bulk create {typed_user}"),
        "allow",
        "CREATE",
        CIRCUIT_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 vc bulk network read {typed_user}"),
        "allow",
        "READ",
        NETWORK_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 vc bulk type read {typed_user}"),
        "allow",
        "READ",
        TYPE_TOKEN,
    )
    .await?;
    let typed_cookie = login(&harness.app, &typed_username).await?;
    let allowed_cid = format!("vc-bulk-allowed-{suffix}");
    let refused_cid = format!("vc-bulk-refused-{suffix}");
    let (status, per_item) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        &format!("{CIRCUITS}/bulk"),
        Some(json!({"items": [
            {
                "cid": allowed_cid,
                "status": "active",
                "provider_network_id": network.to_string(),
                "type_id": circuit_type.to_string()
            },
            {
                "cid": refused_cid,
                "status": "active",
                "provider_network_id": network.to_string(),
                "type_id": circuit_type.to_string(),
                "provider_account_id": account.to_string()
            }
        ]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a per-item refusal keeps the batch status: {per_item}"
    );
    let created = per_item["created"]
        .as_array()
        .ok_or("created array")?
        .clone();
    assert_eq!(
        created.len(),
        1,
        "the allowed sibling is reported: {per_item}"
    );
    assert_eq!(created[0]["cid"], json!(allowed_cid));
    let errors = per_item["errors"].as_array().ok_or("errors array")?.clone();
    assert_eq!(
        errors.len(),
        1,
        "the unreadable reference is one indexed refusal: {per_item}"
    );
    assert_eq!(
        errors[0]["index"],
        json!(2),
        "the refusal names its own 1-based row: {errors:?}"
    );
    assert_eq!(circuit_rows_with_cid(&pool, &allowed_cid).await?, 1);
    assert_eq!(circuit_rows_with_cid(&pool, &refused_cid).await?, 0);

    // Malformed item input is one indexed validation outcome, not a batch abort,
    // and the real DDL adds no uniqueness beyond network+cid.
    let (status, malformed) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{CIRCUITS}/bulk"),
        Some(json!({"items": [{
            "cid": format!("vc-bulk-bad-{suffix}"),
            "status": "active",
            "provider_network_id": "not-a-uuid",
            "type_id": circuit_type.to_string()
        }]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a malformed item is a per-item outcome: {malformed}"
    );
    assert!(
        malformed["created"]
            .as_array()
            .is_some_and(|created| created.is_empty())
    );
    let malformed_errors = malformed["errors"]
        .as_array()
        .ok_or("errors array")?
        .clone();
    assert_eq!(
        malformed_errors.len(),
        1,
        "the malformed item reports its own error: {malformed}"
    );
    assert_eq!(
        malformed_errors[0]["index"],
        json!(1),
        "the malformed item is row 1: {malformed_errors:?}"
    );

    // An empty batch is still a request-level refusal.
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{CIRCUITS}/bulk"),
        Some(json!({"items": []})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an empty batch is rejected"
    );

    // No Create grant refuses every item and stores nothing.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-vc-bulk-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let none_cid = format!("vc-bulk-none-{suffix}");
    let (status, refused) = request(
        &harness.app,
        &none_cookie,
        "POST",
        &format!("{CIRCUITS}/bulk"),
        Some(json!({"items": [{
            "cid": none_cid,
            "status": "active",
            "provider_network_id": network.to_string(),
            "type_id": circuit_type.to_string()
        }]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a denied batch reports per-item outcomes: {refused}"
    );
    let refused_errors = refused["errors"].as_array().ok_or("errors array")?.clone();
    assert_eq!(
        refused_errors.len(),
        1,
        "the denied item reports its own refusal: {refused}"
    );
    assert_eq!(
        refused_errors[0]["index"],
        json!(1),
        "the denied item is row 1: {refused_errors:?}"
    );
    assert_eq!(circuit_rows_with_cid(&pool, &none_cid).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_circuit_delete_is_guarded_by_circuit_group_membership() -> TestResult {
    let harness = isolated_app::harness("pip368_virtual_circuit", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("vc-d-p-{suffix}")).await?;
    let network = create_network(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("vc-d-net-{suffix}"),
    )
    .await?;
    let circuit_type = create_type(
        &harness.app,
        &harness.cookie,
        &format!("vc-d-type-{suffix}"),
    )
    .await?;
    let grouped = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("vc-grouped-{suffix}"),
        &CircuitRefs {
            network,
            r#type: circuit_type,
            account: None,
            tenant: None,
        },
    )
    .await?;
    let ungrouped = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("vc-ungrouped-{suffix}"),
        &CircuitRefs {
            network,
            r#type: circuit_type,
            account: None,
            tenant: None,
        },
    )
    .await?;

    // A real termination row on the grouped circuit, created through the owning
    // public service with a real `virtual` interface row. The inbound
    // `circuits_virtualcircuittermination.virtual_circuit_id` constraint is
    // `ON DELETE CASCADE` (apps/api/migrations/0011_termination_graph.sql:19-21),
    // so it contributes no blocker and this port adds no detach or cleanup.
    let interface = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_interface \
         (id,custom_field_data,name,label,description,mark_connected,enabled,_name,type,mgmt_only) \
         VALUES ($1,'{}'::jsonb,$2,'','',false,true,$2,'virtual',false)",
    )
    .bind(interface)
    .bind(format!("vc-term-if-{suffix}"))
    .execute(&pool)
    .await?;
    let (status, termination) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        TERMINATIONS,
        Some(json!({
            "virtual_circuit_id": grouped.to_string(),
            "interface_id": interface.to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the owning service stores the termination: {termination}"
    );
    let termination_id = Uuid::parse_str(termination["id"].as_str().ok_or("termination id")?)?;

    // A real circuit group and membership through the owning routes: the
    // `circuit_group_member_guard` trigger and the shared guard refuse a member
    // deletion, so this is the actual hardblock for a virtual circuit.
    let (status, group) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        GROUPS,
        Some(json!({
            "name": format!("vc-group-{suffix}"),
            "slug": format!("vc-group-{suffix}")
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "circuit group create: {group}");
    let group_id = Uuid::parse_str(group["id"].as_str().ok_or("group id")?)?;
    let (status, assignment) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        ASSIGNMENTS,
        Some(json!({
            "group_id": group_id.to_string(),
            "member": {
                "object_type": CIRCUIT_TOKEN,
                "object_id": grouped.to_string()
            }
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "circuit group assignment create: {assignment}"
    );
    let assignment_id = Uuid::parse_str(assignment["id"].as_str().ok_or("assignment id")?)?;

    // A Delete-only caller with no READ: the block is refused privately, without
    // any referencing identity.
    let (private_user, private_username) =
        seed_restricted_user(&pool, "pip368-vc-del-priv").await?;
    typed_policy(
        &pool,
        private_user,
        &format!("pip368 vc delete private {private_user}"),
        "allow",
        "DELETE",
        CIRCUIT_TOKEN,
    )
    .await?;
    let private_cookie = login(&harness.app, &private_username).await?;
    let (status, body) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{CIRCUITS}/{grouped}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a grouped circuit is blocked: {body}"
    );
    assert_eq!(body["code"], json!("CONFLICT"), "private refusal: {body}");
    assert!(
        body["details"].is_null(),
        "the private refusal carries no blocker projection: {body}"
    );
    for hidden in [
        assignment_id.to_string(),
        termination_id.to_string(),
        format!("vc-grouped-{suffix}"),
    ] {
        assert!(
            !body.to_string().contains(&hidden),
            "the private refusal must not expose {hidden}: {body}"
        );
    }

    // A caller that may READ the registered assignment class sees the structured
    // group projected by the canonical blocker projector.
    let (reader_user, reader_username) = seed_restricted_user(&pool, "pip368-vc-del-read").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            reader_user,
            &format!("pip368 vc delete reader {reader_user}"),
            &["READ"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        reader_user,
        &format!("pip368 vc delete reader allow {reader_user}"),
        "allow",
        "DELETE",
        CIRCUIT_TOKEN,
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, body) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{CIRCUITS}/{grouped}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "the readable block: {body}");
    let blockers = body["details"]["blockers"]
        .as_array()
        .ok_or_else(|| format!("blocker groups missing: {body}"))?
        .clone();
    assert!(
        blockers.iter().any(
            |group| group["table"] == json!("circuits_circuitgroupassignment")
                && group["examples"].as_array().is_some_and(|examples| examples
                    .iter()
                    .any(|example| example["id"] == json!(assignment_id.to_string())))
        ),
        "the readable refusal names the membership assignment: {body}"
    );
    let retained: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM circuits_virtualcircuit WHERE id = $1), \
                (SELECT count(*) FROM circuits_circuitgroupassignment WHERE id = $2), \
                (SELECT count(*) FROM circuits_virtualcircuittermination WHERE id = $3)",
    )
    .bind(grouped)
    .bind(assignment_id)
    .bind(termination_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        retained,
        (1, 1, 1),
        "the blocked circuit, its membership and its termination are retained"
    );

    // With the membership removed the same caller deletes the row. The separate
    // termination then disappears through the schema's own `ON DELETE CASCADE`;
    // neither this port nor the test detaches or cleans up that row.
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{ASSIGNMENTS}/{assignment_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "the assignment is removed");
    let (status, _) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{CIRCUITS}/{grouped}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "an ungrouped member is deleted"
    );
    let after_cascade: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM circuits_virtualcircuit WHERE id = $1), \
                (SELECT count(*) FROM circuits_virtualcircuittermination WHERE id = $2)",
    )
    .bind(grouped)
    .bind(termination_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        after_cascade,
        (0, 0),
        "the inherited termination cascade is the schema's, not this port's"
    );

    // A circuit that carries neither membership nor termination deletes, a repeat
    // is the existing authorized missing-row 404, and no Delete grant is refused
    // before the identity is looked up.
    let (status, _) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{CIRCUITS}/{ungrouped}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "an unguarded circuit deletes"
    );
    let (status, _) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{CIRCUITS}/{ungrouped}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an authorized delete of an absent row keeps the existing 404"
    );
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-vc-del-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "DELETE",
        &format!("{CIRCUITS}/{}", Uuid::now_v7()),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "no Delete grant is refused before the lookup"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
