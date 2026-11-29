//! PIP-368: VRF reads are filtered by the caller's typed Inventory row
//! predicate, the hydrated tenant name is gated by the tenant class's own read
//! scope, and create/update/delete/bulk are decided on the stored preimage and
//! the effective candidate by the canonical authorizer inside the write
//! transaction — no coarse Inventory preflight and no standalone READ on any
//! mutation path.
//!
//! The route mount is `/api/v1/inventory/vrfs`. VRF scoping is derived coarse in
//! the current policy matrix (`ipam.vrf` declares no attribute keys and has no
//! explicit policy row), so the typed fixtures below are seeded directly and
//! labelled: that shape is not publicly authorable and the matrix is unchanged.
//!
//! `ipam_vrf` carries `owner_id`, `tags`, `external_id`, `piping_synced_at`,
//! `comments` and `custom_field_data` outside the REST payload. The payload can
//! edit name/rd/enforce_unique/description/comments/tenant and the two
//! route-target junction sets only, so the other columns belong to other owners
//! and must survive every payload write.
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

const VRFS: &str = "/api/v1/inventory/vrfs";
const VRF_TOKEN: &str = "ipam.vrf";
const TENANT_TOKEN: &str = "tenancy.tenant";
const ROUTE_TARGET_TOKEN: &str = "ipam.routetarget";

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

async fn bump_policy_cache() -> TestResult {
    let client = redis::Client::open(common::redis_url(Some(8))?)?;
    let mut connection = redis::aio::ConnectionManager::new(client).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut connection)
        .await?;
    Ok(())
}

/// A typed policy seeded directly. VRF scoping is derived coarse, so the public
/// writer rejects `object_type`-discriminated policies for it; the fixture is
/// labelled for that reason and the cache is bumped.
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

async fn seed_route_target(pool: &sqlx::PgPool, _prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    // The route-target name column is varchar(21).
    let name = format!("rt-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO ipam_routetarget \
         (id, custom_field_data, name, description, comments, tags) \
         VALUES ($1, '{}'::jsonb, $2, '', '', '{}')",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(id)
}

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

async fn seed_prefix(pool: &sqlx::PgPool, vrf_id: Uuid) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let octet = (Uuid::now_v7().as_u128() % 200 + 10) as i32;
    let prefix = format!("10.{octet}.0.0/16");
    sqlx::query(
        "INSERT INTO ipam_prefix \
         (id, custom_field_data, prefix, status, is_pool, description, vrf_id, _children, \
          _depth, mark_utilized, comments, tags) \
         VALUES ($1, '{}'::jsonb, $2::cidr, 'active', false, '', $3, 0, 0, false, '', '{}')",
    )
    .bind(id)
    .bind(prefix)
    .bind(vrf_id)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn create_vrf(app: &Router, admin: &str, payload: Value) -> TestResult<Uuid> {
    let body = payload.to_string();
    let (status, bytes) =
        common::request_with_auth(app, "POST", VRFS, Some(body.as_str()), Some(admin), None)
            .await?;
    if status != StatusCode::CREATED {
        return Err(format!("vrf create answered {status}").into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Uuid::parse_str(value["id"].as_str().ok_or("vrf id")?)?)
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

/// A resource-scoped deny hides that VRF from the page, its total, search, the
/// empty page past the end and the detail; a hidden tenant renders no name while
/// the structural tenant id and row stay visible; a class-scoped typed READ
/// allow admits every VRF with no tenant name (no tenant grant), another class's
/// allow admits nothing, and no applicable grant is refused.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vrf_read_scope_filters_page_label_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_vrf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (visible_tenant, visible_tenant_name) = seed_tenant(&pool, "pip368-vrf-tenant").await?;
    let (hidden_tenant, _) = seed_tenant(&pool, "pip368-vrf-tenant-hidden").await?;

    let visible = create_vrf(
        &harness.app,
        &harness.cookie,
        json!({"name": format!("vrf-visible-{}", unique_suffix()), "tenant_id": visible_tenant}),
    )
    .await?;
    let hidden_label = create_vrf(
        &harness.app,
        &harness.cookie,
        json!({"name": format!("vrf-hidden-label-{}", unique_suffix()), "tenant_id": hidden_tenant}),
    )
    .await?;
    let denied_name = format!("vrf-denied-{}", unique_suffix());
    let denied = create_vrf(&harness.app, &harness.cookie, json!({"name": denied_name})).await?;

    let (resource_user, resource_username) = seed_restricted_user(&pool, "pip368-vrf-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(resource_user, "pip368 vrf read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(resource_user, "pip368 vrf row deny", "READ", denied),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(
            resource_user,
            "pip368 vrf tenant row deny",
            "READ",
            hidden_tenant,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &resource_username).await?;
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vrf")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{VRFS}?limit=100")).await?;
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

    let searched = get_json(
        &harness.app,
        &cookie,
        &format!("{VRFS}?search={denied_name}&limit=100"),
    )
    .await?;
    assert_eq!(total(&searched), 0, "a denied VRF must not match search");

    let empty_offset =
        get_json(&harness.app, &cookie, &format!("{VRFS}?limit=1&offset=100")).await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    let sorted = get_json(
        &harness.app,
        &cookie,
        &format!("{VRFS}?sort=tenantName&order=asc&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&sorted),
        expected_visible,
        "sorting the gated label keeps the same visible set"
    );

    let (status, _) = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{VRFS}/{denied}"),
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
        &format!("{VRFS}/{hidden_label}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "structural row stays readable");
    assert_eq!(body["tenant_id"], json!(hidden_tenant.to_string()));

    // Class scope: a typed READ allow for this object_type, with no coarse
    // Inventory read, admits every VRF; with no tenant grant the names stay
    // hidden.
    let (class_user, class_username) = seed_restricted_user(&pool, "pip368-vrf-class").await?;
    typed_policy(
        &pool,
        class_user,
        "pip368 vrf class read",
        "allow",
        "READ",
        VRF_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = get_json(&harness.app, &class_cookie, &format!("{VRFS}?limit=100")).await?;
    assert_eq!(total(&class_page), db_total as u64);
    assert!(
        class_page["items"]
            .as_array()
            .is_some_and(|items| items.iter().all(|item| item["tenant_name"].is_null())),
        "no tenant read grant means no tenant name"
    );

    // Class mismatch: a typed READ allow for another class admits no row here.
    let (other_user, other_username) = seed_restricted_user(&pool, "pip368-vrf-other").await?;
    typed_policy(
        &pool,
        other_user,
        "pip368 vrf other class read",
        "allow",
        "READ",
        "dcim.site",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = get_json(&harness.app, &other_cookie, &format!("{VRFS}?limit=100")).await?;
    assert_eq!(total(&other_page), 0);
    assert!(item_ids(&other_page).is_empty());

    // No applicable grant at all is refused, not rendered as an empty page.
    let (none_user, none_username) = seed_restricted_user(&pool, "pip368-vrf-none").await?;
    let _ = none_user;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(&harness.app, &none_cookie, "GET", VRFS, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{VRFS}/{visible}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is decided on the candidate row: a typed CREATE allowance is enough
/// without a coarse collection Create (labelled, not publicly authorable), the
/// public coarse Create alone also permits the write, and either a typed deny or
/// a missing grant refuses it and persists nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vrf_create_is_conditional_on_create_authority() -> TestResult {
    let harness = isolated_app::harness("pip368_vrf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (user, username) = seed_restricted_user(&pool, "pip368-vrf-create").await?;
    typed_policy(
        &pool,
        user,
        "pip368 vrf conditional create",
        "allow",
        "CREATE",
        VRF_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let name = format!("vrf-conditional-{}", unique_suffix());
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        VRFS,
        Some(json!({"name": name, "rd": "65000:1", "enforce_unique": true})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");
    assert_eq!(body["name"], json!(name));
    assert_eq!(body["rd"], json!("65000:1"));
    assert_eq!(body["enforce_unique"], json!(true));
    assert_eq!(body["owner_id"], Value::Null);
    assert_eq!(body["import_targets"], json!([]));
    assert_eq!(body["export_targets"], json!([]));
    assert!(
        body.get("custom_fields").is_none(),
        "the response carries no custom-field projection"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vrf WHERE name = $1")
        .bind(&name)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 1);

    // The public resource-level Create grant is sufficient on its own.
    let (coarse_user, coarse_username) = seed_restricted_user(&pool, "pip368-vrf-coarse").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(coarse_user, "pip368 vrf coarse create", &["CREATE"]),
    )
    .await?;
    let coarse_cookie = login(&harness.app, &coarse_username).await?;
    let coarse_name = format!("vrf-coarse-{}", unique_suffix());
    let (status, _) = request(
        &harness.app,
        &coarse_cookie,
        "POST",
        VRFS,
        Some(json!({"name": coarse_name})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "public coarse create status");

    // The same public coarse Create with a typed CREATE deny refuses.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-vrf-create-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(denied_user, "pip368 vrf coarse create deny", &["CREATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 vrf create deny",
        "deny",
        "CREATE",
        VRF_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused = format!("vrf-create-denied-{}", unique_suffix());
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        VRFS,
        Some(json!({"name": refused})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vrf WHERE name = $1")
        .bind(&refused)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0);

    // No Create grant at all: a read-only caller is refused and stores nothing.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-vrf-create-none").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(reader_user, "pip368 vrf create none read"),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let unprivileged = format!("vrf-create-none-{}", unique_suffix());
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        VRFS,
        Some(json!({"name": unprivileged})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vrf WHERE name = $1")
        .bind(&unprivileged)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update is decided on the stored row and its locked junction sets. A typed
/// UPDATE deny leaves everything untouched; a refused changed tenant or target
/// rolls back the scalar and both junction sets; a mutation-only update (no
/// standalone READ) keeps the metadata and the retained sets; a newly attached
/// target needs its own Read while a removed one is only detached.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vrf_update_authority_keeps_metadata_and_sets() -> TestResult {
    let harness = isolated_app::harness("pip368_vrf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (tenant, _) = seed_tenant(&pool, "pip368-vrf-mut-tenant").await?;
    let (other_tenant, _) = seed_tenant(&pool, "pip368-vrf-mut-tenant2").await?;
    let import_target = seed_route_target(&pool, "pip368-vrf-rt-import").await?;
    let export_target = seed_route_target(&pool, "pip368-vrf-rt-export").await?;
    let new_target = seed_route_target(&pool, "pip368-vrf-rt-new").await?;
    let vrf = create_vrf(
        &harness.app,
        &harness.cookie,
        json!({
            "name": format!("vrf-mutate-{}", unique_suffix()),
            "tenant_id": tenant,
            "import_targets": [import_target],
            "export_targets": [export_target]
        }),
    )
    .await?;
    let deletable = create_vrf(
        &harness.app,
        &harness.cookie,
        json!({"name": format!("vrf-deletable-{}", unique_suffix())}),
    )
    .await?;

    let tag = seed_tag(&pool, "pip368-vrf-tag").await?;
    let owner = seed_owner(&pool, "pip368-vrf-owner").await?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    let stored_fields = json!({"vrf_note": "kept"});
    sqlx::query(
        "UPDATE ipam_vrf SET tags = $2, owner_id = $3, external_id = $4, \
         piping_synced_at = $5, comments = 'imported comment', custom_field_data = $6 \
         WHERE id = $1",
    )
    .bind(vrf)
    .bind(vec![tag.to_string()])
    .bind(owner)
    .bind(4242_i64)
    .bind(piping_synced_at)
    .bind(&stored_fields)
    .execute(&pool)
    .await?;

    // Object-scoped UPDATE deny.
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-vrf-denied").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(denied_user, "pip368 vrf denied broad", &["UPDATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 vrf update deny",
        "deny",
        "UPDATE",
        VRF_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "PUT",
        &format!("{VRFS}/{vrf}"),
        Some(json!({"name": "vrf-denied-rename"})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let stored_name: String = sqlx::query_scalar("SELECT name FROM ipam_vrf WHERE id = $1")
        .bind(vrf)
        .fetch_one(&pool)
        .await?;
    assert!(!stored_name.contains("denied"));

    // Mutation-only authority: typed UPDATE allow, no standalone READ grant.
    let (mutator_user, mutator_username) =
        seed_restricted_user(&pool, "pip368-vrf-mutator").await?;
    typed_policy(
        &pool,
        mutator_user,
        "pip368 vrf update allow",
        "allow",
        "UPDATE",
        VRF_TOKEN,
    )
    .await?;
    let mutator_cookie = login(&harness.app, &mutator_username).await?;
    let new_name = format!("vrf-renamed-{}", unique_suffix());
    let (status, body) = request(
        &harness.app,
        &mutator_cookie,
        "PUT",
        &format!("{VRFS}/{vrf}"),
        Some(json!({"name": new_name, "description": "kept description"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update status");
    assert_eq!(body["name"], json!(new_name));
    assert_eq!(body["tenant_id"], json!(tenant.to_string()));
    assert_eq!(body["import_targets"], json!([import_target.to_string()]));
    assert_eq!(body["export_targets"], json!([export_target.to_string()]));
    assert_eq!(body["tags"], json!([tag.to_string()]));
    assert_eq!(body["owner_id"], json!(owner.to_string()));
    assert_eq!(body["external_id"], json!(4242));

    let (tags, stored_owner, custom_fields, external_id, stored_piping, comments): (
        Vec<String>,
        Option<Uuid>,
        Value,
        Option<i64>,
        Option<chrono::DateTime<chrono::Utc>>,
        String,
    ) = sqlx::query_as(
        "SELECT tags, owner_id, custom_field_data, external_id, piping_synced_at, comments \
         FROM ipam_vrf WHERE id = $1",
    )
    .bind(vrf)
    .fetch_one(&pool)
    .await?;
    assert_eq!(tags, vec![tag.to_string()]);
    assert_eq!(stored_owner, Some(owner));
    assert_eq!(external_id, Some(4242));
    assert_eq!(stored_piping, Some(piping_synced_at));
    assert_eq!(comments, "imported comment");
    assert_eq!(custom_fields, stored_fields);

    // Omitted/null scalars and null arrays keep the stored values.
    let (status, body) = request(
        &harness.app,
        &mutator_cookie,
        "PUT",
        &format!("{VRFS}/{vrf}"),
        Some(json!({
            "rd": null,
            "tenant_id": null,
            "description": null,
            "import_targets": null,
            "export_targets": null
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], json!(new_name));
    assert_eq!(body["tenant_id"], json!(tenant.to_string()));
    assert_eq!(body["import_targets"], json!([import_target.to_string()]));
    assert_eq!(body["export_targets"], json!([export_target.to_string()]));

    // A changed tenant is a reference Read: a class-wide tenant deny refuses and
    // keeps the scalar and both junction sets.
    let (tenant_user, tenant_username) =
        seed_restricted_user(&pool, "pip368-vrf-tenant-deny").await?;
    typed_policy(
        &pool,
        tenant_user,
        "pip368 vrf tenant update allow",
        "allow",
        "UPDATE",
        VRF_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        tenant_user,
        "pip368 vrf changed tenant deny",
        "deny",
        "READ",
        TENANT_TOKEN,
    )
    .await?;
    let tenant_cookie = login(&harness.app, &tenant_username).await?;
    let (status, _) = request(
        &harness.app,
        &tenant_cookie,
        "PUT",
        &format!("{VRFS}/{vrf}"),
        Some(json!({"tenant_id": other_tenant, "name": "vrf-tenant-denied"})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (stored_name, stored_tenant): (String, Option<Uuid>) =
        sqlx::query_as("SELECT name, tenant_id FROM ipam_vrf WHERE id = $1")
            .bind(vrf)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_name, new_name,
        "a refused reference keeps the scalar"
    );
    assert_eq!(stored_tenant, Some(tenant));
    let junctions: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM ipam_vrf_import_targets WHERE vrf_id = $1), \
                (SELECT count(*) FROM ipam_vrf_export_targets WHERE vrf_id = $1)",
    )
    .bind(vrf)
    .fetch_one(&pool)
    .await?;
    assert_eq!(junctions, (1, 1), "a refused reference keeps both sets");

    // A newly attached target needs its own Read.
    let (target_user, target_username) =
        seed_restricted_user(&pool, "pip368-vrf-target-deny").await?;
    typed_policy(
        &pool,
        target_user,
        "pip368 vrf target update allow",
        "allow",
        "UPDATE",
        VRF_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        target_user,
        "pip368 vrf changed target deny",
        "deny",
        "READ",
        ROUTE_TARGET_TOKEN,
    )
    .await?;
    let target_cookie = login(&harness.app, &target_username).await?;
    let (status, _) = request(
        &harness.app,
        &target_cookie,
        "PUT",
        &format!("{VRFS}/{vrf}"),
        Some(json!({"import_targets": [new_target], "name": "vrf-target-denied"})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let stored_name: String = sqlx::query_scalar("SELECT name FROM ipam_vrf WHERE id = $1")
        .bind(vrf)
        .fetch_one(&pool)
        .await?;
    assert_eq!(stored_name, new_name);
    let junctions: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM ipam_vrf_import_targets WHERE vrf_id = $1), \
                (SELECT count(*) FROM ipam_vrf_export_targets WHERE vrf_id = $1)",
    )
    .bind(vrf)
    .fetch_one(&pool)
    .await?;
    assert_eq!(junctions, (1, 1));

    // With the target class readable, the new set replaces both sets.
    let (target_ok_user, target_ok_username) =
        seed_restricted_user(&pool, "pip368-vrf-target-ok").await?;
    typed_policy(
        &pool,
        target_ok_user,
        "pip368 vrf target update ok",
        "allow",
        "UPDATE",
        VRF_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        target_ok_user,
        "pip368 vrf target read ok",
        "allow",
        "READ",
        ROUTE_TARGET_TOKEN,
    )
    .await?;
    let target_ok_cookie = login(&harness.app, &target_ok_username).await?;
    let (status, body) = request(
        &harness.app,
        &target_ok_cookie,
        "PUT",
        &format!("{VRFS}/{vrf}"),
        Some(json!({"import_targets": [new_target], "export_targets": []})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["import_targets"], json!([new_target.to_string()]));
    assert_eq!(body["export_targets"], json!([]));
    assert_eq!(body["tenant_id"], json!(tenant.to_string()));

    // Removing a target needs no new Read on it: mutation-only authority clears
    // the remaining set.
    let (status, body) = request(
        &harness.app,
        &mutator_cookie,
        "PUT",
        &format!("{VRFS}/{vrf}"),
        Some(json!({"import_targets": []})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["import_targets"], json!([]));

    // Mutation-only delete: typed DELETE allow, no standalone READ grant.
    typed_policy(
        &pool,
        mutator_user,
        "pip368 vrf delete allow",
        "allow",
        "DELETE",
        VRF_TOKEN,
    )
    .await?;
    let (status, _) = request(
        &harness.app,
        &mutator_cookie,
        "DELETE",
        &format!("{VRFS}/{deletable}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vrf WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0);

    // Existing missing-id contract: Delete authority is decided even when the
    // row is absent, so an authorized missing delete stays 204 while a caller
    // without Delete authority gets 403 instead of an existence oracle.
    let missing = Uuid::now_v7();
    let (status, _) = request(
        &harness.app,
        &mutator_cookie,
        "DELETE",
        &format!("{VRFS}/{missing}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized missing delete");
    let (reader_user, reader_username) = seed_restricted_user(&pool, "pip368-vrf-del-none").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(reader_user, "pip368 vrf delete none read"),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{VRFS}/{missing}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "missing delete is not a 204");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Bulk keeps the per-item contract: each item is its own scalar+junction
/// transaction with its own authority decision, so an item refused on a changed
/// Tenant Read commits no row or junction while its sibling is created with its
/// own junction and the result reports both outcomes.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vrf_bulk_create_keeps_per_item_authority() -> TestResult {
    let harness = isolated_app::harness("pip368_vrf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (tenant, _) = seed_tenant(&pool, "pip368-vrf-bulk-tenant").await?;
    let target = seed_route_target(&pool, "pip368-vrf-bulk-rt").await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-vrf-bulk").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(user, "pip368 vrf bulk read", &["READ"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(user, "pip368 vrf bulk create", &["CREATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        user,
        "pip368 vrf bulk tenant deny",
        "deny",
        "READ",
        TENANT_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let allowed_name = format!("vrf-bulk-allowed-{}", unique_suffix());
    let denied_name = format!("vrf-bulk-denied-{}", unique_suffix());
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{VRFS}/bulk"),
        Some(json!({"items": [
            {"name": allowed_name, "import_targets": [target], "export_targets": [target]},
            {"name": denied_name, "tenant_id": tenant}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk answers per-item outcomes");
    assert_eq!(body["created"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["errors"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["created"][0]["name"], json!(allowed_name));
    assert_eq!(
        body["created"][0]["import_targets"],
        json!([target.to_string()])
    );

    let allowed_id: Uuid = sqlx::query_scalar("SELECT id FROM ipam_vrf WHERE name = $1")
        .bind(&allowed_name)
        .fetch_one(&pool)
        .await?;
    let allowed_junctions: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM ipam_vrf_import_targets WHERE vrf_id = $1), \
                (SELECT count(*) FROM ipam_vrf_export_targets WHERE vrf_id = $1)",
    )
    .bind(allowed_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(allowed_junctions, (1, 1));
    let denied_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vrf WHERE name = $1")
        .bind(&denied_name)
        .fetch_one(&pool)
        .await?;
    assert_eq!(denied_rows, 0, "a refused item persists no row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Delete keeps the existing hard block and its privacy projection: a real
/// Prefix reference and the VRF's own route-target junction row both block the
/// delete, no junction or child row is cleared, the readable control gets the
/// detailed blocker while an unreadable caller gets the private conflict.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vrf_delete_is_blocked_by_prefix_and_own_targets() -> TestResult {
    let harness = isolated_app::harness("pip368_vrf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let target = seed_route_target(&pool, "pip368-vrf-del-rt").await?;
    let with_target = create_vrf(
        &harness.app,
        &harness.cookie,
        json!({"name": format!("vrf-target-blocked-{}", unique_suffix()), "import_targets": [target]}),
    )
    .await?;
    let with_prefix = create_vrf(
        &harness.app,
        &harness.cookie,
        json!({"name": format!("vrf-prefix-blocked-{}", unique_suffix())}),
    )
    .await?;
    let prefix = seed_prefix(&pool, with_prefix).await?;

    // Readable control: the admin holds Read/Delete on the public blocker
    // classes. The VRF's own junction table is not a public entity, so its
    // self-block is always the private conflict; a real Prefix blocker is a
    // public typed row and is projected in detail.
    let (status, body) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{VRFS}/{with_target}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body["code"],
        json!("CONFLICT"),
        "a non-public junction blocker stays private"
    );
    let junctions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_vrf_import_targets WHERE vrf_id = $1")
            .bind(with_target)
            .fetch_one(&pool)
            .await?;
    assert_eq!(junctions, 1, "the blocked delete clears no junction");

    let (status, body) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{VRFS}/{with_prefix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], json!("DELETE_BLOCKED"));
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_prefix WHERE id = $1")
        .bind(prefix)
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 1, "the blocked delete cascades no prefix");

    // A caller with Delete authority but no Read on the blocker gets the private
    // conflict; the rows stay as they are.
    let (user, username) = seed_restricted_user(&pool, "pip368-vrf-del-private").await?;
    typed_policy(
        &pool,
        user,
        "pip368 vrf private delete",
        "allow",
        "DELETE",
        VRF_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;
    let (status, body) = request(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{VRFS}/{with_prefix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], json!("CONFLICT"));
    let vrf_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vrf WHERE id = $1")
        .bind(with_prefix)
        .fetch_one(&pool)
        .await?;
    assert_eq!(vrf_rows, 1);
    let prefix_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_prefix WHERE id = $1")
        .bind(prefix)
        .fetch_one(&pool)
        .await?;
    assert_eq!(prefix_rows, 1);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A route-target array is a membership set: a duplicate id inside one supplied
/// array is refused as an unsupported payload shape before any authority
/// decision or row write. The pre-existing junction is a unique
/// `(vrf_id, routetarget_id)` pair with no ordinal, so this stays a validation
/// refusal rather than a silent dedup or a payload-order guarantee.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vrf_duplicate_targets_are_refused_without_side_effects() -> TestResult {
    let harness = isolated_app::harness("pip368_vrf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let target = seed_route_target(&pool, "pip368-vrf-dup").await?;

    let refused_name = format!("vrf-duplicate-{}", unique_suffix());
    let (status, body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        VRFS,
        Some(json!({"name": refused_name, "import_targets": [target, target]})),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("duplicate route-target ids")),
        "unexpected duplicate refusal: {body}"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vrf WHERE name = $1")
        .bind(&refused_name)
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 0, "a refused duplicate create persists no row");

    let vrf = create_vrf(
        &harness.app,
        &harness.cookie,
        json!({"name": format!("vrf-duplicate-update-{}", unique_suffix()), "import_targets": [target]}),
    )
    .await?;
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "PUT",
        &format!("{VRFS}/{vrf}"),
        Some(json!({"import_targets": [target, target]})),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let junctions: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM ipam_vrf_import_targets WHERE vrf_id = $1), \
                (SELECT count(*) FROM ipam_vrf_export_targets WHERE vrf_id = $1)",
    )
    .bind(vrf)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        junctions,
        (1, 0),
        "a refused duplicate update keeps the sets"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
