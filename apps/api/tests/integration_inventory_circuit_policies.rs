//! PIP-368: circuit (`circuits.circuit`) reads are filtered by the caller's typed
//! Inventory row predicate and each hydrated reference label (`provider_name`,
//! `type_name`, `tenant_name`) is decided by the referenced class's own typed
//! predicate. `provider_account_id` stays a structural id with no label.
//!
//! The route mount is `/api/v1/inventory/circuits`. The class is a registered
//! coarse public type: the classifier derives its row across the object-reference
//! registry with no attribute keys and there is no explicit policy row, so the
//! typed `object_type` fixtures below are seeded directly and labelled — that
//! shape is not publicly authorable and the matrix is unchanged.
//!
//! The collection row and the detail DTO are the stored scalar row: neither
//! exposes a custom-field column, so no masked or raw custom-field document can
//! leak through this surface. `custom_field_data`, `owner_id`, `tags` and the
//! import watermark are not in either response.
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

const CIRCUITS: &str = "/api/v1/inventory/circuits";
const PROVIDERS: &str = "/api/v1/inventory/providers";
const ACCOUNTS: &str = "/api/v1/inventory/provider-accounts";
const TYPES: &str = "/api/v1/inventory/circuit-types";
const TENANTS: &str = "/api/v1/inventory/tenants";
const CIRCUIT_TOKEN: &str = "circuits.circuit";
const PROVIDER_TOKEN: &str = "circuits.provider";
const TYPE_TOKEN: &str = "circuits.circuittype";
const TENANT_TOKEN: &str = "tenancy.tenant";

/// The exact single-object surface: the payload columns plus the read-only
/// identity. A circuit carries no owner, tags or custom-field view on this route.
const CIRCUIT_DETAIL_KEYS: [&str; 16] = [
    "cid",
    "comments",
    "commit_rate",
    "description",
    "distance",
    "distance_unit",
    "id",
    "install_date",
    "provider_account_id",
    "provider_id",
    "status",
    "tenant_id",
    "termination_a_id",
    "termination_date",
    "termination_z_id",
    "type_id",
];

/// The hydrated list row: the same scalar surface plus the three reference
/// labels. The provider account stays an id with no label.
const CIRCUIT_LIST_KEYS: [&str; 19] = [
    "cid",
    "comments",
    "commit_rate",
    "description",
    "distance",
    "distance_unit",
    "id",
    "install_date",
    "provider_account_id",
    "provider_id",
    "provider_name",
    "status",
    "tenant_id",
    "tenant_name",
    "termination_a_id",
    "termination_date",
    "termination_z_id",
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

/// A typed policy seeded directly. Circuits are scoped coarse, so the public
/// writer rejects an `object_type`-discriminated policy for the class; the
/// fixture is labelled for that reason and the cache is bumped.
async fn typed_policy(
    pool: &sqlx::PgPool,
    user: Uuid,
    name: &str,
    action: &str,
    token: &str,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) \
         VALUES ($1, $2, 'allow', $3, '[\"INVENTORY\"]'::jsonb, $4, $5, '[]'::jsonb, true)",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(json!([action]))
    .bind(json!({"attributes": {"object_type": token}}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await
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
        return Err(format!("circuit type create answered {status}: {body}").into());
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
    provider: Uuid,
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
        "provider_id": refs.provider.to_string(),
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
        return Err(format!("circuit create answered {status}: {created}").into());
    }
    Ok(Uuid::parse_str(
        created["id"].as_str().ok_or("circuit id")?,
    )?)
}

/// The actual stored anchor of the circuit row, so a response value is compared
/// with the database rather than with a restated fixture constant.
struct CircuitRow {
    cid: String,
    status: String,
    provider_id: Uuid,
    type_id: Uuid,
    tenant_id: Option<Uuid>,
    provider_account_id: Option<Uuid>,
    termination_a_id: Option<Uuid>,
    termination_z_id: Option<Uuid>,
    install_date: Option<String>,
    termination_date: Option<String>,
    commit_rate: Option<i32>,
    description: String,
    comments: String,
    distance: Option<f64>,
    distance_unit: Option<String>,
}

async fn stored_circuit(pool: &sqlx::PgPool, id: Uuid) -> TestResult<CircuitRow> {
    let row: (
        String,
        String,
        Uuid,
        Uuid,
        Option<Uuid>,
        Option<Uuid>,
        Option<Uuid>,
        Option<Uuid>,
        Option<String>,
        Option<String>,
        Option<i32>,
        String,
        String,
        Option<f64>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT cid, status, provider_id, type_id, tenant_id, provider_account_id, \
         termination_a_id, termination_z_id, install_date::text, termination_date::text, \
         commit_rate, description, comments, distance::float8, distance_unit \
         FROM circuits_circuit WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    Ok(CircuitRow {
        cid: row.0,
        status: row.1,
        provider_id: row.2,
        type_id: row.3,
        tenant_id: row.4,
        provider_account_id: row.5,
        termination_a_id: row.6,
        termination_z_id: row.7,
        install_date: row.8,
        termination_date: row.9,
        commit_rate: row.10,
        description: row.11,
        comments: row.12,
        distance: row.13,
        distance_unit: row.14,
    })
}

/// The stored scalar row is what both responses carry: every value is compared
/// with the database anchor, not with what the request asked for.
fn assert_scalar_row(row: &Value, stored: &CircuitRow) {
    assert_eq!(row["cid"], json!(stored.cid.as_str()));
    assert_eq!(row["status"], json!(stored.status.as_str()));
    assert_eq!(row["provider_id"], json!(stored.provider_id.to_string()));
    assert_eq!(row["type_id"], json!(stored.type_id.to_string()));
    assert_eq!(
        row["tenant_id"],
        json!(stored.tenant_id.map(|id| id.to_string()))
    );
    assert_eq!(
        row["provider_account_id"],
        json!(stored.provider_account_id.map(|id| id.to_string()))
    );
    assert_eq!(
        row["termination_a_id"],
        json!(stored.termination_a_id.map(|id| id.to_string()))
    );
    assert_eq!(
        row["termination_z_id"],
        json!(stored.termination_z_id.map(|id| id.to_string()))
    );
    assert_eq!(row["install_date"], json!(stored.install_date.as_deref()));
    assert_eq!(
        row["termination_date"],
        json!(stored.termination_date.as_deref())
    );
    assert_eq!(row["commit_rate"], json!(stored.commit_rate));
    assert_eq!(row["description"], json!(stored.description.as_str()));
    assert_eq!(row["comments"], json!(stored.comments.as_str()));
    assert_eq!(row["distance"], json!(stored.distance));
    assert_eq!(row["distance_unit"], json!(stored.distance_unit.as_deref()));
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_read_scope_and_reference_labels() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let provider_alpha =
        create_provider(&harness.app, &harness.cookie, &format!("circ-p-a-{suffix}")).await?;
    let provider_beta =
        create_provider(&harness.app, &harness.cookie, &format!("circ-p-b-{suffix}")).await?;
    let type_alpha =
        create_type(&harness.app, &harness.cookie, &format!("circ-t-a-{suffix}")).await?;
    let type_beta =
        create_type(&harness.app, &harness.cookie, &format!("circ-t-b-{suffix}")).await?;
    let account_alpha = create_account(
        &harness.app,
        &harness.cookie,
        provider_alpha,
        &format!("circ-acc-a-{suffix}"),
    )
    .await?;
    let tenant_alpha = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("circ-tn-a-{suffix}"),
    )
    .await?;
    let tenant_beta = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("circ-tn-b-{suffix}"),
    )
    .await?;

    let alpha = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("circ-alpha-{suffix}"),
        &CircuitRefs {
            provider: provider_alpha,
            r#type: type_alpha,
            account: Some(account_alpha),
            tenant: Some(tenant_alpha),
        },
    )
    .await?;
    let beta = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("circ-beta-{suffix}"),
        &CircuitRefs {
            provider: provider_beta,
            r#type: type_beta,
            account: None,
            tenant: Some(tenant_beta),
        },
    )
    .await?;
    let denied = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("circ-denied-{suffix}"),
        &CircuitRefs {
            provider: provider_alpha,
            r#type: type_alpha,
            account: Some(account_alpha),
            tenant: Some(tenant_alpha),
        },
    )
    .await?;

    // The scalar payload columns are seeded through the public writer and then
    // read back from the database, so the roundtrip assertion below is anchored
    // on a real row.
    sqlx::query(
        "UPDATE circuits_circuit SET install_date = DATE '2026-01-05', \
         termination_date = DATE '2027-01-05', commit_rate = 1000, distance = 42.50, \
         distance_unit = 'km', description = 'circuit alpha', comments = 'alpha comments' \
         WHERE id = $1",
    )
    .bind(alpha)
    .execute(&pool)
    .await?;
    // The termination pointers have no foreign key: they are structural ids that
    // the read must carry even when no termination row resolves them.
    let termination_a = Uuid::now_v7();
    let termination_z = Uuid::now_v7();
    sqlx::query(
        "UPDATE circuits_circuit SET termination_a_id = $2, termination_z_id = $3 \
         WHERE id = $1",
    )
    .bind(alpha)
    .bind(termination_a)
    .bind(termination_z)
    .execute(&pool)
    .await?;

    let stored_alpha = stored_circuit(&pool, alpha).await?;
    assert_eq!(stored_alpha.distance, Some(42.5));
    assert_eq!(stored_alpha.commit_rate, Some(1000));
    assert_eq!(stored_alpha.install_date.as_deref(), Some("2026-01-05"));
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM circuits_circuit")
        .fetch_one(&pool)
        .await?;

    // A resource-level READ plus a row deny: the class is visible except the
    // denied row, and a hidden row is absent from page, total and search.
    let (reader, reader_username) = seed_restricted_user(&pool, "pip368-circ-read").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(reader, &format!("pip368 circuit read {reader}"), &["READ"]),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            reader,
            &format!("pip368 circuit row deny {reader}"),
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
        "the list row is exactly the hydrated circuit DTO: {row}"
    );
    assert_scalar_row(&row, &stored_alpha);
    assert_eq!(
        row["termination_a_id"],
        json!(termination_a.to_string()),
        "a pointer id with no resolvable termination row stays structural"
    );
    assert_eq!(row["termination_z_id"], json!(termination_z.to_string()));

    let searched = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CIRCUITS}?search=circ-denied-{suffix}&limit=100"),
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
    assert_eq!(
        response_keys(&detail),
        CIRCUIT_DETAIL_KEYS.to_vec(),
        "the detail is exactly the circuit DTO: {detail}"
    );
    assert_scalar_row(&detail, &stored_alpha);

    // The declared filters and their totals all describe the same visible set.
    let provider_filtered = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CIRCUITS}?provider_id={provider_beta}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&provider_filtered),
        1,
        "the provider filter counts only visible rows"
    );
    assert_eq!(item_ids(&provider_filtered), vec![beta.to_string()]);

    let type_filtered = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CIRCUITS}?type_id={type_alpha}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&type_filtered),
        1,
        "the type filter hides the denied row of the same type"
    );
    assert_eq!(item_ids(&type_filtered), vec![alpha.to_string()]);

    let tenant_filtered = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CIRCUITS}?tenant_id={tenant_beta}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&tenant_filtered), 1);
    assert_eq!(item_ids(&tenant_filtered), vec![beta.to_string()]);

    let status_filtered = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CIRCUITS}?status=active&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&status_filtered),
        expected_visible,
        "the status filter keeps the row scope"
    );

    let no_match_filter = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CIRCUITS}?status=planned&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&no_match_filter), 0);
    assert!(item_ids(&no_match_filter).is_empty());

    let filtered_empty_offset = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CIRCUITS}?provider_id={provider_beta}&limit=1&offset=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&filtered_empty_offset),
        1,
        "a filtered empty page keeps its filtered total"
    );
    assert!(item_ids(&filtered_empty_offset).is_empty());

    // The true public single-object grant: READ on `inventory:<one id>` with no
    // resource-level read at all. The collection renders exactly that row.
    let (object_user, object_username) = seed_restricted_user(&pool, "pip368-circ-object").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            object_user,
            &format!("pip368 circuit object read {object_user}"),
            "allow",
            "READ",
            alpha,
        ),
    )
    .await?;
    let object_cookie = login(&harness.app, &object_username).await?;
    let (status, single) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{CIRCUITS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an object-scoped read grant reads its object: {single}"
    );
    assert_eq!(single["id"], json!(alpha.to_string()));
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
    assert_eq!(item_ids(&object_page.1), vec![alpha.to_string()]);
    let (status, _) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{CIRCUITS}/{beta}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an object outside the grant reads as missing"
    );

    // Each label has its own read decision: a caller holding only the circuit
    // class scope keeps the rows and every structural reference id but receives
    // no reference name, and no hidden name is searchable or orderable.
    let (label_user, label_username) = seed_restricted_user(&pool, "pip368-circ-label").await?;
    typed_policy(
        &pool,
        label_user,
        &format!("pip368 circuit class read {label_user}"),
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
        "the class grant sees every circuit"
    );
    let hidden_row = item(&hidden_labels, alpha);
    assert_eq!(
        hidden_row["provider_id"],
        json!(provider_alpha.to_string()),
        "the structural provider id stays visible: {hidden_row}"
    );
    assert_eq!(hidden_row["type_id"], json!(type_alpha.to_string()));
    assert_eq!(
        hidden_row["provider_account_id"],
        json!(account_alpha.to_string()),
        "the account id is structural and has no label column"
    );
    assert_eq!(hidden_row["tenant_id"], json!(tenant_alpha.to_string()));
    assert_eq!(
        hidden_row["termination_a_id"],
        json!(termination_a.to_string())
    );
    for label in ["provider_name", "type_name", "tenant_name"] {
        assert!(
            hidden_row[label].is_null(),
            "{label} must stay hidden without its own grant: {hidden_row}"
        );
    }
    let provider_name: String =
        sqlx::query_scalar("SELECT name FROM circuits_provider WHERE id = $1")
            .bind(provider_alpha)
            .fetch_one(&pool)
            .await?;
    let type_name: String =
        sqlx::query_scalar("SELECT name FROM circuits_circuittype WHERE id = $1")
            .bind(type_alpha)
            .fetch_one(&pool)
            .await?;
    let tenant_name: String = sqlx::query_scalar("SELECT name FROM tenancy_tenant WHERE id = $1")
        .bind(tenant_alpha)
        .fetch_one(&pool)
        .await?;
    for hidden_name in [&provider_name, &type_name, &tenant_name] {
        let hidden_search = request(
            &harness.app,
            &label_cookie,
            "GET",
            &format!("{CIRCUITS}?search={hidden_name}&limit=100"),
            None,
        )
        .await?
        .1;
        assert_eq!(
            total(&hidden_search),
            0,
            "the hidden label {hidden_name} must not be searchable"
        );
    }
    let hidden_sort = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{CIRCUITS}?sort=provider&order=asc&limit=100"),
        None,
    )
    .await?;
    assert_eq!(
        hidden_sort.0,
        StatusCode::OK,
        "ordering by a hidden label alias still answers"
    );
    assert_eq!(
        total(&hidden_sort.1),
        db_total as u64,
        "ordering never changes the visible set"
    );
    assert!(
        item(&hidden_sort.1, alpha)["provider_name"].is_null(),
        "ordering never renders a hidden label: {}",
        item(&hidden_sort.1, alpha)
    );

    // Independent grants for the three reference classes resolve exactly those
    // labels; search and ordering then use the projected aliases rather than the
    // raw joined names.
    typed_policy(
        &pool,
        label_user,
        &format!("pip368 circuit label provider read {label_user}"),
        "READ",
        PROVIDER_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        label_user,
        &format!("pip368 circuit label type read {label_user}"),
        "READ",
        TYPE_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        label_user,
        &format!("pip368 circuit label tenant read {label_user}"),
        "READ",
        TENANT_TOKEN,
    )
    .await?;
    bump_policy_cache().await?;
    let labelled_page = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{CIRCUITS}?sort=provider&order=asc&limit=100"),
        None,
    )
    .await?
    .1;
    let labelled_row = item(&labelled_page, alpha);
    assert_eq!(
        labelled_row["provider_name"],
        json!(provider_name.as_str()),
        "the readable provider resolves its label: {labelled_row}"
    );
    assert_eq!(labelled_row["type_name"], json!(type_name.as_str()));
    assert_eq!(labelled_row["tenant_name"], json!(tenant_name.as_str()));
    assert_eq!(
        response_keys(&labelled_row),
        CIRCUIT_LIST_KEYS.to_vec(),
        "a labelled row keeps the same DTO: {labelled_row}"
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
    let beta_provider_name: String =
        sqlx::query_scalar("SELECT name FROM circuits_provider WHERE id = $1")
            .bind(provider_beta)
            .fetch_one(&pool)
            .await?;
    assert!(
        provider_name < beta_provider_name,
        "the fixture provider names must order deterministically"
    );
    assert!(
        alpha_position < beta_position,
        "provider-name ordering is applied through the projected alias: {listed:?}"
    );
    let label_search = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{CIRCUITS}?search={provider_name}&limit=100"),
        None,
    )
    .await?
    .1;
    assert!(
        item_ids(&label_search).contains(&alpha.to_string()),
        "the readable provider name is searchable"
    );

    // No applicable grant at all is refused, not rendered as an empty page.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-circ-none").await?;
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

    // The typed `object_type` fixture above is not publicly authorable for this
    // coarse class: the public writer refuses it, so the matrix is unchanged.
    let refused = json!({
        "name": format!("pip368 circuit typed read {reader}"),
        "effect": "allow",
        "actions": ["READ"],
        "resource_types": ["inventory"],
        "resources": ["*"],
        "constraints": {"attributes": {"object_type": CIRCUIT_TOKEN}},
        "subjects": [format!("user:{reader}")],
        "enabled": true
    })
    .to_string();
    let (status, body) = common::request_with_auth(
        &harness.app,
        "POST",
        "/api/v1/admin/access-control/policies",
        Some(refused.as_str()),
        Some(&harness.cookie),
        None,
    )
    .await?;
    assert!(
        !status.is_success(),
        "a typed Read is not authorable for circuits.circuit: {status} {body:?}"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The six references a circuit write can attach: the two required rows, the
/// optional account/tenant and the two termination pointers. The termination
/// rows are real `circuits_circuittermination` rows owned by another circuit;
/// nothing here requires a reciprocal `circuit_id`/`term_side` relation.
struct WriteRefs {
    provider: Uuid,
    r#type: Uuid,
    account: Uuid,
    tenant: Uuid,
    termination_a: Uuid,
    termination_z: Uuid,
}

fn circuit_body(cid: &str, refs: &WriteRefs) -> Value {
    json!({
        "cid": cid,
        "status": "active",
        "provider_id": refs.provider.to_string(),
        "type_id": refs.r#type.to_string(),
        "provider_account_id": refs.account.to_string(),
        "tenant_id": refs.tenant.to_string(),
        "termination_a_id": refs.termination_a.to_string(),
        "termination_z_id": refs.termination_z.to_string(),
    })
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

/// One real termination row owned by `circuit`. `circuit_id` has no foreign key
/// and no reciprocal writer exists in this phase.
async fn seed_termination(pool: &sqlx::PgPool, circuit: Uuid, term_side: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_circuittermination (id, term_side, circuit_id, xconnect_id, \
         pp_info, description, mark_connected, custom_field_data) \
         VALUES ($1, $2, $3, '', '', '', false, '{}')",
    )
    .bind(id)
    .bind(term_side)
    .bind(circuit)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A circuit group and its assignment of one physical circuit. The assignment
/// trigger takes the same graph/advisory locks as the writer.
async fn seed_group_assignment(pool: &sqlx::PgPool, circuit: Uuid) -> TestResult<(Uuid, Uuid)> {
    let group = Uuid::now_v7();
    let assignment = Uuid::now_v7();
    let name = format!("grp-{group}");
    sqlx::query(
        "INSERT INTO circuits_circuitgroup \
         (id, name, slug, description, comments, custom_field_data) \
         VALUES ($1, $2, $3, '', '', '{}')",
    )
    .bind(group)
    .bind(&name)
    .bind(&name)
    .execute(pool)
    .await?;
    let member_type: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'circuits' AND model = 'circuit'",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO circuits_circuitgroupassignment \
         (id, group_id, member_type_id, member_id, custom_field_data) \
         VALUES ($1, $2, $3, $4, '{}')",
    )
    .bind(assignment)
    .bind(group)
    .bind(member_type)
    .bind(circuit)
    .execute(pool)
    .await?;
    Ok((group, assignment))
}

async fn store_unowned_metadata(
    pool: &sqlx::PgPool,
    circuit: Uuid,
    owner: Uuid,
    tag: Uuid,
) -> TestResult {
    sqlx::query(
        "UPDATE circuits_circuit SET owner_id = $2, tags = ARRAY[$3::text], \
         custom_field_data = $4, external_id = 4242, piping_synced_at = now() WHERE id = $1",
    )
    .bind(circuit)
    .bind(owner)
    .bind(tag.to_string())
    .bind(json!({"note": "kept"}))
    .execute(pool)
    .await?;
    Ok(())
}

/// The columns the circuit payload does not own. They are read from the database
/// so an update can be compared with the stored preimage instead of a fixture.
async fn stored_unowned(
    pool: &sqlx::PgPool,
    circuit: Uuid,
) -> TestResult<(Option<Uuid>, Vec<String>, Value, Option<i64>, bool)> {
    let row = sqlx::query_as::<_, (Option<Uuid>, Vec<String>, Value, Option<i64>, bool)>(
        "SELECT owner_id, tags, custom_field_data, external_id, piping_synced_at IS NULL \
         FROM circuits_circuit WHERE id = $1",
    )
    .bind(circuit)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

async fn circuit_rows_with_cid(pool: &sqlx::PgPool, cid: &str) -> TestResult<i64> {
    let count = sqlx::query_scalar("SELECT count(*) FROM circuits_circuit WHERE cid = $1")
        .bind(cid)
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// A coarse public Create never masks a reference: every attached row needs its
/// own `Read` right, the typed Create is not publicly authorable, and a
/// termination pointer must resolve to a stored, readable row even though the
/// column has no foreign key.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_write_create_requires_every_reference_read() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_writer", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("cw-p-{suffix}")).await?;
    let circuit_type =
        create_type(&harness.app, &harness.cookie, &format!("cw-t-{suffix}")).await?;
    let account = create_account(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("cw-a-{suffix}"),
    )
    .await?;
    let tenant = create_tenant(&harness.app, &harness.cookie, &format!("cw-n-{suffix}")).await?;
    let parent = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("cw-parent-{suffix}"),
        &CircuitRefs {
            provider,
            r#type: circuit_type,
            account: None,
            tenant: None,
        },
    )
    .await?;
    let termination_a = seed_termination(&pool, parent, "A").await?;
    let termination_z = seed_termination(&pool, parent, "Z").await?;
    let refs = WriteRefs {
        provider,
        r#type: circuit_type,
        account,
        tenant,
        termination_a,
        termination_z,
    };

    // No Create right at all: the request is refused and stores nothing.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-cw-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let refused_cid = format!("cw-no-create-{suffix}");
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "POST",
        CIRCUITS,
        Some(circuit_body(&refused_cid, &refs)),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Create right is refused");
    assert_eq!(circuit_rows_with_cid(&pool, &refused_cid).await?, 0);

    // A typed Create is not authorable for this coarse public class.
    let (typed_user, _typed_username) = seed_restricted_user(&pool, "pip368-cw-typed").await?;
    let typed = json!({
        "name": format!("pip368 circuit typed create {typed_user}"),
        "effect": "allow",
        "actions": ["CREATE"],
        "resource_types": ["inventory"],
        "resources": ["*"],
        "constraints": {"attributes": {"object_type": CIRCUIT_TOKEN}},
        "subjects": [format!("user:{typed_user}")],
        "enabled": true
    })
    .to_string();
    let (status, body) = common::request_with_auth(
        &harness.app,
        "POST",
        "/api/v1/admin/access-control/policies",
        Some(typed.as_str()),
        Some(&harness.cookie),
        None,
    )
    .await?;
    assert!(
        !status.is_success(),
        "a typed Create is not authorable for circuits.circuit: {status} {body:?}"
    );

    // Coarse Create alone attaches nothing: every reference row needs its own
    // read decision.
    let (create_user, create_username) = seed_restricted_user(&pool, "pip368-cw-create").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            create_user,
            &format!("pip368 circuit create only {create_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    let create_cookie = login(&harness.app, &create_username).await?;
    let unread_cid = format!("cw-unread-refs-{suffix}");
    let (status, refused) = request(
        &harness.app,
        &create_cookie,
        "POST",
        CIRCUITS,
        Some(circuit_body(&unread_cid, &refs)),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable reference refuses the attachment: {refused}"
    );
    assert_eq!(circuit_rows_with_cid(&pool, &unread_cid).await?, 0);

    // Six independent object-scoped Read grants admit every attachment.
    let (full_user, full_username) = seed_restricted_user(&pool, "pip368-cw-full").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            full_user,
            &format!("pip368 circuit full create {full_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    for (label, id) in [
        ("provider", provider),
        ("type", circuit_type),
        ("account", account),
        ("tenant", tenant),
        ("termination a", termination_a),
        ("termination z", termination_z),
    ] {
        publish_policy(
            &harness.app,
            &harness.cookie,
            &inventory_scoped(
                full_user,
                &format!("pip368 circuit create {label} read {full_user}"),
                "allow",
                "READ",
                id,
            ),
        )
        .await?;
    }
    let full_cookie = login(&harness.app, &full_username).await?;
    let cid = format!("cw-full-{suffix}");
    let (status, created) = request(
        &harness.app,
        &full_cookie,
        "POST",
        CIRCUITS,
        Some(circuit_body(&cid, &refs)),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "every readable reference is admitted: {created}"
    );
    assert_eq!(
        response_keys(&created),
        CIRCUIT_DETAIL_KEYS.to_vec(),
        "the create response is exactly the circuit DTO: {created}"
    );
    let id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored = stored_circuit(&pool, id).await?;
    assert_scalar_row(&created, &stored);
    assert_eq!(stored.termination_a_id, Some(termination_a));
    assert_eq!(stored.termination_z_id, Some(termination_z));
    let unowned = stored_unowned(&pool, id).await?;
    assert_eq!(unowned.0, None, "the payload writes no owner");
    assert!(unowned.1.is_empty(), "the payload writes no tags");
    assert_eq!(unowned.2, json!({}), "the payload writes no custom fields");
    assert_eq!(unowned.3, None, "the payload writes no import watermark");
    assert!(unowned.4, "the import watermark stays unset");

    // The termination pointer has no foreign key, so existence is this writer's
    // own decision: a readable but absent id is a validation refusal, and
    // nothing is stored.
    let (missing_user, missing_username) = seed_restricted_user(&pool, "pip368-cw-missing").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            missing_user,
            &format!("pip368 circuit missing create {missing_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    for id in [provider, circuit_type, account, tenant, termination_z] {
        publish_policy(
            &harness.app,
            &harness.cookie,
            &inventory_scoped(
                missing_user,
                &format!("pip368 circuit missing read {missing_user} {id}"),
                "allow",
                "READ",
                id,
            ),
        )
        .await?;
    }
    let fabricated = Uuid::now_v7();
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            missing_user,
            &format!("pip368 circuit fabricated read {missing_user}"),
            "allow",
            "READ",
            fabricated,
        ),
    )
    .await?;
    let missing_cookie = login(&harness.app, &missing_username).await?;
    let missing_cid = format!("cw-missing-term-{suffix}");
    let mut body = circuit_body(&missing_cid, &refs);
    body["termination_a_id"] = json!(fabricated.to_string());
    let (status, refused) =
        request(&harness.app, &missing_cookie, "POST", CIRCUITS, Some(body)).await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an absent termination row is a validation refusal: {refused}"
    );
    assert_eq!(circuit_rows_with_cid(&pool, &missing_cid).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update is mutation-only: it needs `Update` on the circuit and a `Read` only
/// for references it actually changes. The owner, tags, custom fields and import
/// metadata keep their owners, dates/rate/distance round-trip, and an omitted
/// optional column keeps its stored value.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_write_update_is_mutation_only_and_gates_changed_references() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_writer", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("cu-p-{suffix}")).await?;
    let circuit_type =
        create_type(&harness.app, &harness.cookie, &format!("cu-t-{suffix}")).await?;
    let account = create_account(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("cu-a-{suffix}"),
    )
    .await?;
    let tenant = create_tenant(&harness.app, &harness.cookie, &format!("cu-n-{suffix}")).await?;
    let parent = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("cu-parent-{suffix}"),
        &CircuitRefs {
            provider,
            r#type: circuit_type,
            account: None,
            tenant: None,
        },
    )
    .await?;
    let termination_a = seed_termination(&pool, parent, "A").await?;
    let termination_z = seed_termination(&pool, parent, "Z").await?;
    // A second circuit owns the termination the update will switch to.
    let other_parent = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("cu-parent2-{suffix}"),
        &CircuitRefs {
            provider,
            r#type: circuit_type,
            account: None,
            tenant: None,
        },
    )
    .await?;
    let other_termination = seed_termination(&pool, other_parent, "A").await?;

    let circuit = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("cu-circuit-{suffix}"),
        &CircuitRefs {
            provider,
            r#type: circuit_type,
            account: Some(account),
            tenant: Some(tenant),
        },
    )
    .await?;
    sqlx::query(
        "UPDATE circuits_circuit SET termination_a_id = $2, termination_z_id = $3, \
         install_date = DATE '2026-01-05', termination_date = DATE '2027-01-05', \
         commit_rate = 1000, distance = 42.50, distance_unit = 'km' WHERE id = $1",
    )
    .bind(circuit)
    .bind(termination_a)
    .bind(termination_z)
    .execute(&pool)
    .await?;
    let owner = seed_owner(&pool, "pip368-cu").await?;
    let tag = seed_tag(&pool, "pip368-cu").await?;
    store_unowned_metadata(&pool, circuit, owner, tag).await?;
    let unowned_before = stored_unowned(&pool, circuit).await?;

    // Object-scoped Update and no Read anywhere: unchanged references need no
    // new read right and the response is the stored row.
    let (update_user, update_username) = seed_restricted_user(&pool, "pip368-cu-update").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            update_user,
            &format!("pip368 circuit update {update_user}"),
            "allow",
            "UPDATE",
            circuit,
        ),
    )
    .await?;
    let update_cookie = login(&harness.app, &update_username).await?;
    let renamed = format!("cu-updated-{suffix}");
    let (status, updated) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{CIRCUITS}/{circuit}"),
        Some(json!({
            "cid": renamed,
            "status": "planned",
            "provider_id": provider.to_string(),
            "type_id": circuit_type.to_string(),
            "provider_account_id": account.to_string(),
            "tenant_id": tenant.to_string(),
            "termination_a_id": termination_a.to_string(),
            "termination_z_id": termination_z.to_string(),
            "install_date": "2026-02-02",
            "termination_date": "2027-02-02",
            "commit_rate": 2000,
            "distance": 123.45,
            "distance_unit": "mi",
            "description": "updated description",
            "comments": "updated comments"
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
        CIRCUIT_DETAIL_KEYS.to_vec(),
        "the update response is exactly the circuit DTO: {updated}"
    );
    let stored = stored_circuit(&pool, circuit).await?;
    assert_scalar_row(&updated, &stored);
    assert_eq!(stored.cid, renamed);
    assert_eq!(stored.status, "planned");
    assert_eq!(stored.install_date.as_deref(), Some("2026-02-02"));
    assert_eq!(stored.termination_date.as_deref(), Some("2027-02-02"));
    assert_eq!(stored.commit_rate, Some(2000));
    assert_eq!(stored.distance, Some(123.45));
    assert_eq!(stored.distance_unit.as_deref(), Some("mi"));
    assert_eq!(stored.termination_a_id, Some(termination_a));
    assert_eq!(stored.termination_z_id, Some(termination_z));
    assert_eq!(
        stored_unowned(&pool, circuit).await?,
        unowned_before,
        "the owner, tags, custom fields and import watermark keep their own owners"
    );

    // An omitted optional column keeps its stored value; no column is cleared.
    let omitted = format!("cu-omitted-{suffix}");
    let (status, kept) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{CIRCUITS}/{circuit}"),
        Some(json!({"cid": omitted})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "an omitted payload merges: {kept}");
    let stored_kept = stored_circuit(&pool, circuit).await?;
    assert_eq!(stored_kept.cid, omitted);
    assert_eq!(stored_kept.install_date.as_deref(), Some("2026-02-02"));
    assert_eq!(stored_kept.termination_date.as_deref(), Some("2027-02-02"));
    assert_eq!(stored_kept.commit_rate, Some(2000));
    assert_eq!(stored_kept.distance, Some(123.45));
    assert_eq!(stored_kept.distance_unit.as_deref(), Some("mi"));
    assert_eq!(
        stored_unowned(&pool, circuit).await?,
        unowned_before,
        "a merge never resets the unowned columns"
    );

    // A changed termination pointer is a new read decision: without it the
    // request refuses and no column changes.
    let (status, refused) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{CIRCUITS}/{circuit}"),
        Some(json!({
            "cid": omitted,
            "termination_a_id": other_termination.to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable new termination refuses the update: {refused}"
    );
    let after_refusal = stored_circuit(&pool, circuit).await?;
    assert_eq!(
        after_refusal.termination_a_id,
        Some(termination_a),
        "the refused update leaves the pointer unchanged"
    );
    assert_eq!(after_refusal.provider_id, provider);
    assert_eq!(
        stored_unowned(&pool, circuit).await?,
        unowned_before,
        "the refused update leaves the unowned columns unchanged"
    );

    // The independent Read grant admits exactly that changed reference.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            update_user,
            &format!("pip368 circuit termination read {update_user}"),
            "allow",
            "READ",
            other_termination,
        ),
    )
    .await?;
    let (status, switched) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{CIRCUITS}/{circuit}"),
        Some(json!({
            "cid": omitted,
            "termination_a_id": other_termination.to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the readable termination is attached: {switched}"
    );
    let switched_stored = stored_circuit(&pool, circuit).await?;
    assert_eq!(switched_stored.termination_a_id, Some(other_termination));
    assert_eq!(switched_stored.termination_z_id, Some(termination_z));
    assert_eq!(switched_stored.provider_id, provider);
    assert_eq!(
        switched_stored.commit_rate,
        Some(2000),
        "an unrelated column survives the reference change"
    );
    assert_eq!(stored_unowned(&pool, circuit).await?, unowned_before);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Bulk create is one request transaction: every candidate and reference is
/// decided before the first insert, an authority refusal rolls the whole batch
/// back, a SQL conflict stays a per-item error in the existing DTO, and only the
/// rows that actually persisted are returned and replayed.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_write_bulk_is_atomic_with_per_item_conflicts() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_writer", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("cb-p-{suffix}")).await?;
    let circuit_type =
        create_type(&harness.app, &harness.cookie, &format!("cb-t-{suffix}")).await?;
    let account = create_account(
        &harness.app,
        &harness.cookie,
        provider,
        &format!("cb-a-{suffix}"),
    )
    .await?;
    let tenant = create_tenant(&harness.app, &harness.cookie, &format!("cb-n-{suffix}")).await?;
    let parent = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("cb-parent-{suffix}"),
        &CircuitRefs {
            provider,
            r#type: circuit_type,
            account: None,
            tenant: None,
        },
    )
    .await?;
    let termination_a = seed_termination(&pool, parent, "A").await?;
    let termination_z = seed_termination(&pool, parent, "Z").await?;

    // Coarse Create + READ admits the batch; the stored rows are returned.
    let (bulk_user, bulk_username) = seed_restricted_user(&pool, "pip368-cb-ok").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            bulk_user,
            &format!("pip368 circuit bulk {bulk_user}"),
            &["CREATE", "READ"],
        ),
    )
    .await?;
    let bulk_cookie = login(&harness.app, &bulk_username).await?;
    let first_cid = format!("cb-one-{suffix}");
    let second_cid = format!("cb-two-{suffix}");
    let refs = WriteRefs {
        provider,
        r#type: circuit_type,
        account,
        tenant,
        termination_a,
        termination_z,
    };
    let (status, created) = request(
        &harness.app,
        &bulk_cookie,
        "POST",
        &format!("{CIRCUITS}/bulk"),
        Some(json!({
            "items": [
                circuit_body(&first_cid, &refs),
                circuit_body(&second_cid, &refs)
            ]
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the allowed batch: {created}");
    assert_eq!(
        created["errors"].as_array().map(Vec::len),
        Some(0),
        "no allowed item errors: {created}"
    );
    let rows = created["created"].as_array().cloned().unwrap_or_default();
    assert_eq!(rows.len(), 2, "both allowed rows are returned: {created}");
    for row in &rows {
        assert_eq!(
            response_keys(row),
            CIRCUIT_DETAIL_KEYS.to_vec(),
            "a bulk row is exactly the circuit DTO: {row}"
        );
        let id = Uuid::parse_str(row["id"].as_str().ok_or("created row id")?)?;
        let stored = stored_circuit(&pool, id).await?;
        assert_scalar_row(row, &stored);
    }
    assert_eq!(circuit_rows_with_cid(&pool, &first_cid).await?, 1);
    assert_eq!(circuit_rows_with_cid(&pool, &second_cid).await?, 1);

    // A batch with one unreadable reference is refused whole: the first valid
    // candidate must not be inserted.
    let (scoped_user, scoped_username) = seed_restricted_user(&pool, "pip368-cb-scoped").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            scoped_user,
            &format!("pip368 circuit bulk scoped create {scoped_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    for id in [provider, circuit_type] {
        publish_policy(
            &harness.app,
            &harness.cookie,
            &inventory_scoped(
                scoped_user,
                &format!("pip368 circuit bulk scoped read {scoped_user} {id}"),
                "allow",
                "READ",
                id,
            ),
        )
        .await?;
    }
    let scoped_cookie = login(&harness.app, &scoped_username).await?;
    let valid_cid = format!("cb-valid-{suffix}");
    let denied_cid = format!("cb-denied-{suffix}");
    let (status, refused) = request(
        &harness.app,
        &scoped_cookie,
        "POST",
        &format!("{CIRCUITS}/bulk"),
        Some(json!({
            "items": [
                {
                    "cid": valid_cid,
                    "status": "active",
                    "provider_id": provider.to_string(),
                    "type_id": circuit_type.to_string()
                },
                {
                    "cid": denied_cid,
                    "status": "active",
                    "provider_id": provider.to_string(),
                    "type_id": circuit_type.to_string(),
                    "termination_a_id": termination_a.to_string()
                }
            ]
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable reference refuses the whole batch: {refused}"
    );
    assert_eq!(
        circuit_rows_with_cid(&pool, &valid_cid).await?,
        0,
        "the authorized sibling was rolled back with the batch"
    );
    assert_eq!(circuit_rows_with_cid(&pool, &denied_cid).await?, 0);

    // The real `UNIQUE(provider_id, cid)` stays a per-item error with the
    // existing `errors` shape, while its sibling commits.
    let duplicate_cid = format!("cb-dup-{suffix}");
    let (status, conflicted) = request(
        &harness.app,
        &bulk_cookie,
        "POST",
        &format!("{CIRCUITS}/bulk"),
        Some(json!({
            "items": [
                {
                    "cid": duplicate_cid,
                    "status": "active",
                    "provider_id": provider.to_string(),
                    "type_id": circuit_type.to_string()
                },
                {
                    "cid": duplicate_cid,
                    "status": "planned",
                    "provider_id": provider.to_string(),
                    "type_id": circuit_type.to_string()
                }
            ]
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a per-item conflict is reported, not a request error: {conflicted}"
    );
    assert_eq!(
        conflicted["created"].as_array().map(Vec::len),
        Some(1),
        "only the first duplicate persists: {conflicted}"
    );
    let errors = conflicted["errors"].as_array().cloned().unwrap_or_default();
    assert_eq!(errors.len(), 1, "one per-item error: {conflicted}");
    let message = errors[0].as_str().unwrap_or_default();
    assert!(
        message.contains("Failed to insert circuit") && message.contains(&duplicate_cid),
        "the old error shape names the rejected candidate: {message}"
    );
    assert_eq!(circuit_rows_with_cid(&pool, &duplicate_cid).await?, 1);

    // Payload validation stays a request refusal before any insert.
    let invalid_cid = format!("cb-invalid-{suffix}");
    let (status, invalid) = request(
        &harness.app,
        &bulk_cookie,
        "POST",
        &format!("{CIRCUITS}/bulk"),
        Some(json!({
            "items": [
                {
                    "cid": "",
                    "status": "active",
                    "provider_id": provider.to_string(),
                    "type_id": circuit_type.to_string()
                }
            ]
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an empty cid is a validation refusal: {invalid}"
    );
    assert_eq!(circuit_rows_with_cid(&pool, &invalid_cid).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Delete authority is decided on the requested identity before any lookup, the
/// real circuit-group assignment stays a private/readable blocker, and the
/// legacy no-FK orphan gap for circuit terminations is preserved rather than
/// cleaned up.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_write_delete_keeps_group_blocker_and_orphan_gap() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_writer", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("cd-p-{suffix}")).await?;
    let circuit_type =
        create_type(&harness.app, &harness.cookie, &format!("cd-t-{suffix}")).await?;
    let parent = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("cd-parent-{suffix}"),
        &CircuitRefs {
            provider,
            r#type: circuit_type,
            account: None,
            tenant: None,
        },
    )
    .await?;
    let termination_a = seed_termination(&pool, parent, "A").await?;
    let member = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("cd-member-{suffix}"),
        &CircuitRefs {
            provider,
            r#type: circuit_type,
            account: None,
            tenant: None,
        },
    )
    .await?;
    sqlx::query("UPDATE circuits_circuit SET termination_a_id = $2 WHERE id = $1")
        .bind(member)
        .bind(termination_a)
        .execute(&pool)
        .await?;
    let (group, assignment) = seed_group_assignment(&pool, member).await?;

    // Delete authority plus no READ: the guard's block is refused privately and
    // names neither the assignment nor the group.
    let (private_user, private_username) = seed_restricted_user(&pool, "pip368-cd-private").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            private_user,
            &format!("pip368 circuit delete private {private_user}"),
            &["DELETE"],
        ),
    )
    .await?;
    let private_cookie = login(&harness.app, &private_username).await?;
    let (status, body) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{CIRCUITS}/{member}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "a group member is blocked");
    assert_eq!(body["code"], json!("CONFLICT"), "private refusal: {body}");
    assert!(
        body["details"].is_null(),
        "the private refusal carries no blocker projection: {body}"
    );
    for hidden in [assignment.to_string(), group.to_string()] {
        assert!(
            !body.to_string().contains(&hidden),
            "the private refusal must not expose {hidden}: {body}"
        );
    }
    let retained = stored_circuit(&pool, member).await?;
    assert_eq!(
        retained.termination_a_id,
        Some(termination_a),
        "a blocked delete keeps the circuit pointers"
    );
    let assignments: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuitgroupassignment WHERE id = $1")
            .bind(assignment)
            .fetch_one(&pool)
            .await?;
    assert_eq!(assignments, 1, "a blocked delete keeps the assignment");

    // A caller that may read the assignment sees the structured blocker.
    let (reader_user, reader_username) = seed_restricted_user(&pool, "pip368-cd-read").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            reader_user,
            &format!("pip368 circuit delete reader {reader_user}"),
            &["DELETE"],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            reader_user,
            &format!("pip368 circuit assignment read {reader_user}"),
            "allow",
            "READ",
            assignment,
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, readable) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{CIRCUITS}/{member}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "readable blocker status: {readable}"
    );
    assert_eq!(readable["code"], json!("DELETE_BLOCKED"));
    assert_eq!(
        readable["details"]["blockers"][0]["table"],
        json!("circuits_circuitgroupassignment"),
        "the readable blocker names the assignment table: {readable}"
    );
    assert_eq!(
        readable["details"]["blockers"][0]["examples"][0]["id"],
        json!(assignment.to_string())
    );
    assert_eq!(
        stored_circuit(&pool, member).await?.termination_a_id,
        Some(termination_a)
    );

    // An authorized delete of an absent identity keeps the existing zero-row 204.
    let (status, _) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{CIRCUITS}/{}", Uuid::now_v7()),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "an authorized absent id keeps the zero-row 204"
    );

    // Delete authority is decided before the lookup: a caller without it gets
    // the same refusal for a present and an absent id.
    let (readonly_user, readonly_username) = seed_restricted_user(&pool, "pip368-cd-none").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            readonly_user,
            &format!("pip368 circuit read only {readonly_user}"),
            &["READ"],
        ),
    )
    .await?;
    let readonly_cookie = login(&harness.app, &readonly_username).await?;
    for target in [member, Uuid::now_v7()] {
        let (status, _) = request(
            &harness.app,
            &readonly_cookie,
            "DELETE",
            &format!("{CIRCUITS}/{target}"),
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "no Delete right refuses {target} before any lookup"
        );
    }

    // Pre-existing gap, not this phase's cleanup: `circuits_circuittermination
    // .circuit_id` has no foreign key and the termination pointers are plain
    // ids, so deleting an ungrouped circuit leaves its termination row behind.
    let orphan = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("cd-orphan-{suffix}"),
        &CircuitRefs {
            provider,
            r#type: circuit_type,
            account: None,
            tenant: None,
        },
    )
    .await?;
    let orphan_termination = seed_termination(&pool, orphan, "A").await?;
    sqlx::query("UPDATE circuits_circuit SET termination_a_id = $2 WHERE id = $1")
        .bind(orphan)
        .bind(orphan_termination)
        .execute(&pool)
        .await?;
    let (status, _) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{CIRCUITS}/{orphan}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "the ungrouped circuit deletes"
    );
    let circuit_left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuit WHERE id = $1")
            .bind(orphan)
            .fetch_one(&pool)
            .await?;
    assert_eq!(circuit_left, 0, "the circuit row is gone");
    let orphan_owner: Option<Uuid> =
        sqlx::query_scalar("SELECT circuit_id FROM circuits_circuittermination WHERE id = $1")
            .bind(orphan_termination)
            .fetch_optional(&pool)
            .await?;
    assert_eq!(
        orphan_owner,
        Some(orphan),
        "the termination row survives and keeps the deleted circuit id: \
         pre-existing no-FK orphan gap, not a new cleanup contract"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
