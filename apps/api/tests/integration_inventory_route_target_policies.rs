//! PIP-368: route-target reads are filtered by the caller's typed Inventory row
//! predicate, the hydrated tenant name is gated by the tenant class's own read
//! scope, and create/update/delete/bulk are decided on the candidate row or the
//! locked persisted row by the canonical authorizer inside the write transaction
//! — no coarse Inventory preflight and no standalone READ on a mutation path.
//!
//! The route mount is `/api/v1/inventory/route_targets`. Route-target scoping is
//! derived coarse in the current policy matrix (`ipam.routetarget` declares no
//! attribute keys and has no explicit policy row), so the typed fixtures below
//! are seeded directly and labelled: that shape is not publicly authorable and
//! the matrix is unchanged.
//!
//! `ipam_routetarget` carries `owner_id`, `tags`, `external_id`,
//! `piping_synced_at`, `comments` and `custom_field_data` outside the REST
//! payload. The payload can edit name/description/tenant only, so the other
//! columns belong to other owners and must survive every payload write.
//!
//! Four `NO ACTION` junction tables reference this row (VRF import/export and
//! L2VPN import/export route targets). They are consumer links of those writers,
//! so a delete reports a private conflict instead of clearing or cascading.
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

const ROUTE_TARGETS: &str = "/api/v1/inventory/route_targets";
const VRFS: &str = "/api/v1/inventory/vrfs";
const ROUTE_TARGET_TOKEN: &str = "ipam.routetarget";

/// The route-target name column is `varchar(21)`, so a fixture name composes a
/// short label with the 12-character unique suffix and stays inside the column.
fn target_name(label: &str) -> String {
    let name = format!("rt{label}{}", unique_suffix());
    assert!(
        name.len() <= 21,
        "fixture name {name} does not fit varchar(21)"
    );
    name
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

/// One resource-specific allowance for exactly one inventory row. A writer that
/// attaches a reference needs `Read` on that referenced row, and this grant
/// covers only it — never the class (`inventory:*`) and never the collection.
fn inventory_row_allow(user: Uuid, name: &str, action: &str, resource: Uuid) -> Value {
    json!({
        "name": name,
        "effect": "allow",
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

/// A typed policy seeded directly. Route-target scoping is derived coarse, so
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

async fn seed_tenant(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO tenancy_tenant \
         (id, custom_field_data, name, slug, description, comments, tags) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '', '{}')",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok((id, name))
}

async fn seed_tag(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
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
    Ok((id, name))
}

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

/// Seed one `ipam_routetarget` row directly, optionally attached to a tenant,
/// and return its identity with the name the unique column holds.
async fn seed_target(
    pool: &sqlx::PgPool,
    label: &str,
    tenant: Option<Uuid>,
) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = target_name(label);
    sqlx::query(
        "INSERT INTO ipam_routetarget \
         (id, custom_field_data, name, description, tenant_id, comments, tags) \
         VALUES ($1, '{}'::jsonb, $2, '', $3, '', '{}')",
    )
    .bind(id)
    .bind(&name)
    .bind(tenant)
    .execute(pool)
    .await?;
    Ok((id, name))
}

/// Write the columns that belong to other owners: the owner relationship, the
/// tag catalogue value, the custom-field document, the comments and the
/// import-metadata watermark. No REST payload may change them.
async fn seed_metadata(pool: &sqlx::PgPool, id: Uuid, owner: Uuid, tag_id: &str) -> TestResult<()> {
    sqlx::query(
        "UPDATE ipam_routetarget SET owner_id = $2, tags = ARRAY[$3]::text[], \
         custom_field_data = '{\"seat\":\"reserved\"}'::jsonb, comments = 'owned elsewhere', \
         external_id = 4711, piping_synced_at = '2026-01-02T03:04:05Z'::timestamptz \
         WHERE id = $1",
    )
    .bind(id)
    .bind(owner)
    .bind(tag_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// The columns outside the payload, read back for a conservation assertion.
#[allow(clippy::type_complexity)]
async fn metadata_row(
    pool: &sqlx::PgPool,
    id: Uuid,
) -> TestResult<(
    Option<Uuid>,
    Vec<String>,
    Value,
    String,
    Option<i64>,
    Option<String>,
)> {
    let row = sqlx::query_as::<
        _,
        (
            Option<Uuid>,
            Vec<String>,
            Value,
            String,
            Option<i64>,
            Option<String>,
        ),
    >(
        "SELECT owner_id, tags, custom_field_data, comments, external_id, \
         piping_synced_at::text FROM ipam_routetarget WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

async fn request(
    app: &Router,
    cookie: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> TestResult<(StatusCode, Value)> {
    let body = body.map(|value| value.to_string());
    let (status, bytes) =
        common::request_with_auth(app, method, path, body.as_deref(), Some(cookie), None).await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    Ok((status, value))
}

async fn get_json(app: &Router, cookie: &str, path: &str) -> TestResult<Value> {
    let (status, value) = request(app, cookie, "GET", path, None).await?;
    if !status.is_success() {
        return Err(format!("{path} answered {status}").into());
    }
    Ok(value)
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

fn item<'a>(body: &'a Value, id: Uuid) -> Option<&'a Value> {
    body["items"]
        .as_array()?
        .iter()
        .find(|item| item["id"] == json!(id.to_string()))
}

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

/// A resource-scoped READ deny hides that route target from the page, its
/// total, search, the empty page past the visible end and the detail; a hidden
/// tenant renders no name while the structural tenant id and the row stay
/// visible, and neither search nor the label sort can read the hidden join name.
/// A class-scoped typed READ allow admits every route target with no tenant
/// name, another class's allow admits nothing, and no applicable grant is
/// refused.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn route_target_read_scope_filters_page_label_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_routetarget", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (visible_tenant, visible_tenant_name) = seed_tenant(&pool, "pip368-rt-tenant").await?;
    let (hidden_tenant, hidden_tenant_name) = seed_tenant(&pool, "pip368-rt-tenant-hidden").await?;

    let (visible, _) = seed_target(&pool, "vis", Some(visible_tenant)).await?;
    let (hidden_label, _) = seed_target(&pool, "hid", Some(hidden_tenant)).await?;
    let (denied, denied_name) = seed_target(&pool, "den", None).await?;

    let (resource_user, resource_username) = seed_restricted_user(&pool, "pip368-rt-read").await?;
    // The public resource-level READ grant is the positive control: it admits
    // the collection without any typed route-target policy row.
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(resource_user, "pip368 rt read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(resource_user, "pip368 rt row deny", "READ", denied),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(
            resource_user,
            "pip368 rt tenant row deny",
            "READ",
            hidden_tenant,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &resource_username).await?;
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_routetarget")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;

    let page = get_json(&harness.app, &cookie, &format!("{ROUTE_TARGETS}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "denied row leaves the total"
    );
    assert!(item_ids(&page).contains(&visible.to_string()));
    assert!(!item_ids(&page).contains(&denied.to_string()));
    assert!(
        item(&page, visible)
            .and_then(|item| item["tenant_name"].as_str())
            .is_some_and(|name| name == visible_tenant_name),
        "a readable tenant renders its name"
    );
    let hidden_item = item(&page, hidden_label).expect("structurally visible row");
    assert_eq!(hidden_item["tenant_id"], json!(hidden_tenant.to_string()));
    assert_eq!(
        hidden_item["tenant_name"],
        Value::Null,
        "a hidden tenant keeps its structural id and loses only the name"
    );
    assert!(
        hidden_item.get("custom_fields").is_none(),
        "the list projection carries no custom-field document"
    );

    let searched = get_json(
        &harness.app,
        &cookie,
        &format!("{ROUTE_TARGETS}?search={denied_name}&limit=100"),
    )
    .await?;
    assert_eq!(total(&searched), 0, "a denied row must not match search");

    let hidden_searched = get_json(
        &harness.app,
        &cookie,
        &format!("{ROUTE_TARGETS}?search={hidden_tenant_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&hidden_searched),
        0,
        "search reads the scoped label, never the hidden join name"
    );

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{ROUTE_TARGETS}?limit=1&offset=100"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    let sorted = get_json(
        &harness.app,
        &cookie,
        &format!("{ROUTE_TARGETS}?sort=tenantName&order=asc&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&sorted),
        expected_visible,
        "sorting the gated label keeps the same visible set"
    );
    let sorted_by_name = get_json(
        &harness.app,
        &cookie,
        &format!("{ROUTE_TARGETS}?sort=name&order=desc&limit=100"),
    )
    .await?;
    assert_eq!(total(&sorted_by_name), expected_visible);

    let (status, detail) = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{ROUTE_TARGETS}/{visible}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "public single-resource read");
    assert_eq!(detail["id"], json!(visible.to_string()));
    assert!(
        detail.get("custom_fields").is_none() && detail.get("tenant_name").is_none(),
        "the detail response exposes no custom fields and no tenant label"
    );
    let (status, _) = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{ROUTE_TARGETS}/{denied}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a denied detail reads missing"
    );
    let (status, body) = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{ROUTE_TARGETS}/{hidden_label}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "structural row stays readable");
    assert_eq!(body["tenant_id"], json!(hidden_tenant.to_string()));

    // Class scope: a typed READ allow for this object_type, with no coarse
    // Inventory read, admits every route target; with no tenant grant the names
    // stay hidden.
    let (class_user, class_username) = seed_restricted_user(&pool, "pip368-rt-class").await?;
    typed_policy(
        &pool,
        class_user,
        "pip368 rt class read",
        "allow",
        "READ",
        ROUTE_TARGET_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = get_json(
        &harness.app,
        &class_cookie,
        &format!("{ROUTE_TARGETS}?limit=100"),
    )
    .await?;
    assert_eq!(total(&class_page), db_total as u64);
    assert!(
        class_page["items"]
            .as_array()
            .is_some_and(|items| items.iter().all(|item| item["tenant_name"].is_null())),
        "no tenant read grant means no tenant name"
    );

    // Class mismatch: a typed READ allow for another class admits no row here.
    let (other_user, other_username) = seed_restricted_user(&pool, "pip368-rt-other").await?;
    typed_policy(
        &pool,
        other_user,
        "pip368 rt other class read",
        "allow",
        "READ",
        "dcim.site",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = get_json(
        &harness.app,
        &other_cookie,
        &format!("{ROUTE_TARGETS}?limit=100"),
    )
    .await?;
    assert_eq!(total(&other_page), 0);
    assert!(item_ids(&other_page).is_empty());

    // No applicable grant at all is refused, not rendered as an empty page.
    let (none_user, none_username) = seed_restricted_user(&pool, "pip368-rt-none").await?;
    let _ = none_user;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(&harness.app, &none_cookie, "GET", ROUTE_TARGETS, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{ROUTE_TARGETS}/{visible}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is decided on the candidate row: a typed CREATE allowance is enough
/// without a coarse collection Create (labelled, not publicly authorable), the
/// public coarse Create alone also permits the write, and a typed deny, a
/// missing grant or an unreadable tenant refuses it and persists nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn route_target_create_is_decided_on_the_candidate_row() -> TestResult {
    let harness = isolated_app::harness("pip368_routetarget", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (tenant, _) = seed_tenant(&pool, "pip368-rt-create-tenant").await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-rt-create").await?;
    typed_policy(
        &pool,
        user,
        "pip368 rt conditional create",
        "allow",
        "CREATE",
        ROUTE_TARGET_TOKEN,
    )
    .await?;
    // The typed CREATE allowance covers the object only. Attaching an existing
    // tenant is a reference this writer also decides, so the positive control
    // needs `Read` on exactly that tenant row — not on the class.
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_row_allow(user, "pip368 rt create tenant read", "READ", tenant),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let name = target_name("con");
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        ROUTE_TARGETS,
        Some(json!({"name": name, "tenant_id": tenant})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");
    assert_eq!(body["name"], json!(name));
    assert_eq!(
        body["description"],
        json!(""),
        "an omitted description keeps the stored empty value"
    );
    assert_eq!(body["tenant_id"], json!(tenant.to_string()));
    assert_eq!(body["owner_id"], Value::Null, "the route pins no owner");
    assert_eq!(body["tags"], json!([]));
    assert!(
        body.get("custom_fields").is_none() && body.get("tenant_name").is_none(),
        "the create response carries no custom-field or label projection"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_routetarget WHERE name = $1")
            .bind(&name)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 1);

    // The public resource-level Create grant is sufficient on its own.
    let (coarse_user, coarse_username) = seed_restricted_user(&pool, "pip368-rt-coarse").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(coarse_user, "pip368 rt coarse create", &["CREATE"]),
    )
    .await?;
    let coarse_cookie = login(&harness.app, &coarse_username).await?;
    let coarse_name = target_name("coa");
    let (status, _) = request(
        &harness.app,
        &coarse_cookie,
        "POST",
        ROUTE_TARGETS,
        Some(json!({"name": coarse_name})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "public coarse create status");

    // The same public coarse Create with a typed CREATE deny refuses.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-rt-create-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(denied_user, "pip368 rt coarse create deny", &["CREATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 rt create deny",
        "deny",
        "CREATE",
        ROUTE_TARGET_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused = target_name("ref");
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        ROUTE_TARGETS,
        Some(json!({"name": refused})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_routetarget WHERE name = $1")
            .bind(&refused)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0);

    // No Create grant at all: a read-only caller is refused and stores nothing.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-rt-create-none").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(reader_user, "pip368 rt create none read"),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let unprivileged = target_name("non");
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        ROUTE_TARGETS,
        Some(json!({"name": unprivileged})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_routetarget WHERE name = $1")
            .bind(&unprivileged)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0);

    // A supplied tenant the caller cannot read is a reference denial: the
    // candidate row is never inserted. The narrow `Read` allowance makes the
    // resource DENY the decisive refusal rather than a missing grant.
    let (refused_tenant, _) = seed_tenant(&pool, "pip368-rt-create-hidden").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(coarse_user, "pip368 rt tenant create", &["CREATE"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_row_allow(
            coarse_user,
            "pip368 rt refused tenant read",
            "READ",
            refused_tenant,
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(
            coarse_user,
            "pip368 rt create tenant deny",
            "READ",
            refused_tenant,
        ),
    )
    .await?;
    let refused_ref = target_name("rfr");
    let (status, _) = request(
        &harness.app,
        &coarse_cookie,
        "POST",
        ROUTE_TARGETS,
        Some(json!({"name": refused_ref, "tenant_id": refused_tenant})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_routetarget WHERE name = $1")
            .bind(&refused_ref)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0);

    // A tenant that does not exist is a refused payload, not a database error.
    let missing_tenant = Uuid::now_v7();
    let missing_ref = target_name("mis");
    let (status, body) = request(
        &harness.app,
        &coarse_cookie,
        "POST",
        ROUTE_TARGETS,
        Some(json!({"name": missing_ref, "tenant_id": missing_tenant})),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("tenant_id does not exist")),
        "unexpected missing-tenant refusal: {body}"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_routetarget WHERE name = $1")
            .bind(&missing_ref)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update is decided on the locked stored row with a mutation-only grant. A
/// typed UPDATE deny leaves everything untouched; a refused changed tenant rolls
/// the whole statement back; a newly attached tenant needs its own Read while a
/// retained one needs nothing new; and the owner, tags, custom fields, comments
/// and import-metadata watermark of other owners survive every payload write.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn route_target_update_authority_keeps_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_routetarget", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (tenant, _) = seed_tenant(&pool, "pip368-rt-mut-tenant").await?;
    let (other_tenant, _) = seed_tenant(&pool, "pip368-rt-mut-tenant2").await?;
    let (control_tenant, _) = seed_tenant(&pool, "pip368-rt-mut-tenant3").await?;
    let owner = seed_owner(&pool, "pip368-rt-owner").await?;
    let (tag, _) = seed_tag(&pool, "pip368-rt-tag").await?;
    let tag_id = tag.to_string();

    let (target, _) = seed_target(&pool, "mut", Some(tenant)).await?;
    seed_metadata(&pool, target, owner, &tag_id).await?;
    let before = metadata_row(&pool, target).await?;

    // A mutation-only UPDATE grant: no standalone READ on the row is needed.
    let (user, username) = seed_restricted_user(&pool, "pip368-rt-mut").await?;
    typed_policy(
        &pool,
        user,
        "pip368 rt mutation update",
        "allow",
        "UPDATE",
        ROUTE_TARGET_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let renamed = target_name("new");
    let (status, body) = request(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{ROUTE_TARGETS}/{target}"),
        Some(json!({"name": renamed, "description": "payload description"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update status");
    assert_eq!(body["name"], json!(renamed));
    assert_eq!(body["description"], json!("payload description"));
    assert_eq!(
        body["tenant_id"],
        json!(tenant.to_string()),
        "the omitted tenant keeps its stored value"
    );
    assert_eq!(
        body["owner_id"],
        json!(owner.to_string()),
        "the owner of another owner survives"
    );
    assert_eq!(body["tags"], json!([tag_id]));
    assert!(
        body.get("custom_fields").is_none(),
        "the update response carries no custom-field projection"
    );
    let after = metadata_row(&pool, target).await?;
    assert_eq!(
        after, before,
        "owner, tags, custom fields, comments and import metadata survive"
    );
    let stored_tenant: Option<Uuid> =
        sqlx::query_scalar("SELECT tenant_id FROM ipam_routetarget WHERE id = $1")
            .bind(target)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_tenant, Some(tenant));

    // A typed UPDATE deny refuses without touching the row.
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-rt-mut-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(denied_user, "pip368 rt update deny base", &["UPDATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 rt update deny",
        "deny",
        "UPDATE",
        ROUTE_TARGET_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused_name = target_name("nay");
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "PUT",
        &format!("{ROUTE_TARGETS}/{target}"),
        Some(json!({"name": refused_name})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let stored_name: String = sqlx::query_scalar("SELECT name FROM ipam_routetarget WHERE id = $1")
        .bind(target)
        .fetch_one(&pool)
        .await?;
    assert_eq!(stored_name, renamed, "a denied update writes nothing");

    // A newly attached tenant the caller cannot read refuses the whole update:
    // the name in the same payload is not written either.
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(user, "pip368 rt update tenant deny", "READ", other_tenant),
    )
    .await?;
    let rolled_back = target_name("rol");
    let (status, _) = request(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{ROUTE_TARGETS}/{target}"),
        Some(json!({"name": rolled_back, "tenant_id": other_tenant})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let stored: (String, Option<Uuid>) =
        sqlx::query_as("SELECT name, tenant_id FROM ipam_routetarget WHERE id = $1")
            .bind(target)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored,
        (renamed.clone(), Some(tenant)),
        "a refused tenant change rolls the scalar write back"
    );

    // A retained tenant needs no new read right: the row's own tenant is denied
    // to this caller, yet an update that keeps it is allowed.
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(user, "pip368 rt update own tenant deny", "READ", tenant),
    )
    .await?;
    let retained_name = target_name("ret");
    let (status, body) = request(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{ROUTE_TARGETS}/{target}"),
        Some(json!({"name": retained_name, "tenant_id": tenant})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged tenant needs no new right"
    );
    assert_eq!(body["tenant_id"], json!(tenant.to_string()));

    // The control: attaching a tenant this caller may read moves the FK. The
    // grant covers exactly `control_tenant`, is added only now, and is what
    // makes this move decisive: every earlier step ran without it.
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_row_allow(
            user,
            "pip368 rt control tenant read",
            "READ",
            control_tenant,
        ),
    )
    .await?;
    let control_name = target_name("ctl");
    let (status, body) = request(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{ROUTE_TARGETS}/{target}"),
        Some(json!({"name": control_name, "tenant_id": control_tenant})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the granted control tenant is attached"
    );
    assert_eq!(body["tenant_id"], json!(control_tenant.to_string()));
    let after_control = metadata_row(&pool, target).await?;
    assert_eq!(after_control, before, "metadata still survives the FK move");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Bulk keeps the request's own transaction and per-item savepoints: every
/// candidate and tenant is decided before the first insert, an authority denial
/// rolls the whole batch back, a duplicate name stays a per-item error while its
/// sibling is created, and an unsupported payload is a request error.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn route_target_bulk_create_keeps_per_item_savepoints() -> TestResult {
    let harness = isolated_app::harness("pip368_routetarget", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (tenant, _) = seed_tenant(&pool, "pip368-rt-bulk-tenant").await?;

    // Allowed: the public coarse Create covers every item of the batch, and the
    // first item's tenant is a reference it also decides, so that one row needs
    // its own `Read` grant.
    let (user, username) = seed_restricted_user(&pool, "pip368-rt-bulk").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(user, "pip368 rt bulk create", &["CREATE"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_row_allow(user, "pip368 rt bulk tenant read", "READ", tenant),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;
    let first = target_name("ba");
    let second = target_name("bb");
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{ROUTE_TARGETS}/bulk"),
        Some(json!({"items": [
            {"name": first, "tenant_id": tenant},
            {"name": second}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk create status");
    assert_eq!(body["errors"], json!([]));
    assert_eq!(
        body["created"]
            .as_array()
            .map(|created| created.len())
            .unwrap_or_default(),
        2
    );
    assert_eq!(body["created"][0]["name"], json!(first));
    assert_eq!(body["created"][0]["tenant_id"], json!(tenant.to_string()));
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_routetarget WHERE name = ANY($1::text[])")
            .bind(vec![first.clone(), second.clone()])
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 2);

    // Denied: a typed CREATE deny refuses the whole batch and commits no row,
    // including the item whose candidate was decided before the denial.
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(user, "pip368 rt bulk deny base", &["CREATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        user,
        "pip368 rt bulk create deny",
        "deny",
        "CREATE",
        ROUTE_TARGET_TOKEN,
    )
    .await?;
    let denied_first = target_name("da");
    let denied_second = target_name("db");
    let (status, _) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{ROUTE_TARGETS}/bulk"),
        Some(json!({"items": [
            {"name": denied_first},
            {"name": denied_second}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_routetarget WHERE name = ANY($1::text[])")
            .bind(vec![denied_first, denied_second])
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "an authority denial rolls the batch back");

    // Conflict: a duplicate name is a per-item error, its sibling is created.
    let admin_cookie = harness.cookie.clone();
    let conflicting = target_name("cc");
    let created_name = target_name("cd");
    let (status, body) = request(
        &harness.app,
        &admin_cookie,
        "POST",
        &format!("{ROUTE_TARGETS}/bulk"),
        Some(json!({"items": [
            {"name": created_name},
            {"name": conflicting},
            {"name": conflicting}
        ]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a row conflict stays a partial result"
    );
    let created = body["created"].as_array().cloned().unwrap_or_default();
    assert_eq!(created.len(), 2, "both distinct items persisted");
    let errors = body["errors"].as_array().cloned().unwrap_or_default();
    assert_eq!(errors.len(), 1, "the duplicate is the only error");
    assert!(
        errors[0]
            .as_str()
            .is_some_and(|message| message.contains(conflicting.as_str())),
        "unexpected per-item error: {}",
        errors[0]
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_routetarget WHERE name = $1")
        .bind(&conflicting)
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 1);

    // An unsupported reference is a request error before the first insert.
    let missing_tenant = Uuid::now_v7();
    let uninserted = target_name("ee");
    let (status, body) = request(
        &harness.app,
        &admin_cookie,
        "POST",
        &format!("{ROUTE_TARGETS}/bulk"),
        Some(json!({"items": [
            {"name": uninserted},
            {"name": target_name("ef"), "tenant_id": missing_tenant}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("tenant_id does not exist")),
        "unexpected bulk reference refusal: {body}"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_routetarget WHERE name = $1")
        .bind(&uninserted)
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 0, "a refused batch inserts nothing");

    // A malformed item is a request error naming its index.
    let (status, body) = request(
        &harness.app,
        &admin_cookie,
        "POST",
        &format!("{ROUTE_TARGETS}/bulk"),
        Some(json!({"items": [{"name": ""}]})),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("item 0")),
        "unexpected payload refusal: {body}"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Delete is blocked by the consumer link rows of the VRF and L2VPN writers.
/// The junction tables are not public entities, so the refusal carries no
/// junction identity even for an administrator with broad Inventory Read; the
/// route target, the VRF and every junction row stay exactly as they were. An
/// authorized delete of an unreferenced row keeps its 204, and Delete authority
/// is decided on the requested identity even when the row is absent.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn route_target_delete_is_blocked_by_member_junctions() -> TestResult {
    let harness = isolated_app::harness("pip368_routetarget", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (referenced, _) = seed_target(&pool, "del", None).await?;

    // Real consumer rows: a VRF through its own writer, and an L2VPN whose
    // junction rows are seeded directly because the VPN writer is not this
    // slice's owner.
    let vrf = {
        let payload = json!({
            "name": format!("vrf-rt-junction-{}", unique_suffix()),
            "import_targets": [referenced],
            "export_targets": [referenced],
        })
        .to_string();
        let (status, bytes) = common::request_with_auth(
            &harness.app,
            "POST",
            VRFS,
            Some(payload.as_str()),
            Some(&harness.cookie),
            None,
        )
        .await?;
        if status != StatusCode::CREATED {
            return Err(format!("vrf create answered {status}").into());
        }
        let value: Value = serde_json::from_slice(&bytes)?;
        Uuid::parse_str(value["id"].as_str().ok_or("vrf id")?)?
    };
    let l2vpn = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO vpn_l2vpn \
         (id, custom_field_data, name, slug, type, description, comments, status) \
         VALUES ($1, '{}'::jsonb, $2, $2, 'vxlan', '', '', 'active')",
    )
    .bind(l2vpn)
    .bind(format!("l2vpn-rt-{}", unique_suffix()))
    .execute(&pool)
    .await?;
    let import_junction = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO vpn_l2vpn_import_targets (id, l2vpn_id, routetarget_id) VALUES ($1, $2, $3)",
    )
    .bind(import_junction)
    .bind(l2vpn)
    .bind(referenced)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO vpn_l2vpn_export_targets (id, l2vpn_id, routetarget_id) VALUES (uuidv7(), $1, $2)",
    )
    .bind(l2vpn)
    .bind(referenced)
    .execute(&pool)
    .await?;

    let (status, body) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{ROUTE_TARGETS}/{referenced}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body["code"],
        json!("CONFLICT"),
        "an unregistered junction stays a private blocker"
    );
    let rendered = body.to_string();
    assert!(
        body.get("blockers").is_none() && body["details"].is_null(),
        "the private refusal carries no blocker projection: {body}"
    );
    assert!(
        !rendered.contains(&import_junction.to_string()),
        "the refusal must not expose a junction identity: {rendered}"
    );

    let target_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_routetarget WHERE id = $1")
            .bind(referenced)
            .fetch_one(&pool)
            .await?;
    assert_eq!(target_rows, 1, "a blocked delete removes no route target");
    let vrf_junctions: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM ipam_vrf_import_targets WHERE vrf_id = $1), \
                (SELECT count(*) FROM ipam_vrf_export_targets WHERE vrf_id = $1)",
    )
    .bind(vrf)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        vrf_junctions,
        (1, 1),
        "a blocked delete clears no consumer junction"
    );
    let l2vpn_junctions: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM vpn_l2vpn_import_targets WHERE l2vpn_id = $1), \
                (SELECT count(*) FROM vpn_l2vpn_export_targets WHERE l2vpn_id = $1)",
    )
    .bind(l2vpn)
    .fetch_one(&pool)
    .await?;
    assert_eq!(l2vpn_junctions, (1, 1));
    let vrf_state = get_json(&harness.app, &harness.cookie, &format!("{VRFS}/{vrf}")).await?;
    assert_eq!(
        vrf_state["import_targets"],
        json!([referenced.to_string()]),
        "the blocked delete leaves the VRF membership intact"
    );

    // An unreferenced route target keeps its plain 204, and the row is gone.
    let (unused, _) = seed_target(&pool, "una", None).await?;
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{ROUTE_TARGETS}/{unused}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_routetarget WHERE id = $1")
        .bind(unused)
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 0);

    // Delete authority is decided on the requested identity: an unauthorized
    // caller is refused even for an id that does not exist, while an authorized
    // caller keeps the existing zero-row 204.
    let missing = Uuid::now_v7();
    let (reader_user, reader_username) = seed_restricted_user(&pool, "pip368-rt-del-none").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(reader_user, "pip368 rt delete none read"),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{ROUTE_TARGETS}/{missing}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (delete_user, delete_username) = seed_restricted_user(&pool, "pip368-rt-del").await?;
    typed_policy(
        &pool,
        delete_user,
        "pip368 rt mutation delete",
        "allow",
        "DELETE",
        ROUTE_TARGET_TOKEN,
    )
    .await?;
    let delete_cookie = login(&harness.app, &delete_username).await?;
    let (status, _) = request(
        &harness.app,
        &delete_cookie,
        "DELETE",
        &format!("{ROUTE_TARGETS}/{missing}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized missing id");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
