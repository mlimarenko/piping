//! PIP-368: cluster reads are bounded by the caller's typed Inventory row
//! predicate before the page, its total, search and detail, and a hidden parent
//! label is withheld without hiding the cluster row.
//!
//! Every case is `#[ignore]`, needs an owned PostgreSQL and Redis fixture, and
//! assumes the documented backend suite command (`--test-threads=1`).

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
    let payload = serde_json::to_string(&body)?;
    let (status, bytes) = common::request_with_auth(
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
    let _: Value = serde_json::from_slice(&bytes)?;
    Ok(())
}

fn grant(user: Uuid, name: &str) -> Value {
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

fn resource_deny(user: Uuid, name: &str, resource: Uuid) -> Value {
    json!({
        "name": name,
        "effect": "deny",
        "actions": ["READ"],
        "resource_types": ["inventory"],
        "resources": [format!("inventory:{resource}")],
        "subjects": [format!("user:{user}")],
        "enabled": true
    })
}

async fn seed_site(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_site (id, custom_field_data, name, slug, status, facility, \
         description, physical_address, shipping_address, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, 'active', '', '', '', '', '')",
    )
    .bind(id)
    .bind(&name)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok((id, name))
}

async fn create_cluster_type(app: &Router, admin: &str) -> TestResult<String> {
    let name = format!("cluster-type-{}", unique_suffix());
    let payload = json!({"name": name, "slug": name}).to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        "/api/v1/inventory/cluster_types",
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if !status.is_success() {
        return Err(format!("cluster type create answered {status}").into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(value["id"].as_str().ok_or("cluster type id")?.to_owned())
}

async fn create_cluster(
    app: &Router,
    admin: &str,
    type_id: &str,
    name: &str,
    site_id: Option<Uuid>,
) -> TestResult<Uuid> {
    let payload = json!({
        "name": name,
        "cluster_type_id": type_id,
        "site_id": site_id.map(|id| id.to_string()),
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        "/api/v1/inventory/clusters",
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("cluster create answered {status}").into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Uuid::parse_str(value["id"].as_str().ok_or("cluster id")?)?)
}

async fn get_json(app: &Router, cookie: &str, path: &str) -> TestResult<Value> {
    let (status, bytes) =
        common::request_with_auth(app, "GET", path, None, Some(cookie), None).await?;
    if !status.is_success() {
        return Err(format!("{path} answered {status}").into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

async fn get_status(app: &Router, cookie: &str, path: &str) -> TestResult<StatusCode> {
    let (status, _) = common::request_with_auth(app, "GET", path, None, Some(cookie), None).await?;
    Ok(status)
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

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

/// A resource-scoped `Read` deny on one cluster hides it from the page, the
/// total, the search matches and the detail read, and the empty page past the
/// visible end still reports the filtered total.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cluster_read_deny_scopes_page_count_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_cluster_read", 8).await?;
    let pool = harness.state.db_pool.clone();
    let type_id = create_cluster_type(&harness.app, &harness.cookie).await?;
    let allowed = create_cluster(
        &harness.app,
        &harness.cookie,
        &type_id,
        "cluster-visible",
        None,
    )
    .await?;
    let denied = create_cluster(
        &harness.app,
        &harness.cookie,
        &type_id,
        "cluster-hidden",
        None,
    )
    .await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-cluster-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(user, "pip368 cluster read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        resource_deny(user, "pip368 cluster row deny", denied),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let page = get_json(
        &harness.app,
        &cookie,
        "/api/v1/inventory/clusters?limit=100",
    )
    .await?;
    assert_eq!(total(&page), 1, "one visible cluster of two");
    assert!(item_ids(&page).contains(&allowed.to_string()));
    assert!(!item_ids(&page).contains(&denied.to_string()));

    let searched = get_json(
        &harness.app,
        &cookie,
        "/api/v1/inventory/clusters?search=cluster-hidden&limit=100",
    )
    .await?;
    assert_eq!(total(&searched), 0, "hidden cluster must not match search");

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        "/api/v1/inventory/clusters?limit=1&offset=50",
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        1,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(
            &harness.app,
            &cookie,
            &format!("/api/v1/inventory/clusters/{denied}")
        )
        .await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(
            &harness.app,
            &cookie,
            &format!("/api/v1/inventory/clusters/{allowed}")
        )
        .await?,
        StatusCode::OK
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A hidden parent label is withheld from the projection while the cluster row
/// stays visible: the list keeps both rows and the filtered ordering does not
/// reveal the hidden site's name.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn hidden_site_label_does_not_hide_the_cluster() -> TestResult {
    let harness = isolated_app::harness("pip368_cluster_read", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (visible_site, visible_site_name) = seed_site(&pool, "pip368-cluster-site").await?;
    let (hidden_site, _) = seed_site(&pool, "pip368-cluster-site-hidden").await?;
    let type_id = create_cluster_type(&harness.app, &harness.cookie).await?;
    let visible_cluster = create_cluster(
        &harness.app,
        &harness.cookie,
        &type_id,
        "cluster-a",
        Some(visible_site),
    )
    .await?;
    let hidden_label_cluster = create_cluster(
        &harness.app,
        &harness.cookie,
        &type_id,
        "cluster-b",
        Some(hidden_site),
    )
    .await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-cluster-label").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(user, "pip368 cluster read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        resource_deny(user, "pip368 site label deny", hidden_site),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let page = get_json(
        &harness.app,
        &cookie,
        "/api/v1/inventory/clusters?limit=100",
    )
    .await?;
    assert_eq!(
        total(&page),
        2,
        "a hidden label must not hide a cluster row"
    );
    let item = |id: Uuid| {
        page["items"]
            .as_array()
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item["id"] == json!(id.to_string()))
                    .cloned()
            })
            .unwrap_or(Value::Null)
    };
    assert_eq!(
        item(visible_cluster)["site_name"],
        json!(visible_site_name),
        "a readable site label is projected"
    );
    assert!(
        item(hidden_label_cluster)["site_name"].is_null(),
        "a hidden site label is withheld"
    );

    isolated_app::shutdown(harness).await?;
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

/// A typed Inventory policy seeded directly because cluster scoping is coarse in
/// the current matrix, so `object_type`-discriminated authoring is rejected by
/// the public writer. The fixture is labelled for that reason and the policy
/// cache is bumped so the next request observes it.
async fn typed_cluster_policy(
    pool: &sqlx::PgPool,
    user: Uuid,
    name: &str,
    effect: &str,
    action: &str,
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
    .bind(json!({"attributes": {"object_type": "virtualization.cluster", "tenant_id": null}}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await
}

fn action_deny(user: Uuid, name: &str, action: &str, resource: Uuid) -> Value {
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

/// Conditional create: a typed tenant-level `CREATE` grant on the candidate row
/// is enough — no collection-wide Create preflight — and attaching a site the
/// caller cannot read denies the create with no persisted row.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cluster_create_is_conditional_and_ref_scoped() -> TestResult {
    let harness = isolated_app::harness("pip368_cluster_write", 8).await?;
    let pool = harness.state.db_pool.clone();
    let type_id = create_cluster_type(&harness.app, &harness.cookie).await?;
    let hidden_site = seed_site(&pool, "pip368-cluster-write-site").await?.0;
    let (user, username) = seed_restricted_user(&pool, "pip368-cluster-create").await?;
    typed_cluster_policy(
        &pool,
        user,
        "pip368 cluster conditional create",
        "allow",
        "CREATE",
    )
    .await?;
    // The mandatory cluster-type reference needs its own Read authority; this is
    // reference scope, never a collection-wide CREATE grant.
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(user, "pip368 cluster create reference read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        action_deny(user, "pip368 cluster site ref deny", "READ", hidden_site),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let payload = json!({"name": format!("cluster-conditional-{}", unique_suffix()), "cluster_type_id": type_id})
        .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        "/api/v1/inventory/clusters",
        Some(payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");

    let denied_payload = json!({
        "name": format!("cluster-ref-denied-{}", unique_suffix()),
        "cluster_type_id": type_id,
        "site_id": hidden_site.to_string(),
    });
    let denied_payload = denied_payload.to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        "/api/v1/inventory/clusters",
        Some(denied_payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "unreadable reference denial");
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM virtualization_cluster WHERE _site_id = $1")
            .bind(hidden_site)
            .fetch_one(&pool)
            .await?;
    assert_eq!(rows, 0, "a denied create must persist no row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the candidate/preimage row: a deny leaves
/// the stored row untouched, and a denied delete keeps it.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cluster_update_and_delete_denials_leave_the_row_unchanged() -> TestResult {
    let harness = isolated_app::harness("pip368_cluster_write", 8).await?;
    let pool = harness.state.db_pool.clone();
    let type_id = create_cluster_type(&harness.app, &harness.cookie).await?;
    let original_name = "cluster-write-original";
    let cluster =
        create_cluster(&harness.app, &harness.cookie, &type_id, original_name, None).await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-cluster-mutate").await?;
    typed_cluster_policy(&pool, user, "pip368 cluster update deny", "deny", "UPDATE").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        action_deny(user, "pip368 cluster delete deny", "DELETE", cluster),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let update = json!({"name": "cluster-write-renamed", "cluster_type_id": type_id}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("/api/v1/inventory/clusters/{cluster}"),
        Some(update.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let stored_name: String =
        sqlx::query_scalar("SELECT name FROM virtualization_cluster WHERE id = $1")
            .bind(cluster)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_name, original_name,
        "denied update must not change the row"
    );

    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("/api/v1/inventory/clusters/{cluster}"),
        None,
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let still_there: i64 =
        sqlx::query_scalar("SELECT count(*) FROM virtualization_cluster WHERE id = $1")
            .bind(cluster)
            .fetch_one(&pool)
            .await?;
    assert_eq!(still_there, 1, "denied delete must keep the row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Bulk is per item: an allowed candidate is created, a denied one reports an
/// item error and persists nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn bulk_create_is_per_item_authorized() -> TestResult {
    let harness = isolated_app::harness("pip368_cluster_write", 8).await?;
    let pool = harness.state.db_pool.clone();
    let type_id = create_cluster_type(&harness.app, &harness.cookie).await?;
    let hidden_site = seed_site(&pool, "pip368-cluster-bulk-site").await?.0;
    let (user, username) = seed_restricted_user(&pool, "pip368-cluster-bulk").await?;
    typed_cluster_policy(&pool, user, "pip368 cluster bulk create", "allow", "CREATE").await?;
    // Per-item create still needs Read on the mandatory cluster type, granted
    // separately from the item's own Write authority.
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(user, "pip368 cluster bulk reference read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        action_deny(user, "pip368 cluster bulk site deny", "READ", hidden_site),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let payload = json!({"items": [
        {"name": format!("cluster-bulk-allowed-{}", unique_suffix()), "cluster_type_id": type_id},
        {
            "name": format!("cluster-bulk-denied-{}", unique_suffix()),
            "cluster_type_id": type_id,
            "site_id": hidden_site.to_string(),
        },
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        "/api/v1/inventory/clusters/bulk",
        Some(payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["created"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["errors"].as_array().map(Vec::len), Some(1));
    let orphans: i64 =
        sqlx::query_scalar("SELECT count(*) FROM virtualization_cluster WHERE _site_id = $1")
            .bind(hidden_site)
            .fetch_one(&pool)
            .await?;
    assert_eq!(orphans, 0, "denied bulk item must persist nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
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

async fn seed_tenant(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO tenancy_tenant (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, '', '')",
    )
    .bind(id)
    .bind(&name)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A tenant-scoped typed `UPDATE` grant/deny seeded directly: cluster scoping is
/// coarse in the current matrix, so this shape is not publicly authorable. The
/// fixture is labelled for that reason; the matrix and token scopes are not
/// widened, and the policy cache is bumped so the next request observes it.
async fn typed_cluster_tenant_policy(
    pool: &sqlx::PgPool,
    user: Uuid,
    name: &str,
    effect: &str,
    tenant_id: Uuid,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) \
         VALUES ($1, $2, $3, '[\"UPDATE\"]'::jsonb, '[\"INVENTORY\"]'::jsonb, $4, $5, \
                 '[]'::jsonb, true)",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(effect)
    .bind(json!({"attributes": {
        "object_type": "virtualization.cluster",
        "tenant_id": tenant_id.to_string(),
    }}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await
}

/// Update is decided on BOTH the stored original row and the effective candidate:
/// a denied candidate is refused even when the original is allowed, an allowed
/// candidate is still refused when the original is not allowed, and a permitted
/// transition returns the stored row with its import-owned metadata intact.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cluster_update_tenant_transitions_use_original_and_effective_rows() -> TestResult {
    let harness = isolated_app::harness("pip368_cluster_write", 8).await?;
    let pool = harness.state.db_pool.clone();
    let type_id = create_cluster_type(&harness.app, &harness.cookie).await?;
    let original_tenant = seed_tenant(&pool, "pip368-cluster-tenant-orig").await?;
    let denied_tenant = seed_tenant(&pool, "pip368-cluster-tenant-denied").await?;
    let allowed_tenant = seed_tenant(&pool, "pip368-cluster-tenant-allowed").await?;
    let original_name = "cluster-tenant-original";
    let cluster =
        create_cluster(&harness.app, &harness.cookie, &type_id, original_name, None).await?;
    // Import/tagging-owned metadata written by its owners: a real tag row from
    // the canonical catalogue, referenced by its UUID string.
    let tag = seed_tag(&pool, "pip368-cluster-tag").await?;
    // Postgres stores microseconds; truncate so the preservation check is exact.
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    sqlx::query(
        "UPDATE virtualization_cluster \
         SET tenant_id = $2, tags = $3, custom_field_data = $4, external_id = $5, \
             piping_synced_at = $6 \
         WHERE id = $1",
    )
    .bind(cluster)
    .bind(original_tenant)
    .bind(vec![tag.to_string()])
    .bind(json!({"cluster_note": "kept"}))
    .bind(4242_i64)
    .bind(piping_synced_at)
    .execute(&pool)
    .await?;

    // Independent reference authority is granted separately, so a denied
    // effective image is never masked by a missing tenant Read.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-cluster-tenant-allow").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(allowed_user, "pip368 cluster tenant reference read"),
    )
    .await?;
    typed_cluster_tenant_policy(
        &pool,
        allowed_user,
        "pip368 cluster update original tenant",
        "allow",
        original_tenant,
    )
    .await?;
    typed_cluster_tenant_policy(
        &pool,
        allowed_user,
        "pip368 cluster update allowed tenant",
        "allow",
        allowed_tenant,
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;

    // Allowed original, denied candidate: refused, stored row unchanged.
    let denied_move = json!({
        "name": "cluster-tenant-denied-move",
        "cluster_type_id": type_id,
        "tenant_id": denied_tenant.to_string(),
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("/api/v1/inventory/clusters/{cluster}"),
        Some(denied_move.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "denied candidate status");
    let (stored_tenant, stored_name): (Uuid, String) =
        sqlx::query_as("SELECT tenant_id, name FROM virtualization_cluster WHERE id = $1")
            .bind(cluster)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_tenant, original_tenant,
        "denied update keeps the tenant"
    );
    assert_eq!(stored_name, original_name, "denied update keeps the name");

    // Allowed transition: permitted, and the response is the stored row.
    let allowed_move = json!({
        "name": "cluster-tenant-allowed-move",
        "cluster_type_id": type_id,
        "tenant_id": allowed_tenant.to_string(),
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("/api/v1/inventory/clusters/{cluster}"),
        Some(allowed_move.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "allowed transition status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["tenant_id"], json!(allowed_tenant.to_string()));
    assert_eq!(body["name"], json!("cluster-tenant-allowed-move"));
    let (stored_tenant, tags, custom_fields, external_id, stored_piping): (
        Uuid,
        Vec<String>,
        Value,
        Option<i64>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT tenant_id, tags, custom_field_data, external_id, piping_synced_at \
         FROM virtualization_cluster WHERE id = $1",
    )
    .bind(cluster)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored_tenant, allowed_tenant,
        "allowed transition persists the tenant"
    );
    assert_eq!(tags, vec![tag.to_string()], "tags preserved");
    assert_eq!(
        custom_fields["cluster_note"],
        json!("kept"),
        "custom fields preserved"
    );
    assert_eq!(external_id, Some(4242), "external metadata preserved");
    assert_eq!(
        stored_piping,
        Some(piping_synced_at),
        "piping watermark preserved"
    );
    if let Some(body_tags) = body.get("tags") {
        assert_eq!(
            body_tags,
            &json!([tag.to_string()]),
            "response carries stored tags"
        );
    }
    if let Some(body_external) = body.get("external_id") {
        assert_eq!(
            body_external,
            &json!(4242),
            "response carries stored external id"
        );
    }

    // Disallowed original, allowed candidate: still refused on the original row.
    let (blocked_user, blocked_username) =
        seed_restricted_user(&pool, "pip368-cluster-tenant-blocked").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(blocked_user, "pip368 cluster blocked reference read"),
    )
    .await?;
    typed_cluster_tenant_policy(
        &pool,
        blocked_user,
        "pip368 cluster update candidate only",
        "allow",
        denied_tenant,
    )
    .await?;
    let blocked_cookie = login(&harness.app, &blocked_username).await?;
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("/api/v1/inventory/clusters/{cluster}"),
        Some(denied_move.as_str()),
        Some(&blocked_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "original row denial status");
    let (stored_tenant, stored_name): (Uuid, String) =
        sqlx::query_as("SELECT tenant_id, name FROM virtualization_cluster WHERE id = $1")
            .bind(cluster)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_tenant, allowed_tenant,
        "denied update keeps the previously stored tenant"
    );
    assert_eq!(
        stored_name, "cluster-tenant-allowed-move",
        "denied update keeps the previously stored name"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
