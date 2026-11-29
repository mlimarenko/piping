//! PIP-368: IP-range reads are filtered by the caller's typed Inventory row
//! predicate, the hydrated VRF/tenant labels follow their own classes' read
//! scopes, and every IP-range mutation is decided by the canonical authorizer
//! inside the repository's write transaction — no coarse Inventory preflight
//! stands in for a per-object decision.
//!
//! The route mount is `/api/v1/inventory/ip_ranges`. `ipam.iprange` scoping is
//! derived coarse in the current policy matrix (the registry declares no
//! attribute keys and there is no explicit policy row), so the typed fixtures
//! below are seeded directly and labelled: that shape is not publicly authorable
//! and the matrix is unchanged.
//!
//! `start_address`/`end_address` are stored `inet` values returned as stored
//! text, and `size` is the arithmetic address capacity PostgreSQL recomputes on
//! every write — not a hidden child count. `mark_utilized`/`mark_populated` are
//! row flags with no IP-address side effect. The owner, tag catalogue value,
//! custom-field document, comments and import watermark belong to other owners
//! and are asserted unchanged.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use chrono::SubsecRound;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const IP_RANGES: &str = "/api/v1/inventory/ip_ranges";
const IP_RANGE_TOKEN: &str = "ipam.iprange";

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

/// The public resource-level Inventory grant: no typed constraint.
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

async fn publish_policy(app: &Router, admin: &str, body: Value) -> TestResult<()> {
    let status = create_policy(app, admin, &body).await?;
    if !status.is_success() {
        return Err(format!("policy create answered {status}").into());
    }
    Ok(())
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

/// A typed policy seeded directly. IP-range scoping is derived coarse, so the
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

async fn seed_vrf(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-vrf-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO ipam_vrf (id, custom_field_data, name, enforce_unique, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, false, '', '')",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok((id, name))
}

async fn seed_tenant(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-tenant-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO tenancy_tenant \
         (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '')",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok((id, name))
}

async fn seed_role(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-role-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO ipam_role \
         (id, custom_field_data, name, slug, weight, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, 1000, '', '')",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok((id, name))
}

/// Seed one range directly; `size` is the same arithmetic capacity the
/// repository computes, so the fixture matches a stored row.
async fn seed_range(
    pool: &sqlx::PgPool,
    prefix: &str,
    start: &str,
    end: &str,
    status: &str,
    vrf: Option<Uuid>,
    tenant: Option<Uuid>,
    role: Option<Uuid>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let description = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO ipam_iprange \
         (id, custom_field_data, start_address, end_address, size, status, description, comments, \
          vrf_id, tenant_id, role_id, mark_utilized, mark_populated) \
         VALUES ($1, '{}'::jsonb, $2::inet, $3::inet, (($3::inet - $2::inet) + 1), $4, $5, '', \
                 $6, $7, $8, false, false)",
    )
    .bind(id)
    .bind(start)
    .bind(end)
    .bind(status)
    .bind(&description)
    .bind(vrf)
    .bind(tenant)
    .bind(role)
    .execute(pool)
    .await?;
    Ok(id)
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

fn item<'a>(body: &'a Value, id: Uuid) -> Option<&'a Value> {
    body["items"]
        .as_array()?
        .iter()
        .find(|item| item["id"] == json!(id.to_string()))
}

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or_default()
}

async fn range_count_starting(pool: &sqlx::PgPool, start: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM ipam_iprange WHERE start_address = $1::inet")
            .bind(start)
            .fetch_one(pool)
            .await?,
    )
}

/// A page, its total, an empty offset page, search and the detail read describe
/// the same visible candidate set: the coarse resource grant decides the
/// request, an object-scoped deny hides one row, a labelled class-level deny
/// fixture empties the class, and no grant at all is refused instead of answered
/// with an empty collection. The VRF and tenant labels follow their own classes.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ip_range_read_scope_labels_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_iprange", 8).await?;
    let pool = harness.state.db_pool.clone();

    let (vrf, vrf_name) = seed_vrf(&pool, "pip368-iprange-alpha").await?;
    let (tenant, tenant_name) = seed_tenant(&pool, "pip368-iprange-alpha").await?;
    let (role, _) = seed_role(&pool, "pip368-iprange-alpha").await?;
    let alpha = seed_range(
        &pool,
        "pip368-iprange-alpha",
        "10.10.0.0",
        "10.10.0.3",
        "reserved",
        Some(vrf),
        Some(tenant),
        Some(role),
    )
    .await?;
    let beta = seed_range(
        &pool,
        "pip368-iprange-beta",
        "10.20.0.0",
        "10.20.0.0",
        "active",
        None,
        None,
        None,
    )
    .await?;
    let denied = seed_range(
        &pool,
        "pip368-iprange-denied",
        "10.30.0.0",
        "10.30.0.1",
        "active",
        None,
        None,
        None,
    )
    .await?;
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_iprange")
        .fetch_one(&pool)
        .await?;

    // The public writer refuses a typed `ipam.iprange` policy: the class is
    // derived coarse, so the typed class fixture below is seeded directly.
    let (user, username) = seed_restricted_user(&pool, "pip368-iprange-read").await?;
    let refused = create_policy(
        &harness.app,
        &harness.cookie,
        &json!({
            "name": format!("pip368 iprange typed authoring {user}"),
            "effect": "deny",
            "actions": ["READ"],
            "resource_types": ["inventory"],
            "constraints": {"attributes": {"object_type": IP_RANGE_TOKEN}},
            "subjects": [format!("user:{user}")],
            "resources": [],
            "enabled": true
        }),
    )
    .await?;
    assert!(
        !refused.is_success(),
        "an object_type-discriminated ipam.iprange policy is not publicly authorable: {refused}"
    );
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(user, &format!("pip368 iprange read {user}"), &["READ"]),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 iprange row deny {user}"),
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
        &format!("{IP_RANGES}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored range except the denied row is visible"
    );
    assert!(!item_ids(&page).contains(&denied.to_string()));
    assert!(item_ids(&page).contains(&beta.to_string()));

    let alpha_item = item(&page, alpha).expect("the authorized row is in the page");
    assert_eq!(alpha_item["id"], json!(alpha.to_string()));
    assert_eq!(
        alpha_item["size"],
        json!(4),
        "size is the arithmetic address capacity"
    );
    assert_eq!(alpha_item["status"], json!("reserved"));
    assert_eq!(
        alpha_item["vrf_id"],
        json!(vrf.to_string()),
        "the structural FK id is retained"
    );
    assert_eq!(
        alpha_item["vrf_name"],
        json!(vrf_name.as_str()),
        "a readable VRF renders its name"
    );
    assert_eq!(alpha_item["tenant_id"], json!(tenant.to_string()));
    assert_eq!(alpha_item["tenant_name"], json!(tenant_name.as_str()));
    assert_eq!(alpha_item["role_id"], json!(role.to_string()));
    assert_eq!(alpha_item["mark_utilized"], json!(false));
    assert_eq!(alpha_item["mark_populated"], json!(false));
    assert_eq!(alpha_item["owner_id"], Value::Null);
    assert_eq!(alpha_item["tags"], json!([]));
    assert_eq!(alpha_item["external_id"], Value::Null);
    for absent in ["custom_fields", "labels", "count", "role_name"] {
        assert!(
            alpha_item.get(absent).is_none(),
            "the response carries no {absent}: {alpha_item}"
        );
    }
    let stored_text: (String, String) = sqlx::query_as(
        "SELECT start_address::text, end_address::text FROM ipam_iprange WHERE id = $1",
    )
    .bind(alpha)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        alpha_item["start_address"],
        json!(stored_text.0),
        "the inet value round-trips as stored text"
    );
    assert_eq!(alpha_item["end_address"], json!(stored_text.1));

    // The default page order is the stored network order, compared against the
    // database's own ordering over the same visible set.
    let expected_order: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM ipam_iprange WHERE id <> $1 ORDER BY start_address ASC LIMIT 100",
    )
    .bind(denied)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        item_ids(&page),
        expected_order,
        "the default order is the stored inet order"
    );

    let searched = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{IP_RANGES}?search={tenant_name}"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        item_ids(&searched),
        vec![alpha.to_string()],
        "search filters through the same candidate set: {searched}"
    );
    assert_eq!(total(&searched), 1);

    let empty_page = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{IP_RANGES}?limit=100&offset=500"),
        None,
    )
    .await?
    .1;
    assert!(
        item_ids(&empty_page).is_empty(),
        "an offset past the page is empty"
    );
    assert_eq!(
        total(&empty_page),
        expected_visible,
        "the empty page reports the filtered total, not the stored row count"
    );
    assert_ne!(total(&empty_page), db_total as u64);

    let (status, detail) = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{IP_RANGES}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["id"], json!(alpha.to_string()));
    assert_eq!(detail["size"], json!(4));
    let (status, _) = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{IP_RANGES}/{denied}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a hidden row reads as missing on detail"
    );

    // A caller that may read the range but not its VRF/tenant keeps the row and
    // the structural ids while both labels are withheld.
    let (masked_user, masked_username) =
        seed_restricted_user(&pool, "pip368-iprange-masked").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            masked_user,
            &format!("pip368 iprange masked read {masked_user}"),
            &["READ"],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            masked_user,
            &format!("pip368 iprange vrf deny {masked_user}"),
            "deny",
            "READ",
            vrf,
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            masked_user,
            &format!("pip368 iprange tenant deny {masked_user}"),
            "deny",
            "READ",
            tenant,
        ),
    )
    .await?;
    let masked_cookie = login(&harness.app, &masked_username).await?;
    let masked_page = request(
        &harness.app,
        &masked_cookie,
        "GET",
        &format!("{IP_RANGES}?limit=100"),
        None,
    )
    .await?
    .1;
    let masked_alpha = item(&masked_page, alpha).expect("the range row itself stays visible");
    assert_eq!(masked_alpha["vrf_id"], json!(vrf.to_string()));
    assert_eq!(masked_alpha["tenant_id"], json!(tenant.to_string()));
    assert_eq!(
        masked_alpha["vrf_name"],
        Value::Null,
        "an unreadable VRF renders no name"
    );
    assert_eq!(
        masked_alpha["tenant_name"],
        Value::Null,
        "an unreadable tenant renders no name"
    );
    let hidden_search = request(
        &harness.app,
        &masked_cookie,
        "GET",
        &format!("{IP_RANGES}?search={vrf_name}"),
        None,
    )
    .await?
    .1;
    assert!(
        !item_ids(&hidden_search).contains(&alpha.to_string()),
        "a hidden VRF name is not searchable: {hidden_search}"
    );
    let sorted = request(
        &harness.app,
        &masked_cookie,
        "GET",
        &format!("{IP_RANGES}?limit=100&sort=vrfName&order=asc"),
        None,
    )
    .await?;
    assert_eq!(
        sorted.0,
        StatusCode::OK,
        "ordering by a withheld label stays safe: {}",
        sorted.1
    );

    // The labelled class-level deny fixture hides every row of the class without
    // turning the collection into a 403.
    let (class_user, class_username) = seed_restricted_user(&pool, "pip368-iprange-class").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            class_user,
            &format!("pip368 iprange class read {class_user}"),
            &["READ"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        class_user,
        &format!("pip368 iprange class deny {class_user}"),
        "deny",
        "READ",
        IP_RANGE_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = request(
        &harness.app,
        &class_cookie,
        "GET",
        &format!("{IP_RANGES}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&class_page), 0);
    assert!(item_ids(&class_page).is_empty());
    let (status, _) = request(
        &harness.app,
        &class_cookie,
        "GET",
        &format!("{IP_RANGES}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // No Inventory read grant at all is refused, never an empty collection.
    let (_no_grant_user, no_grant_username) =
        seed_restricted_user(&pool, "pip368-iprange-nogrant").await?;
    let no_grant_cookie = login(&harness.app, &no_grant_username).await?;
    let (status, _) = request(&harness.app, &no_grant_cookie, "GET", IP_RANGES, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = request(
        &harness.app,
        &no_grant_cookie,
        "GET",
        &format!("{IP_RANGES}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is decided on the candidate identity; the labelled typed Create and
/// the public coarse Create both work, a newly attached VRF/tenant/role needs
/// its own Read right (an unchanged or absent one does not), a refused or
/// missing reference persists nothing, and the response is the stored row.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ip_range_typed_and_coarse_create_with_references() -> TestResult {
    let harness = isolated_app::harness("pip368_iprange", 8).await?;
    let pool = harness.state.db_pool.clone();

    let (vrf, _) = seed_vrf(&pool, "pip368-iprange-create").await?;
    let (tenant, _) = seed_tenant(&pool, "pip368-iprange-create").await?;
    let (role, _) = seed_role(&pool, "pip368-iprange-create").await?;

    // The labelled typed Create works for a candidate that names no reference.
    let (typed_user, typed_username) = seed_restricted_user(&pool, "pip368-iprange-wtyped").await?;
    typed_policy(
        &pool,
        typed_user,
        &format!("pip368 iprange create typed {typed_user}"),
        "allow",
        "CREATE",
        IP_RANGE_TOKEN,
    )
    .await?;
    let typed_cookie = login(&harness.app, &typed_username).await?;
    let typed_start = "10.40.0.0";
    let (status, typed_body) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        IP_RANGES,
        Some(json!({
            "start_address": typed_start,
            "end_address": "10.40.0.2",
            "mark_utilized": true,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "typed create: {typed_body}");
    assert_eq!(typed_body["size"], json!(3));
    assert_eq!(
        typed_body["status"],
        json!("active"),
        "an omitted status keeps the stored default"
    );
    assert_eq!(
        typed_body["description"],
        json!(""),
        "the response is the stored row: the NOT NULL description keeps its empty default"
    );
    assert_eq!(typed_body["mark_utilized"], json!(true));
    assert_eq!(typed_body["owner_id"], Value::Null);
    assert_eq!(typed_body["tags"], json!([]));
    assert_eq!(typed_body["external_id"], Value::Null);
    let typed_id = Uuid::parse_str(typed_body["id"].as_str().ok_or("created id")?)?;
    let stored: (String, String, i32, String) = sqlx::query_as(
        "SELECT start_address::text, end_address::text, size, description \
         FROM ipam_iprange WHERE id = $1",
    )
    .bind(typed_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(typed_body["start_address"], json!(stored.0));
    assert_eq!(typed_body["end_address"], json!(stored.1));
    assert_eq!(stored.2, 3);
    assert_eq!(typed_body["description"], json!(stored.3));

    // The public coarse Create plus independent exact Read grants on each
    // reference is sufficient: no broad Inventory Read is granted.
    let (ref_user, ref_username) = seed_restricted_user(&pool, "pip368-iprange-wrefs").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            ref_user,
            &format!("pip368 iprange create refs {ref_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    for (index, reference) in [vrf, tenant, role].into_iter().enumerate() {
        publish_policy(
            &harness.app,
            &harness.cookie,
            inventory_scoped(
                ref_user,
                &format!("pip368 iprange create ref read {ref_user} {index}"),
                "allow",
                "READ",
                reference,
            ),
        )
        .await?;
    }
    let ref_cookie = login(&harness.app, &ref_username).await?;
    let ref_start = "10.41.0.1";
    let (status, ref_body) = request(
        &harness.app,
        &ref_cookie,
        "POST",
        IP_RANGES,
        Some(json!({
            "start_address": ref_start,
            "end_address": ref_start,
            "vrf_id": vrf,
            "tenant_id": tenant,
            "role_id": role,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "reference create: {ref_body}");
    assert_eq!(ref_body["size"], json!(1));
    assert_eq!(ref_body["vrf_id"], json!(vrf.to_string()));
    assert_eq!(ref_body["tenant_id"], json!(tenant.to_string()));
    assert_eq!(ref_body["role_id"], json!(role.to_string()));

    // The same coarse Create with an object-scoped deny on the VRF refuses the
    // new attachment and persists nothing.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-iprange-wrefdeny").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            &format!("pip368 iprange create refdeny {denied_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            denied_user,
            &format!("pip368 iprange create vrf deny {denied_user}"),
            "deny",
            "READ",
            vrf,
        ),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let denied_start = "10.42.0.1";
    let (status, body) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        IP_RANGES,
        Some(json!({
            "start_address": denied_start,
            "end_address": denied_start,
            "vrf_id": vrf,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "unreadable reference: {body}"
    );
    assert_eq!(range_count_starting(&pool, &denied_start).await?, 0);

    // A reference id with no row is a refused request, not a silent NULL.
    let missing_start = "10.43.0.1";
    let (status, body) = request(
        &harness.app,
        &ref_cookie,
        "POST",
        IP_RANGES,
        Some(json!({
            "start_address": missing_start,
            "end_address": missing_start,
            "vrf_id": Uuid::now_v7(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a missing VRF is a validation error: {body}"
    );
    assert_eq!(range_count_starting(&pool, &missing_start).await?, 0);

    // A typed Create deny refuses even with the coarse Create allow, and a
    // caller with no Create grant persists nothing.
    let (typed_denied_user, typed_denied_username) =
        seed_restricted_user(&pool, "pip368-iprange-wtypeddeny").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            typed_denied_user,
            &format!("pip368 iprange typed deny broad {typed_denied_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        typed_denied_user,
        &format!("pip368 iprange typed deny {typed_denied_user}"),
        "deny",
        "CREATE",
        IP_RANGE_TOKEN,
    )
    .await?;
    let typed_denied_cookie = login(&harness.app, &typed_denied_username).await?;
    let typed_denied_start = "10.44.0.1";
    let (status, _) = request(
        &harness.app,
        &typed_denied_cookie,
        "POST",
        IP_RANGES,
        Some(json!({
            "start_address": typed_denied_start,
            "end_address": typed_denied_start,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed create deny status");
    assert_eq!(range_count_starting(&pool, &typed_denied_start).await?, 0);

    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-iprange-wnocreate").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            reader_user,
            &format!("pip368 iprange no-create read {reader_user}"),
            &["READ"],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let unprivileged_start = "10.45.0.1";
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        IP_RANGES,
        Some(json!({
            "start_address": unprivileged_start,
            "end_address": unprivileged_start,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no-create status");
    assert_eq!(range_count_starting(&pool, &unprivileged_start).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the object alone: mutation-only authority
/// suffices, a retained reference needs no new Read right while a changed one
/// does, `size` is recomputed from the effective stored boundaries, the `inet`
/// mask round-trips, and the owner/tag/custom-field/comment/import columns keep
/// their own values. Marking a range utilized or populated writes no IP address.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ip_range_update_delete_authority_and_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_iprange", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (vrf, _) = seed_vrf(&pool, "pip368-iprange-mut").await?;
    let (tenant, _) = seed_tenant(&pool, "pip368-iprange-mut").await?;
    let (role, _) = seed_role(&pool, "pip368-iprange-mut").await?;
    let range = seed_range(
        &pool,
        "pip368-iprange-mut",
        "10.50.0.0",
        "10.50.0.3",
        "active",
        Some(vrf),
        Some(tenant),
        Some(role),
    )
    .await?;
    let owner = seed_owner(&pool, "pip368-iprange-mut").await?;
    let tag = seed_tag(&pool, "pip368-iprange-mut").await?;
    let synced_at = chrono::Utc::now().trunc_subsecs(6);
    sqlx::query(
        "UPDATE ipam_iprange SET owner_id = $2, tags = ARRAY[$3]::text[], \
         external_id = 7311, custom_field_data = '{\"range_note\":\"kept\"}'::jsonb, \
         comments = 'owned elsewhere', piping_synced_at = $4 WHERE id = $1",
    )
    .bind(range)
    .bind(owner)
    .bind(tag.to_string())
    .bind(synced_at)
    .execute(&pool)
    .await?;
    let address_count: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_ipaddress")
        .fetch_one(&pool)
        .await?;

    // Mutation-only authority: coarse UPDATE/DELETE allows, no READ grant.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-iprange-mutallow").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            allowed_user,
            &format!("pip368 iprange mutate {allowed_user}"),
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;

    // A payload that keeps the stored references needs no new reference Read.
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{IP_RANGES}/{range}"),
        Some(json!({
            "description": "first description",
            "mark_utilized": true,
            "mark_populated": true,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update: {body}");
    assert_eq!(body["description"], json!("first description"));
    assert_eq!(body["mark_utilized"], json!(true));
    assert_eq!(body["mark_populated"], json!(true));
    assert_eq!(body["vrf_id"], json!(vrf.to_string()));
    assert_eq!(
        body["size"],
        json!(4),
        "an unchanged range keeps its capacity"
    );
    let flags: (bool, bool) =
        sqlx::query_as("SELECT mark_utilized, mark_populated FROM ipam_iprange WHERE id = $1")
            .bind(range)
            .fetch_one(&pool)
            .await?;
    assert_eq!(flags, (true, true), "the flags are stored row values");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM ipam_ipaddress")
            .fetch_one(&pool)
            .await?,
        address_count,
        "marking a range utilized or populated writes no IP address"
    );

    let preserved: (
        Option<Uuid>,
        Vec<String>,
        Value,
        Option<i64>,
        String,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT owner_id, tags, custom_field_data, external_id, comments, piping_synced_at \
         FROM ipam_iprange WHERE id = $1",
    )
    .bind(range)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        preserved.0,
        Some(owner),
        "the owner of its own domain survives"
    );
    assert_eq!(preserved.1, vec![tag.to_string()], "the tag survives");
    assert_eq!(
        preserved.2,
        json!({"range_note": "kept"}),
        "a payload without custom fields must not rewrite the stored column"
    );
    assert_eq!(preserved.3, Some(7311), "import metadata survives");
    assert_eq!(preserved.4, "owned elsewhere", "comments survive");
    assert_eq!(preserved.5, Some(synced_at), "the watermark survives");

    // An absent or `null` association keeps the stored value: the payload has no
    // documented clear.
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{IP_RANGES}/{range}"),
        Some(json!({
            "description": null,
            "tenant_id": null,
            "role_id": null,
            "vrf_id": null,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "null-as-omission update: {body}");
    assert_eq!(
        body["description"],
        json!("first description"),
        "an absent or null description keeps the stored value"
    );
    assert_eq!(body["vrf_id"], json!(vrf.to_string()));
    assert_eq!(body["tenant_id"], json!(tenant.to_string()));
    assert_eq!(body["role_id"], json!(role.to_string()));

    // The effective boundaries come from the locked stored row, and PostgreSQL
    // recomputes the capacity from them.
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{IP_RANGES}/{range}"),
        Some(json!({"end_address": "10.50.0.7"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "boundary update: {body}");
    assert_eq!(
        body["size"],
        json!(8),
        "size is recomputed from the effective inet arithmetic"
    );

    // IPv6 boundaries round-trip as stored text and use the same arithmetic.
    let v6 = seed_range(
        &pool,
        "pip368-iprange-v6",
        "2001:db8::",
        "2001:db8::f",
        "active",
        None,
        None,
        None,
    )
    .await?;
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{IP_RANGES}/{v6}"),
        Some(json!({"status": "reserved"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "IPv6 update: {body}");
    assert_eq!(body["size"], json!(16), "IPv6 capacity is arithmetic");
    let v6_text: (String, String) = sqlx::query_as(
        "SELECT start_address::text, end_address::text FROM ipam_iprange WHERE id = $1",
    )
    .bind(v6)
    .fetch_one(&pool)
    .await?;
    assert_eq!(body["start_address"], json!(v6_text.0));
    assert_eq!(body["end_address"], json!(v6_text.1));

    // A stored inet mask is preserved by a payload that does not name it.
    let masked = seed_range(
        &pool,
        "pip368-iprange-mask",
        "10.60.0.5/24",
        "10.60.0.9/24",
        "active",
        None,
        None,
        None,
    )
    .await?;
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{IP_RANGES}/{masked}"),
        Some(json!({"description": "mask kept"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "masked update: {body}");
    assert_eq!(
        body["start_address"],
        json!("10.60.0.5/24"),
        "the stored mask round-trips"
    );
    assert_eq!(body["end_address"], json!("10.60.0.9/24"));

    // A changed VRF, tenant or role is a new reference and needs its own Read
    // right; without it the row keeps its stored associations.
    let (swap_user, swap_username) = seed_restricted_user(&pool, "pip368-iprange-mutref").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            swap_user,
            &format!("pip368 iprange mutate refs {swap_user}"),
            &["UPDATE"],
        ),
    )
    .await?;
    let swap_cookie = login(&harness.app, &swap_username).await?;
    let (new_vrf, _) = seed_vrf(&pool, "pip368-iprange-swap").await?;
    let (new_tenant, _) = seed_tenant(&pool, "pip368-iprange-swap").await?;
    let (new_role, _) = seed_role(&pool, "pip368-iprange-swap").await?;
    for (field, reference) in [
        ("vrf_id", new_vrf),
        ("tenant_id", new_tenant),
        ("role_id", new_role),
    ] {
        let (status, body) = request(
            &harness.app,
            &swap_cookie,
            "PUT",
            &format!("{IP_RANGES}/{range}"),
            Some(json!({ field: reference })),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "an unreadable changed {field} is refused: {body}"
        );
    }
    let kept: (Option<Uuid>, Option<Uuid>, Option<Uuid>) =
        sqlx::query_as("SELECT vrf_id, tenant_id, role_id FROM ipam_iprange WHERE id = $1")
            .bind(range)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        kept,
        (Some(vrf), Some(tenant), Some(role)),
        "a refused reference change leaves the stored associations"
    );

    // An object-scoped and a typed UPDATE deny still refuse the change.
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            allowed_user,
            &format!("pip368 iprange object update deny {allowed_user}"),
            "deny",
            "UPDATE",
            range,
        ),
    )
    .await?;
    let (status, _) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{IP_RANGES}/{range}"),
        Some(json!({"description": "denied rewrite"})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "object update deny status");
    let description: String =
        sqlx::query_scalar("SELECT description FROM ipam_iprange WHERE id = $1")
            .bind(range)
            .fetch_one(&pool)
            .await?;
    assert_eq!(description, "first description");

    // Delete authority is decided on the requested identity: an authorized
    // caller deletes an existing row and keeps the existing zero-row 204 for an
    // absent one; a caller with no Delete grant is refused before the lookup.
    let (deleter_user, deleter_username) =
        seed_restricted_user(&pool, "pip368-iprange-del").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            deleter_user,
            &format!("pip368 iprange delete {deleter_user}"),
            &["DELETE"],
        ),
    )
    .await?;
    let deleter_cookie = login(&harness.app, &deleter_username).await?;
    let (status, _) = request(
        &harness.app,
        &deleter_cookie,
        "DELETE",
        &format!("{IP_RANGES}/{masked}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_iprange WHERE id = $1")
        .bind(masked)
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 0);

    let missing = Uuid::now_v7();
    let (status, _) = request(
        &harness.app,
        &deleter_cookie,
        "DELETE",
        &format!("{IP_RANGES}/{missing}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized missing id");
    let (status, _) = request(
        &harness.app,
        &swap_cookie,
        "DELETE",
        &format!("{IP_RANGES}/{missing}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "no Delete authority is refused before the row lookup"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Bulk create keeps the original atomic-authorization/per-item contract: every
/// item and every supplied reference is decided before the first insert, a real
/// table check violation stays a per-item error beside its surviving sibling,
/// the created rows carry their stored `size`, and a refused batch persists
/// nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ip_range_bulk_authority_and_savepoints() -> TestResult {
    let harness = isolated_app::harness("pip368_iprange", 8).await?;
    let pool = harness.state.db_pool.clone();

    let (user, username) = seed_restricted_user(&pool, "pip368-iprange-bulk").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            user,
            &format!("pip368 iprange bulk create {user}"),
            &["CREATE"],
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let single = "10.70.0.1";
    let pair_start = "10.71.0.1";
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{IP_RANGES}/bulk"),
        Some(json!({"items": [
            {"start_address": single, "end_address": single},
            {"start_address": pair_start, "end_address": pair_start, "status": "reserved"}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk create status: {body}");
    let created = body["created"].as_array().ok_or("created missing")?;
    assert_eq!(created.len(), 2, "{body}");
    assert_eq!(body["errors"].as_array().map(Vec::len), Some(0), "{body}");
    assert_eq!(
        created[0]["size"],
        json!(1),
        "the created row carries its stored capacity, not a placeholder"
    );
    assert_eq!(created[1]["status"], json!("reserved"));
    assert_eq!(created[0]["owner_id"], Value::Null);
    assert_eq!(created[0]["description"], json!(""));

    // The request boundary rejects a blank boundary before any item is inserted.
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{IP_RANGES}/bulk"),
        Some(json!({"items": [{"start_address": "   ", "end_address": "10.72.0.1"}]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a blank boundary is a request error, not a per-item partial result: {body}"
    );

    // `ipam_iprange_size_check` is the table's own rule: an inverted range is a
    // real SQL failure for its item, not a duplicate and not a new domain rule.
    let inverted_start = "10.73.0.9";
    let survivor = "10.74.0.1";
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{IP_RANGES}/bulk"),
        Some(json!({"items": [
            {"start_address": inverted_start, "end_address": "10.73.0.1"},
            {"start_address": survivor, "end_address": survivor}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk check-conflict status: {body}");
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(1),
        "only the valid sibling is created: {body}"
    );
    assert_eq!(
        body["errors"].as_array().map(Vec::len),
        Some(1),
        "the inverted range reports its own error: {body}"
    );
    assert!(
        body["errors"][0]
            .as_str()
            .is_some_and(|error| error.contains("ip_range")),
        "the per-item error names the failed insert, not a duplicate: {body}"
    );
    assert_eq!(range_count_starting(&pool, &survivor).await?, 1);
    let inverted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_iprange WHERE start_address = $1::inet")
            .bind(inverted_start)
            .fetch_one(&pool)
            .await?;
    assert_eq!(inverted, 0, "the invalid item left no row");

    // A missing reference is a request error decided before any insert.
    let missing_start = "10.75.0.1";
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{IP_RANGES}/bulk"),
        Some(json!({"items": [
            {"start_address": missing_start, "end_address": missing_start},
            {"start_address": "10.76.0.1", "end_address": "10.76.0.1",
             "vrf_id": Uuid::now_v7()}
        ]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a missing reference is a request error: {body}"
    );
    assert_eq!(range_count_starting(&pool, &missing_start).await?, 0);

    // A batch whose item attaches a VRF the caller may not read is refused as a
    // request and persists neither item, including its sibling.
    let (vrf, _) = seed_vrf(&pool, "pip368-iprange-bulkref").await?;
    let (ref_user, ref_username) = seed_restricted_user(&pool, "pip368-iprange-bulkref").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            ref_user,
            &format!("pip368 iprange bulk ref create {ref_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            ref_user,
            &format!("pip368 iprange bulk vrf deny {ref_user}"),
            "deny",
            "READ",
            vrf,
        ),
    )
    .await?;
    let ref_cookie = login(&harness.app, &ref_username).await?;
    let refused_a = "10.77.0.1";
    let refused_b = "10.78.0.1";
    let (status, body) = request(
        &harness.app,
        &ref_cookie,
        "POST",
        &format!("{IP_RANGES}/bulk"),
        Some(json!({"items": [
            {"start_address": refused_a, "end_address": refused_a},
            {"start_address": refused_b, "end_address": refused_b, "vrf_id": vrf}
        ]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a denied batch is refused as a request: {body}"
    );
    assert_eq!(range_count_starting(&pool, &refused_a).await?, 0);
    assert_eq!(range_count_starting(&pool, &refused_b).await?, 0);

    // A batch with no Create authority is refused and persists nothing.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-iprange-bulknone").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            reader_user,
            &format!("pip368 iprange bulk read only {reader_user}"),
            &["READ"],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let no_auth_start = "10.79.0.1";
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        &format!("{IP_RANGES}/bulk"),
        Some(json!({"items": [
            {"start_address": no_auth_start, "end_address": no_auth_start}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Create authority");
    assert_eq!(range_count_starting(&pool, &no_auth_start).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}
