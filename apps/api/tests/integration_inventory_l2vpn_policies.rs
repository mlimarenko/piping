//! PIP-368: L2VPN (`vpn.l2vpn`) reads are filtered by the caller's typed
//! Inventory row predicate and the `tenant_name` label is decided by the
//! `tenancy.tenant` class's own predicate. `owner_name` follows the readable row
//! because `users.owner` is an admin-owned label model with no Inventory policy
//! class; route-target memberships stay structural id arrays.
//!
//! The class is a registered coarse public type: the classifier derives its row
//! across the object-reference registry with no attribute keys and there is no
//! explicit policy row, so the typed `object_type` fixtures below are seeded
//! directly and labelled — that shape is not publicly authorable and the matrix
//! is unchanged. The empty declared facet set is a boundary this suite proves in
//! both directions: the public writer refuses a `tenant_id`/`status` facet for
//! the family, and a stored one fails closed as a row-level deny rather than
//! widening the collection. Tenant label visibility never uses such a facet: it
//! is the Tenant's own existing Read scope.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::custom_fields::domain::{
    CustomFieldType, FilterLogic, NewCustomFieldDefinition, UiEditable, UiVisible,
};
use serde_json::{Map, Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const L2VPNS: &str = "/api/v1/inventory/l2vpns";
const TENANTS: &str = "/api/v1/inventory/tenants";
const OWNERS: &str = "/api/v1/inventory/owners";
const ROUTE_TARGETS: &str = "/api/v1/inventory/route_targets";
const L2VPN_TOKEN: &str = "vpn.l2vpn";
const TENANT_TOKEN: &str = "tenancy.tenant";

/// The exact single-object and list row: the stored scalar columns, both
/// route-target id arrays and the two reference labels.
const L2VPN_KEYS: [&str; 18] = [
    "comments",
    "created",
    "custom_fields",
    "description",
    "export_targets",
    "id",
    "identifier",
    "import_targets",
    "last_updated",
    "name",
    "owner_id",
    "owner_name",
    "slug",
    "status",
    "tags",
    "tenant_id",
    "tenant_name",
    "type",
];

/// A decimal value above 2^53: only a string-preserving projection can return it
/// unchanged, so the roundtrip assertion proves identifier precision.
const WIDE_IDENTIFIER: i64 = 9_007_199_254_740_993;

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

/// An object-scoped allow/deny on the given `inventory:<id>` resources.
fn inventory_scoped(user: Uuid, name: &str, effect: &str, action: &str, ids: &[Uuid]) -> Value {
    let resources: Vec<String> = ids.iter().map(|id| format!("inventory:{id}")).collect();
    json!({
        "name": name,
        "effect": effect,
        "actions": [action],
        "resource_types": ["inventory"],
        "resources": resources,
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

/// A typed `object_type`-discriminated allow seeded directly. `vpn.l2vpn` and
/// `tenancy.tenant` are scoped coarse, so the public writer rejects such a policy
/// for the class; the fixture is labelled for that reason and the cache is
/// bumped.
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

async fn request_bearer(
    app: &Router,
    token: &str,
    method: &str,
    path: &str,
) -> TestResult<(StatusCode, Value)> {
    let (status, bytes) =
        common::request_with_auth(app, method, path, None, None, Some(token)).await?;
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

async fn create_owner(app: &Router, cookie: &str, name: &str) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        OWNERS,
        Some(json!({"name": name, "description": ""})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("owner create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("owner id")?)?)
}

async fn create_route_target(app: &Router, cookie: &str, name: &str) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        ROUTE_TARGETS,
        Some(json!({"name": name})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("route target create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(
        body["id"].as_str().ok_or("route target id")?,
    )?)
}

struct L2VpnRefs {
    tenant: Option<Uuid>,
    owner: Option<Uuid>,
    import_targets: Vec<Uuid>,
    export_targets: Vec<Uuid>,
}

#[allow(
    clippy::too_many_arguments,
    reason = "the fixture names each stored column once so the roundtrip anchor stays explicit"
)]
async fn create_l2vpn(
    app: &Router,
    cookie: &str,
    name: &str,
    slug: &str,
    vpn_type: &str,
    status: &str,
    identifier: i64,
    refs: &L2VpnRefs,
) -> TestResult<Uuid> {
    let mut body = json!({
        "name": name,
        "slug": slug,
        "type": vpn_type,
        "status": status,
        "identifier": identifier.to_string(),
        "description": format!("{name} description"),
        "comments": format!("{name} comments"),
        "import_targets": refs.import_targets.iter().map(Uuid::to_string).collect::<Vec<_>>(),
        "export_targets": refs.export_targets.iter().map(Uuid::to_string).collect::<Vec<_>>(),
    });
    if let Some(tenant) = refs.tenant {
        body["tenant_id"] = json!(tenant.to_string());
    }
    if let Some(owner) = refs.owner {
        body["owner_id"] = json!(owner.to_string());
    }
    let (status, created) = request(app, cookie, "POST", L2VPNS, Some(body)).await?;
    if status != StatusCode::CREATED {
        return Err(format!("l2vpn create answered {status}: {created}").into());
    }
    // The stored identifier is echoed as the canonical decimal string.
    assert_eq!(created["identifier"], json!(identifier.to_string()));
    Ok(Uuid::parse_str(created["id"].as_str().ok_or("l2vpn id")?)?)
}

/// The stored scalar row, so every response value is compared with the database
/// rather than with a restated fixture constant.
struct L2VpnRow {
    name: String,
    slug: String,
    vpn_type: String,
    status: String,
    identifier: Option<i64>,
    tenant_id: Option<Uuid>,
    owner_id: Option<Uuid>,
    description: String,
    comments: String,
    import_targets: Vec<Uuid>,
    export_targets: Vec<Uuid>,
}

async fn stored_l2vpn(pool: &sqlx::PgPool, id: Uuid) -> TestResult<L2VpnRow> {
    let row: (
        String,
        String,
        String,
        String,
        Option<i64>,
        Option<Uuid>,
        Option<Uuid>,
        String,
        String,
        Vec<Uuid>,
        Vec<Uuid>,
    ) = sqlx::query_as(
        "SELECT v.name, v.slug, v.type, v.status, v.identifier, v.tenant_id, v.owner_id, \
         v.description, v.comments, \
         ARRAY(SELECT routetarget_id FROM vpn_l2vpn_import_targets WHERE l2vpn_id=v.id \
               ORDER BY routetarget_id), \
         ARRAY(SELECT routetarget_id FROM vpn_l2vpn_export_targets WHERE l2vpn_id=v.id \
               ORDER BY routetarget_id) \
         FROM vpn_l2vpn v WHERE v.id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    Ok(L2VpnRow {
        name: row.0,
        slug: row.1,
        vpn_type: row.2,
        status: row.3,
        identifier: row.4,
        tenant_id: row.5,
        owner_id: row.6,
        description: row.7,
        comments: row.8,
        import_targets: row.9,
        export_targets: row.10,
    })
}

fn id_strings(ids: &[Uuid]) -> Vec<String> {
    ids.iter().map(Uuid::to_string).collect()
}

/// The stored row is what both responses carry: every value is compared with the
/// database anchor, including the id arrays in their stored order.
fn assert_scalar_row(row: &Value, stored: &L2VpnRow) {
    assert_eq!(response_keys(row), L2VPN_KEYS.to_vec(), "row DTO: {row}");
    assert_eq!(row["name"], json!(stored.name.as_str()));
    assert_eq!(row["slug"], json!(stored.slug.as_str()));
    assert_eq!(row["type"], json!(stored.vpn_type.as_str()));
    assert_eq!(row["status"], json!(stored.status.as_str()));
    assert_eq!(
        row["identifier"],
        json!(stored.identifier.map(|value| value.to_string())),
        "the identifier keeps its full decimal precision as a string"
    );
    assert_eq!(
        row["tenant_id"],
        json!(stored.tenant_id.map(|id| id.to_string()))
    );
    assert_eq!(
        row["owner_id"],
        json!(stored.owner_id.map(|id| id.to_string()))
    );
    assert_eq!(row["description"], json!(stored.description.as_str()));
    assert_eq!(row["comments"], json!(stored.comments.as_str()));
    assert_eq!(
        row["import_targets"],
        json!(id_strings(&stored.import_targets)),
        "route targets keep their stored order"
    );
    assert_eq!(
        row["export_targets"],
        json!(id_strings(&stored.export_targets))
    );
    assert_eq!(row["tags"], json!(Vec::<String>::new()));
    assert_eq!(row["custom_fields"], json!({}));
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn l2vpn_read_scope_is_filtered_and_tenant_labels_are_independent() -> TestResult {
    let harness = isolated_app::harness("pip368_l2vpn", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let tenant_alpha = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("l2vpn-tn-a-{suffix}"),
    )
    .await?;
    let tenant_beta = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("l2vpn-tn-b-{suffix}"),
    )
    .await?;
    let owner = create_owner(
        &harness.app,
        &harness.cookie,
        &format!("l2vpn-own-{suffix}"),
    )
    .await?;
    let target_a =
        create_route_target(&harness.app, &harness.cookie, &format!("65000:1-{suffix}")).await?;
    let target_b =
        create_route_target(&harness.app, &harness.cookie, &format!("65000:2-{suffix}")).await?;

    // The import list is submitted in the reverse of its stored order, so the
    // ordered array in both responses is a real projection rather than an echo.
    let alpha = create_l2vpn(
        &harness.app,
        &harness.cookie,
        &format!("l2vpn-alpha-{suffix}"),
        &format!("l2vpn-alpha-{suffix}"),
        "vpls",
        "active",
        WIDE_IDENTIFIER,
        &L2VpnRefs {
            tenant: Some(tenant_alpha),
            owner: Some(owner),
            import_targets: vec![target_b, target_a],
            export_targets: vec![target_a],
        },
    )
    .await?;
    let beta = create_l2vpn(
        &harness.app,
        &harness.cookie,
        &format!("l2vpn-beta-{suffix}"),
        &format!("l2vpn-beta-{suffix}"),
        "evpn-vpws",
        "planned",
        -7,
        &L2VpnRefs {
            tenant: Some(tenant_beta),
            owner: None,
            import_targets: vec![],
            export_targets: vec![target_b],
        },
    )
    .await?;
    let denied = create_l2vpn(
        &harness.app,
        &harness.cookie,
        &format!("l2vpn-denied-{suffix}"),
        &format!("l2vpn-denied-{suffix}"),
        "vpws",
        "active",
        42,
        &L2VpnRefs {
            tenant: Some(tenant_alpha),
            owner: Some(owner),
            import_targets: vec![target_a],
            export_targets: vec![],
        },
    )
    .await?;

    let stored_alpha = stored_l2vpn(&pool, alpha).await?;
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM vpn_l2vpn")
        .fetch_one(&pool)
        .await?;
    assert_eq!(db_total, 3);

    // The admin read is the full canonical projection: exact key set, stored
    // scalar values and both labels resolved.
    let tenant_alpha_name: String =
        sqlx::query_scalar("SELECT name FROM tenancy_tenant WHERE id = $1")
            .bind(tenant_alpha)
            .fetch_one(&pool)
            .await?;
    let tenant_beta_name: String =
        sqlx::query_scalar("SELECT name FROM tenancy_tenant WHERE id = $1")
            .bind(tenant_beta)
            .fetch_one(&pool)
            .await?;
    let owner_name: String = sqlx::query_scalar("SELECT name FROM users_owner WHERE id = $1")
        .bind(owner)
        .fetch_one(&pool)
        .await?;
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{L2VPNS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "admin detail: {detail}");
    assert_scalar_row(&detail, &stored_alpha);
    assert_eq!(detail["tenant_name"], json!(tenant_alpha_name.as_str()));
    assert_eq!(detail["owner_name"], json!(owner_name.as_str()));
    assert_eq!(
        stored_alpha.import_targets,
        vec![
            std::cmp::min(target_a, target_b),
            std::cmp::max(target_a, target_b)
        ],
        "the stored membership order is ascending id"
    );

    let all = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{L2VPNS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&all), 3);
    assert_scalar_row(&item(&all, alpha), &stored_alpha);

    // Declared filters, search and ordering keep their exact semantics.
    let by_name = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!(
            "{L2VPNS}?name=l2vpn-alpha-{suffix},l2vpn-beta-{suffix}&sort=identifier&order=asc&limit=100"
        ),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&by_name), 2);
    assert_eq!(
        item_ids(&by_name),
        vec![beta.to_string(), alpha.to_string()]
    );
    let by_type = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{L2VPNS}?type=vpls&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&by_type), 1);
    assert_eq!(item_ids(&by_type), vec![alpha.to_string()]);
    let by_status = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{L2VPNS}?status=active&sort=identifier&order=asc&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&by_status), 2);
    assert_eq!(
        item_ids(&by_status),
        vec![denied.to_string(), alpha.to_string()]
    );
    let by_tenant = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{L2VPNS}?tenant_id={tenant_alpha}&sort=identifier&order=asc&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&by_tenant), 2);
    assert_eq!(
        item_ids(&by_tenant),
        vec![denied.to_string(), alpha.to_string()]
    );
    let by_owner = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{L2VPNS}?owner_id={owner}&sort=identifier&order=asc&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&by_owner), 2);
    assert_eq!(
        item_ids(&by_owner),
        vec![denied.to_string(), alpha.to_string()]
    );
    let by_identifier = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{L2VPNS}?identifier={WIDE_IDENTIFIER}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&by_identifier), 1);
    assert_eq!(item_ids(&by_identifier), vec![alpha.to_string()]);
    assert_eq!(
        item(&by_identifier, alpha)["identifier"],
        json!(WIDE_IDENTIFIER.to_string()),
        "the identifier filter does not degrade the echoed precision"
    );
    let by_search = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{L2VPNS}?search=l2vpn-alpha-{suffix}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&by_search), 1);
    assert_eq!(item_ids(&by_search), vec![alpha.to_string()]);
    let page = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{L2VPNS}?sort=identifier&order=asc&limit=1&offset=1"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&page), 3, "the page keeps the filtered total");
    assert_eq!(item_ids(&page), vec![denied.to_string()]);
    let empty_offset = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{L2VPNS}?limit=1&offset=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&empty_offset),
        3,
        "an empty page keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    // A resource-level READ plus a row deny: the deny is absent from page, total,
    // search and detail.
    let (reader, reader_username) = seed_restricted_user(&pool, "pip368-l2vpn-read").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(reader, &format!("pip368 l2vpn read {reader}"), &["READ"]),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            reader,
            &format!("pip368 l2vpn row deny {reader}"),
            "deny",
            "READ",
            &[denied],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let reader_page = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{L2VPNS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&reader_page), 2, "the denied row is hidden");
    assert!(item_ids(&reader_page).contains(&alpha.to_string()));
    assert!(item_ids(&reader_page).contains(&beta.to_string()));
    assert!(!item_ids(&reader_page).contains(&denied.to_string()));
    assert_eq!(
        item(&reader_page, alpha)["tenant_name"],
        json!(tenant_alpha_name.as_str()),
        "a resource-level grant also reads the tenant label"
    );
    let denied_search = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{L2VPNS}?search=l2vpn-denied-{suffix}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&denied_search),
        0,
        "the denied row must not match search"
    );
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{L2VPNS}/{denied}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a hidden row reads as missing"
    );
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{L2VPNS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    // An object-scoped grant on exactly these three ids reads every row but no
    // tenant label: the tenant class has no grant, so its names stay withheld
    // while the structural ids and the row survive.
    let (label_user, label_username) = seed_restricted_user(&pool, "pip368-l2vpn-label").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            label_user,
            &format!("pip368 l2vpn row scope {label_user}"),
            "allow",
            "READ",
            &[alpha, beta, denied],
        ),
    )
    .await?;
    let label_cookie = login(&harness.app, &label_username).await?;
    let hidden_labels = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{L2VPNS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&hidden_labels),
        3,
        "the object scope sees exactly its three rows"
    );
    let hidden_row = item(&hidden_labels, alpha);
    assert_eq!(hidden_row["tenant_id"], json!(tenant_alpha.to_string()));
    assert_eq!(
        hidden_row["owner_id"],
        json!(owner.to_string()),
        "the owner id is structural"
    );
    assert_eq!(
        hidden_row["owner_name"],
        json!(owner_name.as_str()),
        "users.owner is an admin-owned label model: it follows the readable row"
    );
    assert!(
        hidden_row["tenant_name"].is_null(),
        "the tenant name needs its own class read: {hidden_row}"
    );
    assert!(
        item(&hidden_labels, beta)["tenant_name"].is_null(),
        "the second tenant is independent"
    );
    for hidden_name in [&tenant_alpha_name, &tenant_beta_name] {
        let hidden_search = request(
            &harness.app,
            &label_cookie,
            "GET",
            &format!("{L2VPNS}?search={hidden_name}&limit=100"),
            None,
        )
        .await?
        .1;
        assert_eq!(
            total(&hidden_search),
            0,
            "the hidden tenant name {hidden_name} must not be searchable"
        );
    }
    let label_sort = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{L2VPNS}?sort=name&order=asc&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&label_sort),
        3,
        "ordering never changes the visible set"
    );
    assert!(item(&label_sort, alpha)["tenant_name"].is_null());

    // Adding Tenant Read for exactly one tenant resolves only that label: the
    // class is independent per row, not per collection.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            label_user,
            &format!("pip368 l2vpn tenant alpha read {label_user}"),
            "allow",
            "READ",
            &[tenant_alpha],
        ),
    )
    .await?;
    let one_label = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{L2VPNS}?sort=identifier&order=asc&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&one_label), 3, "the row scope is unchanged");
    assert_eq!(
        item(&one_label, alpha)["tenant_name"],
        json!(tenant_alpha_name.as_str()),
        "the readable tenant resolves its label"
    );
    assert_eq!(
        item(&one_label, denied)["tenant_name"],
        json!(tenant_alpha_name.as_str())
    );
    assert!(
        item(&one_label, beta)["tenant_name"].is_null(),
        "the unread tenant stays masked: {}",
        item(&one_label, beta)
    );
    let visible_search = request(
        &harness.app,
        &label_cookie,
        "GET",
        &format!("{L2VPNS}?search={tenant_alpha_name}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        item_ids(&visible_search),
        Vec::<String>::new(),
        "the row search never reads a label alias, visible or not"
    );
    assert_eq!(total(&visible_search), 0);

    // The exact public object grant: no collection-wide read at all.
    let (object_user, object_username) = seed_restricted_user(&pool, "pip368-l2vpn-object").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            object_user,
            &format!("pip368 l2vpn object read {object_user}"),
            "allow",
            "READ",
            &[alpha],
        ),
    )
    .await?;
    let object_cookie = login(&harness.app, &object_username).await?;
    let (status, single) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{L2VPNS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an object-scoped read reads its object"
    );
    assert_eq!(single["id"], json!(alpha.to_string()));
    assert_scalar_row(&single, &stored_alpha);
    assert!(
        single["tenant_name"].is_null(),
        "the object grant does not carry a tenant read"
    );
    let object_page = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{L2VPNS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(object_page.0, StatusCode::OK);
    assert_eq!(total(&object_page.1), 1);
    assert_eq!(item_ids(&object_page.1), vec![alpha.to_string()]);
    let (status, _) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{L2VPNS}/{beta}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an object outside the grant reads as missing"
    );

    // A read-scoped PAT narrows the same candidate set through the canonical
    // token ceiling; no collection-wide read is implied by the subject's grant.
    let (status, token_body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 l2vpn read token {suffix}"),
            "scopes": [{
                "action": "read",
                "resource_type": "inventory",
                "resource_pattern": format!("inventory:{beta}"),
            }],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "token create: {token_body}");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let (status, pat_page) =
        request_bearer(&harness.app, &bearer, "GET", &format!("{L2VPNS}?limit=100")).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the PAT collection read: {pat_page}"
    );
    assert_eq!(total(&pat_page), 1, "the token ceiling filters the rows");
    assert_eq!(item_ids(&pat_page), vec![beta.to_string()]);
    assert!(
        item(&pat_page, beta)["tenant_name"].is_null(),
        "the ceiling also bounds the label class: {}",
        item(&pat_page, beta)
    );
    let (status, pat_detail) =
        request_bearer(&harness.app, &bearer, "GET", &format!("{L2VPNS}/{beta}")).await?;
    assert_eq!(status, StatusCode::OK, "the PAT detail read: {pat_detail}");
    let (status, _) =
        request_bearer(&harness.app, &bearer, "GET", &format!("{L2VPNS}/{alpha}")).await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an object outside the token ceiling reads as missing"
    );

    // No applicable grant at all is refused, not rendered as an empty page.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-l2vpn-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(&harness.app, &none_cookie, "GET", L2VPNS, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no read grant is refused");
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{L2VPNS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the detail read is refused by the same decision"
    );

    // The typed `object_type` fixtures are not publicly authorable for this
    // coarse class. A matching `vpn.l2vpn` tag reads every row while the tenant
    // tag is a mismatch; the tenant tag then resolves the labels.
    let (typed_user, typed_username) = seed_restricted_user(&pool, "pip368-l2vpn-typed").await?;
    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 l2vpn typed read {typed_user}"),
        "READ",
        L2VPN_TOKEN,
    )
    .await?;
    let typed_cookie = login(&harness.app, &typed_username).await?;
    let typed_page = request(
        &harness.app,
        &typed_cookie,
        "GET",
        &format!("{L2VPNS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&typed_page),
        3,
        "a matching object_type tag reads the class"
    );
    assert!(
        item(&typed_page, alpha)["tenant_name"].is_null(),
        "a vpn.l2vpn tag is a tenant-class mismatch: {}",
        item(&typed_page, alpha)
    );
    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 l2vpn typed tenant read {typed_user}"),
        "READ",
        TENANT_TOKEN,
    )
    .await?;
    let typed_labelled = request(
        &harness.app,
        &typed_cookie,
        "GET",
        &format!("{L2VPNS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&typed_labelled), 3);
    assert_eq!(
        item(&typed_labelled, alpha)["tenant_name"],
        json!(tenant_alpha_name.as_str()),
        "the matching tenant tag resolves the label"
    );

    let refused = inventory_allow(reader, &format!("pip368 l2vpn typed {reader}"), &["READ"]);
    let mut refused = refused;
    refused["constraints"] = json!({"attributes": {"object_type": L2VPN_TOKEN}});
    let payload = refused.to_string();
    let (status, body) = common::request_with_auth(
        &harness.app,
        "POST",
        "/api/v1/admin/access-control/policies",
        Some(payload.as_str()),
        Some(&harness.cookie),
        None,
    )
    .await?;
    assert!(
        !status.is_success(),
        "a typed Read is not authorable for vpn.l2vpn: {status} {body:?}"
    );

    // The declared facet set of this family is empty, so a `tenant_id` or
    // `status` facet cannot be authored for it: the public writer refuses the
    // constraint instead of storing one the row projection could not render.
    for facet in ["tenant_id", "status"] {
        let mut refused =
            inventory_allow(reader, &format!("pip368 l2vpn {facet} {reader}"), &["READ"]);
        refused["constraints"] =
            json!({"attributes": {"object_type": L2VPN_TOKEN, facet: tenant_alpha.to_string()}});
        let payload = refused.to_string();
        let (status, body) = common::request_with_auth(
            &harness.app,
            "POST",
            "/api/v1/admin/access-control/policies",
            Some(payload.as_str()),
            Some(&harness.cookie),
            None,
        )
        .await?;
        assert!(
            !status.is_success(),
            "the {facet} facet is not authorable for vpn.l2vpn: {status} {body:?}"
        );
    }

    // A stored facet constraint cannot arise through the public writer, so the
    // fixture is seeded directly and labelled. The projection does not render the
    // facet and fails closed: no row is visible, rather than an allow leg the SQL
    // could not evaluate admitting the whole collection.
    let (facet_user, facet_username) = seed_restricted_user(&pool, "pip368-l2vpn-facet").await?;
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) \
         VALUES ($1, $2, 'allow', '[\"READ\"]'::jsonb, '[\"INVENTORY\"]'::jsonb, $3, $4, \
         '[]'::jsonb, true)",
    )
    .bind(Uuid::now_v7())
    .bind(format!("pip368 l2vpn tenant facet {facet_user}"))
    .bind(json!({"attributes": {
        "object_type": L2VPN_TOKEN,
        "tenant_id": tenant_alpha.to_string(),
    }}))
    .bind(json!([format!("user:{facet_user}")]))
    .execute(&pool)
    .await?;
    bump_policy_cache().await?;
    let facet_cookie = login(&harness.app, &facet_username).await?;
    let (status, facet_page) = request(
        &harness.app,
        &facet_cookie,
        "GET",
        &format!("{L2VPNS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unrenderable facet is a row-level deny, not a refused request: {facet_page}"
    );
    assert_eq!(
        total(&facet_page),
        0,
        "the unsupported facet admits no row: {facet_page}"
    );
    let (status, _) = request(
        &harness.app,
        &facet_cookie,
        "GET",
        &format!("{L2VPNS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the unsupported facet hides the row instead of widening it"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

const SECRET_VALUE: &str = "pip368-l2vpn-managed-secret";

async fn seed_custom_field(
    state: &piping_backend::app::AppState,
    field: &str,
    is_secret: bool,
) -> TestResult {
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'vpn' AND model = 'l2vpn'",
    )
    .fetch_one(&state.db_pool)
    .await?;
    state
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

/// Store both fields through the production value services: the non-secret one
/// lands in the row's `custom_field_data`, the managed secret produces intents
/// applied against the secrets context.
async fn seed_values(
    state: &piping_backend::app::AppState,
    entity: Uuid,
    public_field: &str,
    secret_field: &str,
) -> TestResult {
    let mut set = Map::new();
    set.insert(public_field.to_owned(), json!("pip368-public-value"));
    set.insert(secret_field.to_owned(), json!(SECRET_VALUE));
    let outcome = state
        .services
        .custom_field_values
        .write_for_entity_token("vpn.l2vpn", &set, Default::default())
        .await?;
    sqlx::query("UPDATE vpn_l2vpn SET custom_field_data = $2 WHERE id = $1")
        .bind(entity)
        .bind(&outcome.custom_field_data)
        .execute(&state.db_pool)
        .await?;
    state
        .services
        .custom_field_values
        .apply_secret_intents(entity, outcome.secret_intents)
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn l2vpn_custom_fields_mask_secrets_without_rewriting_storage() -> TestResult {
    let harness = isolated_app::harness("pip368_l2vpn_cf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let public_field = format!("pip368_public_{suffix}");
    let secret_field = format!("pip368_secret_{suffix}");
    seed_custom_field(&harness.state, &public_field, false).await?;
    seed_custom_field(&harness.state, &secret_field, true).await?;

    let entity = create_l2vpn(
        &harness.app,
        &harness.cookie,
        &format!("l2vpn-cf-{suffix}"),
        &format!("l2vpn-cf-{suffix}"),
        "vpls",
        "active",
        1,
        &L2VpnRefs {
            tenant: None,
            owner: None,
            import_targets: vec![],
            export_targets: vec![],
        },
    )
    .await?;
    seed_values(&harness.state, entity, &public_field, &secret_field).await?;

    // The stored anchors: the non-secret document holds no secret key, and the
    // ciphertext plus its usage binding are the values a read must not touch.
    let stored_document: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM vpn_l2vpn WHERE id = $1")
            .bind(entity)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_document[secret_field.as_str()],
        Value::Null,
        "the row document never stores a managed secret: {stored_document}"
    );
    assert_eq!(
        stored_document[public_field.as_str()],
        json!("pip368-public-value")
    );
    let ciphertext_before: String = sqlx::query_scalar(
        "SELECT ss.encrypted_value FROM secrets_store ss \
         JOIN secret_usage_binding b ON b.secret_id = ss.secret_id \
         WHERE b.consumer_type = 'inventory_custom_field' AND b.consumer_id = $1 \
           AND b.field_key = $2",
    )
    .bind(entity)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    let binding_before: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        "SELECT max(b.updated_at) FROM secret_usage_binding b \
         WHERE b.consumer_type = 'inventory_custom_field' AND b.consumer_id = $1",
    )
    .bind(entity)
    .fetch_one(&pool)
    .await?;

    // A caller with the row read but no `Secret` authority: the public field is
    // the canonical value and the managed field is the canonical mask.
    let (reader, reader_username) = seed_restricted_user(&pool, "pip368-l2vpn-cf").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            reader,
            &format!("pip368 l2vpn cf read {reader}"),
            "allow",
            "READ",
            &[entity],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;

    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{L2VPNS}/{entity}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "detail: {detail}");
    assert_eq!(response_keys(&detail), L2VPN_KEYS.to_vec());
    assert_eq!(
        detail["custom_fields"][public_field.as_str()],
        json!("pip368-public-value"),
        "a public custom field is the canonical stored value"
    );
    assert_eq!(
        detail["custom_fields"][secret_field.as_str()],
        json!("****"),
        "a managed secret stays masked without its authority: {detail}"
    );
    let page = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{L2VPNS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&page), 1);
    let listed = item(&page, entity);
    assert_eq!(
        listed["custom_fields"][public_field.as_str()],
        json!("pip368-public-value")
    );
    assert_eq!(
        listed["custom_fields"][secret_field.as_str()],
        json!("****")
    );
    assert_eq!(
        listed["custom_fields"], detail["custom_fields"],
        "the list and detail project the same masked map"
    );

    // Neither read rewrote the stored document, re-encrypted the secret or
    // re-bound its usage row.
    let stored_after: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM vpn_l2vpn WHERE id = $1")
            .bind(entity)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_after, stored_document);
    let ciphertext_after: String = sqlx::query_scalar(
        "SELECT ss.encrypted_value FROM secrets_store ss \
         JOIN secret_usage_binding b ON b.secret_id = ss.secret_id \
         WHERE b.consumer_type = 'inventory_custom_field' AND b.consumer_id = $1 \
           AND b.field_key = $2",
    )
    .bind(entity)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(ciphertext_after, ciphertext_before);
    let binding_after: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        "SELECT max(b.updated_at) FROM secret_usage_binding b \
         WHERE b.consumer_type = 'inventory_custom_field' AND b.consumer_id = $1",
    )
    .bind(entity)
    .fetch_one(&pool)
    .await?;
    assert_eq!(binding_after, binding_before);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// An allow on the given `inventory:<id>` resources for several actions.
fn inventory_scoped_actions(
    user: Uuid,
    name: &str,
    effect: &str,
    actions: &[&str],
    ids: &[Uuid],
) -> Value {
    let resources: Vec<String> = ids.iter().map(|id| format!("inventory:{id}")).collect();
    json!({
        "name": name,
        "effect": effect,
        "actions": actions,
        "resource_types": ["inventory"],
        "resources": resources,
        "subjects": [format!("user:{user}")],
        "enabled": true,
    })
}

/// A real `ipam_vlan` row for a termination endpoint, seeded directly because the
/// VLAN surface is not this slice's owner.
async fn seed_vlan(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let suffix = unique_suffix();
    let vid = i16::from_str_radix(&suffix[suffix.len() - 3..], 16).unwrap_or(0) % 3000 + 10;
    sqlx::query(
        "INSERT INTO ipam_vlan (id, custom_field_data, vid, name, status, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, 'active', '', '')",
    )
    .bind(id)
    .bind(vid)
    .bind(format!("{prefix}-vlan-{suffix}"))
    .execute(pool)
    .await?;
    Ok(id)
}

async fn l2vpn_row_count(pool: &sqlx::PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM vpn_l2vpn WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn l2vpn_writer_authority_changed_references_and_stored_echo() -> TestResult {
    let harness = isolated_app::harness("pip368_l2vpn_w", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let tenant_alpha =
        create_tenant(&harness.app, &harness.cookie, &format!("l2w-tn-a-{suffix}")).await?;
    let tenant_beta =
        create_tenant(&harness.app, &harness.cookie, &format!("l2w-tn-b-{suffix}")).await?;
    let owner_alpha = create_owner(
        &harness.app,
        &harness.cookie,
        &format!("l2w-own-a-{suffix}"),
    )
    .await?;
    let owner_beta = create_owner(
        &harness.app,
        &harness.cookie,
        &format!("l2w-own-b-{suffix}"),
    )
    .await?;
    let target_alpha =
        create_route_target(&harness.app, &harness.cookie, &format!("65001:1-{suffix}")).await?;
    let target_beta =
        create_route_target(&harness.app, &harness.cookie, &format!("65001:2-{suffix}")).await?;

    let beta_name = format!("l2w-beta-{suffix}");
    let beta = create_l2vpn(
        &harness.app,
        &harness.cookie,
        &beta_name,
        &format!("l2w-beta-{suffix}"),
        "vpls",
        "active",
        2,
        &L2VpnRefs {
            tenant: Some(tenant_beta),
            owner: Some(owner_beta),
            import_targets: vec![target_beta],
            export_targets: vec![],
        },
    )
    .await?;
    let delta_name = format!("l2w-delta-{suffix}");
    let delta = create_l2vpn(
        &harness.app,
        &harness.cookie,
        &delta_name,
        &format!("l2w-delta-{suffix}"),
        "vpls",
        "planned",
        3,
        &L2VpnRefs {
            tenant: Some(tenant_alpha),
            owner: Some(owner_alpha),
            import_targets: vec![],
            export_targets: vec![],
        },
    )
    .await?;
    let alpha_name = format!("l2w-alpha-{suffix}");
    let alpha = create_l2vpn(
        &harness.app,
        &harness.cookie,
        &alpha_name,
        &format!("l2w-alpha-{suffix}"),
        "vpls",
        "planned",
        1,
        &L2VpnRefs {
            tenant: Some(tenant_alpha),
            owner: Some(owner_alpha),
            import_targets: vec![target_alpha],
            export_targets: vec![],
        },
    )
    .await?;
    sqlx::query("UPDATE vpn_l2vpn SET description = 'delta description', comments = 'delta comments' WHERE id = $1")
        .bind(delta)
        .execute(&pool)
        .await?;

    let owner_beta_name: String = sqlx::query_scalar("SELECT name FROM users_owner WHERE id = $1")
        .bind(owner_beta)
        .fetch_one(&pool)
        .await?;
    let owner_alpha_name: String = sqlx::query_scalar("SELECT name FROM users_owner WHERE id = $1")
        .bind(owner_alpha)
        .fetch_one(&pool)
        .await?;
    let tenant_alpha_name: String =
        sqlx::query_scalar("SELECT name FROM tenancy_tenant WHERE id = $1")
            .bind(tenant_alpha)
            .fetch_one(&pool)
            .await?;

    let (writer, writer_username) = seed_restricted_user(&pool, "pip368-l2vpn-writer").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            writer,
            &format!("pip368 l2vpn create {writer}"),
            &["CREATE"],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            writer,
            &format!("pip368 l2vpn update {writer}"),
            "allow",
            &["UPDATE"],
            &[alpha, beta, delta],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            writer,
            &format!("pip368 l2vpn delete {writer}"),
            "allow",
            &["DELETE"],
            &[delta],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            writer,
            &format!("pip368 l2vpn reference read {writer}"),
            "allow",
            &["READ"],
            &[tenant_alpha, owner_alpha, target_alpha],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_username).await?;

    // A create whose references are all readable succeeds, and its stored echo
    // carries the resolved tenant (Tenant Read) and owner (admin-owned label
    // model, which follows the row) labels.
    let gamma_name = format!("l2w-gamma-{suffix}");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        L2VPNS,
        Some(json!({
            "name": gamma_name,
            "slug": format!("l2w-gamma-{suffix}"),
            "type": "vpls",
            "status": "active",
            "identifier": "42",
            "tenant_id": tenant_alpha.to_string(),
            "owner_id": owner_alpha.to_string(),
            "import_targets": [target_alpha.to_string()],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert_eq!(response_keys(&created), L2VPN_KEYS.to_vec());
    assert_eq!(created["tenant_name"], json!(tenant_alpha_name.as_str()));
    assert_eq!(created["owner_name"], json!(owner_alpha_name.as_str()));
    assert_eq!(
        created["import_targets"],
        json!(vec![target_alpha.to_string()])
    );
    assert_eq!(created["identifier"], json!("42"));
    let gamma = Uuid::parse_str(created["id"].as_str().ok_or("gamma id")?)?;
    let stored_gamma = stored_l2vpn(&pool, gamma).await?;
    assert_eq!(stored_gamma.tenant_id, Some(tenant_alpha));
    assert_eq!(stored_gamma.owner_id, Some(owner_alpha));
    assert_eq!(stored_gamma.import_targets, vec![target_alpha]);

    // An unreadable reference refuses the candidate create and leaves no row.
    let before = l2vpn_row_count(&pool, &format!("l2w-denied-{suffix}")).await?;
    for (field, value) in [
        ("tenant_id", tenant_beta),
        ("owner_id", owner_beta),
        ("import_targets", target_beta),
    ] {
        let mut body = json!({
            "name": format!("l2w-denied-{suffix}"),
            "slug": format!("l2w-denied-{suffix}"),
            "type": "vpls",
            "status": "active",
        });
        body[field] = if field == "import_targets" {
            json!([value.to_string()])
        } else {
            json!(value.to_string())
        };
        let (status, body) =
            request(&harness.app, &writer_cookie, "POST", L2VPNS, Some(body)).await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{field} without its own read must refuse the create: {body}"
        );
        assert_eq!(
            l2vpn_row_count(&pool, &format!("l2w-denied-{suffix}")).await?,
            before,
            "a refused create writes no candidate row"
        );
    }

    // Update is mutation-only: the writer holds no parent Read on alpha.
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{L2VPNS}/{alpha}"),
        Some(json!({"description": "written without a read"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update: {updated}");
    assert_eq!(
        stored_l2vpn(&pool, alpha).await?.description,
        "written without a read"
    );
    assert_eq!(
        updated["tenant_name"],
        json!(tenant_alpha_name.as_str()),
        "the echo renders the tenant label the caller may read: {updated}"
    );

    // An unchanged reference needs no fresh Read; the labels of the ones the
    // caller cannot read stay masked while the structural ids persist.
    let (status, echo) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{L2VPNS}/{beta}"),
        Some(json!({
            "status": "planned",
            "tenant_id": tenant_beta.to_string(),
            "owner_id": owner_beta.to_string(),
            "import_targets": [target_beta.to_string()],
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "unchanged references need no new read: {echo}"
    );
    assert_eq!(echo["tenant_id"], json!(tenant_beta.to_string()));
    assert!(echo["tenant_name"].is_null(), "unread tenant stays masked");
    assert_eq!(
        echo["owner_name"],
        json!(owner_beta_name.as_str()),
        "the admin-owned owner label follows the readable row"
    );
    assert_eq!(echo["import_targets"], json!(vec![target_beta.to_string()]));
    let stored_beta = stored_l2vpn(&pool, beta).await?;
    assert_eq!(stored_beta.status, "planned");
    assert_eq!(stored_beta.tenant_id, Some(tenant_beta));
    assert_eq!(stored_beta.owner_id, Some(owner_beta));

    // A changed reference the caller cannot read is refused before any write.
    for (field, value) in [("tenant_id", tenant_beta), ("owner_id", owner_beta)] {
        let mut body = json!({"description": "must not persist"});
        body[field] = json!(value.to_string());
        let (status, _) = request(
            &harness.app,
            &writer_cookie,
            "PATCH",
            &format!("{L2VPNS}/{delta}"),
            Some(body),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "a changed unreadable {field} is refused"
        );
        assert_eq!(
            stored_l2vpn(&pool, delta).await?.description,
            "delta description",
            "a refused update changes nothing"
        );
    }
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{L2VPNS}/{delta}"),
        Some(json!({"import_targets": [target_beta.to_string()]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a newly attached unreadable route target is refused"
    );

    // Clearing a membership and an explicit null remove nothing that was not
    // named: omission preserves, empty clears, null clears the nullable field.
    let (status, cleared) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{L2VPNS}/{delta}"),
        Some(json!({"import_targets": [], "identifier": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "clearing memberships: {cleared}");
    let stored_delta = stored_l2vpn(&pool, delta).await?;
    assert!(stored_delta.import_targets.is_empty());
    assert_eq!(stored_delta.tenant_id, Some(tenant_alpha));
    assert_eq!(stored_delta.owner_id, Some(owner_alpha));
    assert_eq!(stored_delta.description, "delta description");
    assert_eq!(stored_delta.comments, "delta comments");
    assert_eq!(stored_delta.status, "planned");
    assert_eq!(cleared["identifier"], Value::Null);
    let (status, renamed) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{L2VPNS}/{delta}"),
        Some(json!({"name": format!("l2w-delta-renamed-{suffix}")})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "renaming: {renamed}");
    assert_eq!(
        stored_l2vpn(&pool, delta).await?.tenant_id,
        Some(tenant_alpha),
        "an omitted tenant is preserved"
    );
    assert_eq!(
        renamed["name"],
        json!(format!("l2w-delta-renamed-{suffix}"))
    );

    // A row the caller may not update is refused although the same caller
    // created it: Create is not Update.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{L2VPNS}/{gamma}"),
        Some(json!({"status": "planned"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "Create on the collection is not Update on the row"
    );

    // Delete is its own decision and needs no parent Read.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{L2VPNS}/{gamma}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{L2VPNS}/{delta}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{L2VPNS}/{delta}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "the delete is committed");

    // A stored facet constraint on this coarse class cannot widen the writer:
    // the closed projection carries only `object_type`, so the tenant facet is
    // never satisfied and the raw attribute never turns into a grant.
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) \
         VALUES ($1, $2, 'allow', '[\"UPDATE\"]'::jsonb, '[\"INVENTORY\"]'::jsonb, $3, $4, $5, true)",
    )
    .bind(Uuid::now_v7())
    .bind(format!("pip368 l2vpn facet widen {writer}"))
    .bind(json!({"attributes": {
        "object_type": L2VPN_TOKEN,
        "tenant_id": tenant_alpha.to_string(),
    }}))
    .bind(json!([format!("user:{writer}")]))
    .bind(json!([format!("inventory:{gamma}")]))
    .execute(&pool)
    .await?;
    bump_policy_cache().await?;
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{L2VPNS}/{gamma}"),
        Some(json!({"status": "planned"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unsupported stored facet never widens the coarse writer"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn l2vpn_writer_custom_fields_concurrency_pat_and_delete_cascade() -> TestResult {
    let harness = isolated_app::harness("pip368_l2vpn_wc", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let secret_field = format!("pip368_wsecret_{suffix}");
    seed_custom_field(&harness.state, &secret_field, true).await?;
    let target =
        create_route_target(&harness.app, &harness.cookie, &format!("65002:1-{suffix}")).await?;
    let entity = create_l2vpn(
        &harness.app,
        &harness.cookie,
        &format!("l2w-cf-{suffix}"),
        &format!("l2w-cf-{suffix}"),
        "vpls",
        "active",
        9,
        &L2VpnRefs {
            tenant: None,
            owner: None,
            import_targets: vec![target],
            export_targets: vec![],
        },
    )
    .await?;

    let (writer, writer_username) = seed_restricted_user(&pool, "pip368-l2vpn-cfw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            writer,
            &format!("pip368 l2vpn cf update {writer}"),
            "allow",
            &["UPDATE"],
            &[entity],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_username).await?;

    let ciphertext_of = |entity: Uuid, field: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT ss.encrypted_value FROM secrets_store ss \
                 JOIN secret_usage_binding b ON b.secret_id = ss.secret_id \
                 WHERE b.consumer_type = 'inventory_custom_field' AND b.consumer_id = $1 \
                   AND b.field_key = $2",
            )
            .bind(entity)
            .bind(field)
            .fetch_optional(&pool)
            .await
        }
    };

    // A managed secret written through the writer is stored and masked in the
    // echo; the reply is read back from stored state.
    let (status, echo) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{L2VPNS}/{entity}"),
        Some(json!({"custom_fields": {secret_field.clone(): "writer-secret-1"}})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "authorized secret write: {echo}");
    assert_eq!(
        echo["custom_fields"][secret_field.as_str()],
        json!("****"),
        "the stored echo masks the managed secret: {echo}"
    );
    let first_ciphertext = ciphertext_of(entity, secret_field.clone())
        .await?
        .ok_or("the secret write must bind the value")?;
    let document: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM vpn_l2vpn WHERE id = $1")
            .bind(entity)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        document[secret_field.as_str()],
        Value::Null,
        "the row document stores no managed secret"
    );

    // An invalid custom-field payload is rejected inside the transaction after
    // the authority decision: nothing is stored and no secret is rewritten.
    let unknown_field = format!("pip368_unknown_{suffix}");
    let (status, body) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{L2VPNS}/{entity}"),
        Some(json!({"custom_fields": {unknown_field.clone(): "x", secret_field.clone(): "bad"}})),
    )
    .await?;
    assert!(
        status.is_client_error(),
        "an undeclared custom field is refused: {status} {body}"
    );
    assert_eq!(
        ciphertext_of(entity, secret_field.clone()).await?,
        Some(first_ciphertext.clone()),
        "a refused merge rewrites no secret"
    );
    let unchanged: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM vpn_l2vpn WHERE id = $1")
            .bind(entity)
            .fetch_one(&pool)
            .await?;
    assert_eq!(unchanged, document);

    // The same invalid payload from a caller without Update authority is an
    // authority refusal, never a validation error about stored state.
    let (outsider, outsider_username) = seed_restricted_user(&pool, "pip368-l2vpn-cfo").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_username).await?;
    let (status, body) = request(
        &harness.app,
        &outsider_cookie,
        "PATCH",
        &format!("{L2VPNS}/{entity}"),
        Some(json!({"custom_fields": {unknown_field.clone(): "x"}})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "custom-field validation stays behind the object decision: {body}"
    );

    // Two concurrent patches serialize on the row lock and neither loses the
    // other's column: both are applied from their own locked preimage.
    let description_body = json!({"description": "concurrent description"});
    let comments_body = json!({"comments": "concurrent comments"});
    let path = format!("{L2VPNS}/{entity}");
    let (first, second) = tokio::join!(
        request(
            &harness.app,
            &writer_cookie,
            "PATCH",
            &path,
            Some(description_body),
        ),
        request(
            &harness.app,
            &writer_cookie,
            "PATCH",
            &path,
            Some(comments_body),
        )
    );
    assert_eq!(first?.0, StatusCode::OK);
    assert_eq!(second?.0, StatusCode::OK);
    let stored = stored_l2vpn(&pool, entity).await?;
    assert_eq!(stored.description, "concurrent description");
    assert_eq!(stored.comments, "concurrent comments");

    // A personal token is revalidated on the writer connection: an update-scoped
    // token works until it is revoked, and a read-scoped one cannot write.
    let (status, token_body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 l2vpn writer token {suffix}"),
            "scopes": [{
                "action": "update",
                "resource_type": "inventory",
                "resource_pattern": format!("inventory:{entity}"),
            }],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "token create: {token_body}");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let token_id = Uuid::parse_str(bearer.split('_').nth(1).ok_or("token id")?)?;
    let scoped = json!({"description": "token scoped write"}).to_string();
    let (status, body) = common::request_with_auth(
        &harness.app,
        "PATCH",
        &format!("{L2VPNS}/{entity}"),
        Some(scoped.as_str()),
        None,
        Some(&bearer),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an update-scoped token writes its object: {body:?}"
    );
    sqlx::query(
        "UPDATE auth_user_api_token SET status = 'revoked', revoked_at = now() WHERE id = $1",
    )
    .bind(token_id)
    .execute(&pool)
    .await?;
    let payload = json!({"description": "after revoke"}).to_string();
    let (status, body) = common::request_with_auth(
        &harness.app,
        "PATCH",
        &format!("{L2VPNS}/{entity}"),
        Some(payload.as_str()),
        None,
        Some(&bearer),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "a revoked token cannot keep its write capability: {body:?}"
    );

    // Parent deletion takes the migration-0011 cascades and the canonical secret
    // lifecycle with it.
    let vlan = seed_vlan(&pool, "l2w").await?;
    let (status, termination) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        "/api/v1/inventory/l2vpn-terminations",
        Some(json!({
            "l2vpn_id": entity.to_string(),
            "assigned_object": {"object_type": "ipam.vlan", "object_id": vlan.to_string()},
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "termination create: {termination}"
    );
    let terminations_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM vpn_l2vpntermination WHERE l2vpn_id = $1")
            .bind(entity)
            .fetch_one(&pool)
            .await?;
    assert_eq!(terminations_before, 1);
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{L2VPNS}/{entity}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "parent delete");
    let terminations_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM vpn_l2vpntermination WHERE l2vpn_id = $1")
            .bind(entity)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        terminations_after, 0,
        "migration 0011 cascades the terminations"
    );
    let memberships_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM vpn_l2vpn_import_targets WHERE l2vpn_id = $1")
            .bind(entity)
            .fetch_one(&pool)
            .await?;
    assert_eq!(memberships_after, 0, "the membership rows cascade");
    let bindings_after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding \
         WHERE consumer_type = 'inventory_custom_field' AND consumer_id = $1",
    )
    .bind(entity)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        bindings_after, 0,
        "the managed secret binding retires with its consumer"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Take the `dcim` hardware-graph advisory lock in `holder` and return the
/// holder's backend pid, so a concurrent writer can be observed waiting on it.
async fn hold_hardware_graph(
    holder: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> TestResult<i32> {
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut **holder)
        .await?;
    Ok(sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut **holder)
        .await?)
}

/// Deterministic lock-wait predicate: true once a backend blocked by `holder_pid`
/// is waiting for an advisory lock. It reports the wait itself, never elapsed
/// time, so the authority change below always lands after the request has passed
/// middleware and its preflight and is parked on the owning lock.
async fn await_waiting_on(pool: &sqlx::PgPool, holder_pid: i32) -> TestResult {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                 WHERE l.locktype = 'advisory' AND NOT l.granted \
                   AND $1 = ANY(pg_blocking_pids(l.pid)))",
            )
            .bind(holder_pid)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn l2vpn_writer_echo_label_uses_current_read_authority_while_waiting() -> TestResult {
    let harness = isolated_app::harness("pip368_l2vpn_ca", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let tenant = create_tenant(&harness.app, &harness.cookie, &format!("l2ca-tn-{suffix}")).await?;
    let tenant_name: String = sqlx::query_scalar("SELECT name FROM tenancy_tenant WHERE id = $1")
        .bind(tenant)
        .fetch_one(&pool)
        .await?;
    let entity = create_l2vpn(
        &harness.app,
        &harness.cookie,
        &format!("l2ca-row-{suffix}"),
        &format!("l2ca-row-{suffix}"),
        "vpls",
        "active",
        11,
        &L2VpnRefs {
            tenant: Some(tenant),
            owner: None,
            import_targets: vec![],
            export_targets: vec![],
        },
    )
    .await?;
    sqlx::query("UPDATE vpn_l2vpn SET description = 'before the wait' WHERE id = $1")
        .bind(entity)
        .execute(&pool)
        .await?;

    let (writer, writer_username) = seed_restricted_user(&pool, "pip368-l2vpn-ca").await?;
    let tenant_policy_name = format!("pip368 l2vpn ca tenant {writer}");
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(writer, &tenant_policy_name, "allow", &["READ"], &[tenant]),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            writer,
            &format!("pip368 l2vpn ca update {writer}"),
            "allow",
            &["UPDATE"],
            &[entity],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_username).await?;

    // Ground the pre-wait state: the same caller already sees the tenant label.
    let (status, before) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{L2VPNS}/{entity}"),
        Some(json!({"status": "planned"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "pre-wait update: {before}");
    assert_eq!(before["tenant_name"], json!(tenant_name.as_str()));

    // Park a writer on the owning lock, then revoke ONLY the tenant Read. Parent
    // Update stays granted, so the mutation must succeed; its echo label must be
    // decided by the authority current at commit, not by the preflight decision.
    let mut holder = pool.begin().await?;
    let holder_pid = hold_hardware_graph(&mut holder).await?;
    let body = json!({"comments": "written while waiting"}).to_string();
    let pending = Request::builder()
        .method("PATCH")
        .uri(format!("{L2VPNS}/{entity}"))
        .header("content-type", "application/json")
        .header("cookie", writer_cookie.clone())
        .body(Body::from(body))?;
    let app = harness.app.clone();
    let waiting_writer = tokio::spawn(async move { app.oneshot(pending).await });
    await_waiting_on(&pool, holder_pid).await?;

    let policy_id: Uuid = sqlx::query_scalar("SELECT id FROM rbac_policy WHERE name = $1")
        .bind(&tenant_policy_name)
        .fetch_one(&mut *holder)
        .await?;
    let revoked = sqlx::query("UPDATE rbac_policy SET enabled = false WHERE id = $1")
        .bind(policy_id)
        .execute(&mut *holder)
        .await?
        .rows_affected();
    assert_eq!(
        revoked, 1,
        "the tenant Read is revoked while the writer waits"
    );
    bump_policy_cache().await?;
    holder.commit().await?;

    let response = match tokio::time::timeout(Duration::from_secs(20), waiting_writer).await?? {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let echo: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged Tenant needs no read right for the update: {echo}"
    );
    assert_eq!(
        echo["tenant_id"],
        json!(tenant.to_string()),
        "the structural tenant id survives"
    );
    assert!(
        echo["tenant_name"].is_null(),
        "the echo label must use the Read authority current at commit: {echo}"
    );
    let stored = stored_l2vpn(&pool, entity).await?;
    assert_eq!(stored.comments, "written while waiting");
    assert_eq!(stored.description, "before the wait");
    assert_eq!(stored.tenant_id, Some(tenant));

    // A personal token narrowed while it waits: the active token keeps Read but
    // loses Update, so the canonical decision refuses the write and nothing is
    // stored even though the middleware preflight accepted the request.
    let (status, token_body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 l2vpn ca token {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{entity}")},
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{entity}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "token create: {token_body}");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let token_id = Uuid::parse_str(bearer.split('_').nth(1).ok_or("token id")?)?;
    let document_before: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM vpn_l2vpn WHERE id = $1")
            .bind(entity)
            .fetch_one(&pool)
            .await?;

    let mut holder = pool.begin().await?;
    let holder_pid = hold_hardware_graph(&mut holder).await?;
    let body = json!({"comments": "must not persist"}).to_string();
    let pending = Request::builder()
        .method("PATCH")
        .uri(format!("{L2VPNS}/{entity}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::from(body))?;
    let app: Router = harness.app.clone();
    let waiting_token = tokio::spawn(async move { app.oneshot(pending).await });
    await_waiting_on(&pool, holder_pid).await?;
    // Scope actions are stored in the canonical SCREAMING_SNAKE_CASE wire form.
    let narrowed = sqlx::query(
        "DELETE FROM auth_user_api_token_scope WHERE token_id = $1 AND action = 'UPDATE'",
    )
    .bind(token_id)
    .execute(&mut *holder)
    .await?
    .rows_affected();
    assert_eq!(
        narrowed, 1,
        "the update scope is removed while the token waits"
    );
    holder.commit().await?;

    let response = match tokio::time::timeout(Duration::from_secs(20), waiting_token).await?? {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let denial: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an active token that lost Update is denied by the adapter: {denial}"
    );
    assert_eq!(
        denial["code"],
        json!("TOKEN_SCOPE_DENIED"),
        "the canonical scope denial, not a token lifecycle error: {denial}"
    );
    let stored = stored_l2vpn(&pool, entity).await?;
    assert_eq!(stored.comments, "written while waiting");
    let document_after: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM vpn_l2vpn WHERE id = $1")
            .bind(entity)
            .fetch_one(&pool)
            .await?;
    assert_eq!(document_after, document_before);

    isolated_app::shutdown(harness).await?;
    Ok(())
}
