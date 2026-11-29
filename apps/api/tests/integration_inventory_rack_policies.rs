//! PIP-368: rack reads are filtered by the caller's typed Inventory row
//! predicate, and each hydrated label (site, tenant, rack role, rack group) is
//! rendered only for a reference the caller may read. The rack row, its total
//! and every structural FK id stay visible while an unreadable reference's name
//! does not, and neither search nor sort can read a hidden name.
//!
//! The route mount is `/api/v1/inventory/racks`. Rack scoping is coarse in the
//! current policy matrix (`dcim.rack` declares no attribute keys), so the typed
//! fixtures below are seeded directly and labelled: this shape is not publicly
//! authorable and the matrix is unchanged.
//!
//! Rack writes are out of scope here: create/update/bulk/delete authorization and
//! their side effects stay as they are.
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

const RACKS: &str = "/api/v1/inventory/racks";
const SITES: &str = "/api/v1/inventory/sites";
const TENANTS: &str = "/api/v1/inventory/tenants";
const RACK_ROLES: &str = "/api/v1/inventory/rack_roles";
const RACK_GROUPS: &str = "/api/v1/inventory/rack-groups";
const RACK_TOKEN: &str = "dcim.rack";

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

fn read_deny(user: Uuid, name: &str, resource: Uuid) -> Value {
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

async fn bump_policy_cache() -> TestResult {
    let client = redis::Client::open(common::redis_url(Some(8))?)?;
    let mut connection = redis::aio::ConnectionManager::new(client).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut connection)
        .await?;
    Ok(())
}

/// A typed policy seeded directly. Rack scoping is coarse, so the public writer
/// rejects `object_type`-discriminated policies for it; the fixture is labelled
/// for that reason and the cache is bumped.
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

async fn create_json(app: &Router, admin: &str, path: &str, payload: Value) -> TestResult<Uuid> {
    let payload = payload.to_string();
    let (status, bytes) =
        common::request_with_auth(app, "POST", path, Some(payload.as_str()), Some(admin), None)
            .await?;
    if status != StatusCode::CREATED {
        let body = String::from_utf8_lossy(&bytes).to_string();
        return Err(format!("{path} answered {status}: {body}").into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Uuid::parse_str(value["id"].as_str().ok_or("id")?)?)
}

async fn create_site(app: &Router, admin: &str, name: &str) -> TestResult<Uuid> {
    create_json(app, admin, SITES, json!({ "name": name })).await
}

async fn create_tenant(app: &Router, admin: &str, name: &str) -> TestResult<Uuid> {
    create_json(app, admin, TENANTS, json!({ "name": name })).await
}

async fn create_rack_role(app: &Router, admin: &str, name: &str) -> TestResult<Uuid> {
    create_json(app, admin, RACK_ROLES, json!({ "name": name })).await
}

async fn create_rack_group(app: &Router, admin: &str, name: &str) -> TestResult<Uuid> {
    create_json(
        app,
        admin,
        RACK_GROUPS,
        json!({ "name": name, "slug": name }),
    )
    .await
}

async fn create_rack(
    app: &Router,
    admin: &str,
    name: &str,
    site: Uuid,
    tenant: Option<Uuid>,
    rack_role: Option<Uuid>,
    group: Option<Uuid>,
) -> TestResult<Uuid> {
    let payload = json!({
        "name": name,
        "site_id": site.to_string(),
        "tenant_id": tenant.map(|id| id.to_string()),
        "rack_role_id": rack_role.map(|id| id.to_string()),
        "group_id": group,
    });
    create_json(app, admin, RACKS, payload).await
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

/// A resource-scoped rack deny hides that row from the page, its total, search,
/// the empty page and detail; a typed READ allow admits the whole class without a
/// coarse collection read, another class's grant admits no rack, and no
/// applicable grant is refused instead of answering an empty page.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_read_scope_scopes_page_search_count_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_read", 8).await?;
    let pool = harness.state.db_pool.clone();
    let site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("rack-site-{}", unique_suffix()),
    )
    .await?;
    let visible = create_rack(
        &harness.app,
        &harness.cookie,
        &format!("rack-visible-{}", unique_suffix()),
        site,
        None,
        None,
        None,
    )
    .await?;
    let denied = create_rack(
        &harness.app,
        &harness.cookie,
        &format!("rack-denied-{}", unique_suffix()),
        site,
        None,
        None,
        None,
    )
    .await?;
    let denied_name: String = sqlx::query_scalar("SELECT name FROM dcim_rack WHERE id = $1")
        .bind(denied)
        .fetch_one(&pool)
        .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-rack-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 rack read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_deny(user, "pip368 rack row deny", denied),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // The migrated database may ship factory-default racks, so the visible total
    // is the stored row count minus this test's denied row.
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_rack")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{RACKS}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored rack except the denied row is visible"
    );
    assert!(item_ids(&page).contains(&visible.to_string()));
    assert!(!item_ids(&page).contains(&denied.to_string()));
    // A coarse Inventory read keeps the hydrated labels of a readable reference.
    let visible_item = item(&page, visible);
    assert_eq!(
        visible_item["site_id"],
        json!(site.to_string()),
        "the structural site id is present"
    );
    assert!(
        visible_item["site_name"].is_string(),
        "a readable site keeps its label"
    );

    let searched_denied = get_json(
        &harness.app,
        &cookie,
        &format!("{RACKS}?search={denied_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&searched_denied),
        0,
        "a denied rack must not match search"
    );

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{RACKS}?limit=1&offset=100"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{RACKS}/{denied}")).await?,
        StatusCode::NOT_FOUND,
        "a denied rack reads as missing"
    );
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{RACKS}/{visible}")).await?,
        StatusCode::OK
    );

    // Class scope: a typed READ allow for this object_type, with no coarse
    // Inventory read, admits every rack.
    let (class_user, class_username) = seed_restricted_user(&pool, "pip368-rack-class").await?;
    typed_policy(
        &pool,
        class_user,
        "pip368 rack class read",
        "allow",
        "READ",
        RACK_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = get_json(&harness.app, &class_cookie, &format!("{RACKS}?limit=100")).await?;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );

    // Class mismatch: a typed READ allow for another class admits no rack.
    let (other_user, other_username) = seed_restricted_user(&pool, "pip368-rack-other").await?;
    typed_policy(
        &pool,
        other_user,
        "pip368 rack other class read",
        "allow",
        "READ",
        "dcim.site",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = get_json(&harness.app, &other_cookie, &format!("{RACKS}?limit=100")).await?;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no rack"
    );
    assert!(item_ids(&other_page).is_empty());

    // No applicable grant at all is refused, not rendered as an empty page.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-rack-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    assert_eq!(
        get_status(&harness.app, &none_cookie, RACKS).await?,
        StatusCode::FORBIDDEN,
        "a collection without an Inventory read grant is refused"
    );
    assert_eq!(
        get_status(&harness.app, &none_cookie, &format!("{RACKS}/{visible}")).await?,
        StatusCode::FORBIDDEN,
        "a detail without an Inventory read grant does not confirm the row"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A rack stays visible with every structural FK id while a reference the caller
/// may not read contributes no name; search and sort read the projected label
/// aliases, so neither can match or order by a hidden name.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_collection_hides_unreadable_labels_and_keeps_structural_ids() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_labels", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let site_visible = create_site(
        &harness.app,
        &harness.cookie,
        &format!("rack-site-visible-{suffix}"),
    )
    .await?;
    let site_hidden = create_site(
        &harness.app,
        &harness.cookie,
        &format!("rack-site-hidden-{suffix}"),
    )
    .await?;
    let tenant_visible = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("rack-tenant-visible-{suffix}"),
    )
    .await?;
    let tenant_hidden = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("rack-tenant-hidden-{suffix}"),
    )
    .await?;
    let role_visible = create_rack_role(
        &harness.app,
        &harness.cookie,
        &format!("rack-role-visible-{suffix}"),
    )
    .await?;
    let role_hidden = create_rack_role(
        &harness.app,
        &harness.cookie,
        &format!("rack-role-hidden-{suffix}"),
    )
    .await?;
    let group_visible = create_rack_group(
        &harness.app,
        &harness.cookie,
        &format!("rack-group-visible-{suffix}"),
    )
    .await?;
    let group_hidden = create_rack_group(
        &harness.app,
        &harness.cookie,
        &format!("rack-group-hidden-{suffix}"),
    )
    .await?;

    let readable = create_rack(
        &harness.app,
        &harness.cookie,
        &format!("rack-readable-{suffix}"),
        site_visible,
        Some(tenant_visible),
        Some(role_visible),
        Some(group_visible),
    )
    .await?;
    let labelled_hidden = create_rack(
        &harness.app,
        &harness.cookie,
        &format!("rack-hidden-labels-{suffix}"),
        site_hidden,
        Some(tenant_hidden),
        Some(role_hidden),
        Some(group_hidden),
    )
    .await?;

    // Real DB anchors: the hidden-label rack keeps its stored references.
    let stored: (Uuid, Option<Uuid>, Option<Uuid>, Option<Uuid>) =
        sqlx::query_as("SELECT site_id, tenant_id, role_id, group_id FROM dcim_rack WHERE id = $1")
            .bind(labelled_hidden)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored,
        (
            site_hidden,
            Some(tenant_hidden),
            Some(role_hidden),
            Some(group_hidden)
        )
    );

    let hidden_site_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id = $1")
        .bind(site_hidden)
        .fetch_one(&pool)
        .await?;
    let visible_site_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id = $1")
        .bind(site_visible)
        .fetch_one(&pool)
        .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-rack-labels").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 rack label read"),
    )
    .await?;
    for (name, resource) in [
        ("pip368 rack hidden site", site_hidden),
        ("pip368 rack hidden tenant", tenant_hidden),
        ("pip368 rack hidden role", role_hidden),
        ("pip368 rack hidden group", group_hidden),
    ] {
        create_policy(
            &harness.app,
            &harness.cookie,
            read_deny(user, name, resource),
        )
        .await?;
    }
    let cookie = login(&harness.app, &username).await?;

    let page = get_json(&harness.app, &cookie, &format!("{RACKS}?limit=100")).await?;
    assert!(
        item_ids(&page).contains(&readable.to_string()),
        "the readable rack is listed"
    );
    assert!(
        item_ids(&page).contains(&labelled_hidden.to_string()),
        "an unreadable reference never hides the rack row"
    );

    let readable_item = item(&page, readable);
    assert_eq!(readable_item["site_name"], json!(visible_site_name));
    assert!(readable_item["tenant_name"].is_string());
    assert!(readable_item["rack_role_name"].is_string());
    assert!(readable_item["group_name"].is_string());

    let hidden_item = item(&page, labelled_hidden);
    assert!(
        hidden_item["site_name"].is_null(),
        "an unreadable site contributes no label"
    );
    assert!(
        hidden_item["tenant_name"].is_null(),
        "an unreadable tenant contributes no label"
    );
    assert!(
        hidden_item["rack_role_name"].is_null(),
        "an unreadable rack role contributes no label"
    );
    assert!(
        hidden_item["group_name"].is_null(),
        "an unreadable rack group contributes no label"
    );
    assert_eq!(hidden_item["site_id"], json!(site_hidden.to_string()));
    assert_eq!(
        hidden_item["tenant_id"],
        json!(tenant_hidden.to_string()),
        "the structural tenant id stays visible"
    );
    assert_eq!(
        hidden_item["rack_role_id"],
        json!(role_hidden.to_string()),
        "the structural rack role id stays visible"
    );
    assert_eq!(
        hidden_item["group_id"],
        json!(group_hidden.to_string()),
        "the structural group id stays visible"
    );

    // Search reads the projected alias: a hidden name cannot be used to find the
    // rack that stores it, and a readable name still finds its rack.
    let searched_hidden = get_json(
        &harness.app,
        &cookie,
        &format!("{RACKS}?search={hidden_site_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&searched_hidden),
        0,
        "a hidden label must not match search"
    );
    let searched_visible = get_json(
        &harness.app,
        &cookie,
        &format!("{RACKS}?search={visible_site_name}&limit=100"),
    )
    .await?;
    assert!(
        item_ids(&searched_visible).contains(&readable.to_string()),
        "a readable label still matches search"
    );

    // Sorting by the label uses the scoped output column. Postgres sorts NULLs
    // last ascending, so the row with the hidden site is the last of the two.
    let sorted = get_json(
        &harness.app,
        &cookie,
        &format!("{RACKS}?site_id={site_visible},{site_hidden}&sort=site&order=asc&limit=100"),
    )
    .await?;
    assert_eq!(total(&sorted), 2, "the site filter selects both racks");
    let sorted_items = sorted["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(sorted_items.len(), 2, "safe sort returns both rows");
    assert_eq!(
        sorted_items[0]["id"],
        json!(readable.to_string()),
        "the readable label sorts before the hidden one"
    );
    assert!(
        sorted_items[1]["site_name"].is_null(),
        "the scoped sort never renders the unreadable label"
    );
    assert_eq!(
        sorted_items[1]["site_id"],
        json!(site_hidden.to_string()),
        "the sorted hidden row keeps its structural site id"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The hydrated site label is compiled from `dcim.site`'s declared facets, not
/// from an empty facet set: a public Site READ policy constrained to the declared
/// `tenant_id` facet must render exactly the sites it admits, so the label and
/// `GET /inventory/sites/{id}` agree. A rack the caller may read keeps its row
/// and structural site id either way.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_site_label_respects_declared_facet_policy() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_facet", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let tenant_allowed = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("rack-facet-tenant-allowed-{suffix}"),
    )
    .await?;
    let tenant_blocked = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("rack-facet-tenant-blocked-{suffix}"),
    )
    .await?;
    let site_allowed = create_json(
        &harness.app,
        &harness.cookie,
        SITES,
        json!({
            "name": format!("rack-facet-site-allowed-{suffix}"),
            "tenant_id": tenant_allowed.to_string(),
        }),
    )
    .await?;
    let site_blocked = create_json(
        &harness.app,
        &harness.cookie,
        SITES,
        json!({
            "name": format!("rack-facet-site-blocked-{suffix}"),
            "tenant_id": tenant_blocked.to_string(),
        }),
    )
    .await?;
    // DB anchors: the two sites really carry the two different declared values.
    let stored: (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT (SELECT tenant_id FROM dcim_site WHERE id = $1), \
                (SELECT tenant_id FROM dcim_site WHERE id = $2)",
    )
    .bind(site_allowed)
    .bind(site_blocked)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, (Some(tenant_allowed), Some(tenant_blocked)));
    let site_allowed_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id = $1")
        .bind(site_allowed)
        .fetch_one(&pool)
        .await?;

    let rack_allowed = create_rack(
        &harness.app,
        &harness.cookie,
        &format!("rack-facet-allowed-{suffix}"),
        site_allowed,
        None,
        None,
        None,
    )
    .await?;
    let rack_blocked = create_rack(
        &harness.app,
        &harness.cookie,
        &format!("rack-facet-blocked-{suffix}"),
        site_blocked,
        None,
        None,
        None,
    )
    .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-rack-facet").await?;
    // Independent rack resource read: exactly these two racks and no other
    // Inventory row, so nothing broad could render the site labels.
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": format!("pip368 rack facet row read {suffix}"),
            "effect": "allow",
            "actions": ["READ"],
            "resource_types": ["inventory"],
            "resources": [
                format!("inventory:{rack_allowed}"),
                format!("inventory:{rack_blocked}"),
            ],
            "subjects": [format!("user:{user}")],
            "enabled": true
        }),
    )
    .await?;
    // Public-authorable Site READ limited to the declared `tenant_id` facet.
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": format!("pip368 rack facet site read {suffix}"),
            "effect": "allow",
            "actions": ["READ"],
            "resource_types": ["inventory"],
            "resources": ["*"],
            "constraints": {"attributes": {
                "object_type": "dcim.site",
                "tenant_id": tenant_allowed.to_string(),
            }},
            "subjects": [format!("user:{user}")],
            "enabled": true
        }),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let page = get_json(&harness.app, &cookie, &format!("{RACKS}?limit=100")).await?;
    assert_eq!(total(&page), 2, "both rack resource grants are listed");
    let allowed_item = item(&page, rack_allowed);
    assert_eq!(
        allowed_item["site_name"],
        json!(site_allowed_name),
        "the label of a site the facet policy admits is rendered"
    );
    let blocked_item = item(&page, rack_blocked);
    assert!(
        blocked_item["site_name"].is_null(),
        "the label of a site the facet policy excludes is withheld"
    );
    assert_eq!(allowed_item["site_id"], json!(site_allowed.to_string()));
    assert_eq!(
        blocked_item["site_id"],
        json!(site_blocked.to_string()),
        "the excluded site stays structural on the rack row"
    );

    // Site GET parity: the label state matches what the same policy admits on the
    // sites endpoint, so a wrongly compiled label cannot hide behind a missing
    // right.
    let allowed_site = get_json(&harness.app, &cookie, &format!("{SITES}/{site_allowed}")).await?;
    assert_eq!(allowed_site["id"], json!(site_allowed.to_string()));
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{SITES}/{site_blocked}")).await?,
        StatusCode::NOT_FOUND,
        "the facet policy excludes the other site on its own route"
    );

    // Deny control on the same declared facet: the label follows the deny and the
    // rack rows stay listed.
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": format!("pip368 rack facet site deny {suffix}"),
            "effect": "deny",
            "actions": ["READ"],
            "resource_types": ["inventory"],
            "resources": ["*"],
            "constraints": {"attributes": {
                "object_type": "dcim.site",
                "tenant_id": tenant_allowed.to_string(),
            }},
            "subjects": [format!("user:{user}")],
            "enabled": true
        }),
    )
    .await?;
    bump_policy_cache().await?;
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{SITES}/{site_allowed}")).await?,
        StatusCode::NOT_FOUND,
        "the facet deny removes the site from its own route"
    );
    let denied_page = get_json(&harness.app, &cookie, &format!("{RACKS}?limit=100")).await?;
    assert_eq!(
        total(&denied_page),
        2,
        "the rack rows are not scoped by sites"
    );
    assert!(
        item(&denied_page, rack_allowed)["site_name"].is_null(),
        "the denied facility label is withheld"
    );
    assert_eq!(
        item(&denied_page, rack_allowed)["site_id"],
        json!(site_allowed.to_string()),
        "the rack keeps its structural site id after the deny"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Rack writers. Object decisions use the closed `dcim.rack` projection, so the
// policies below are seeded directly (the public policy writer refuses an
// `object_type`-discriminated constraint for a coarse type) and every referenced
// row is a real row created through the public API or the schema's own writer.
// ---------------------------------------------------------------------------

const MANUFACTURERS: &str = "/api/v1/inventory/manufacturers";
const RACK_TYPES: &str = "/api/v1/inventory/rack_types";

fn rack_object_constraints() -> Value {
    json!({ "attributes": { "object_type": RACK_TOKEN } })
}

async fn seed_policy(
    pool: &sqlx::PgPool,
    user: Uuid,
    name: &str,
    effect: &str,
    action: &str,
    resource_types: &str,
    resources: &[String],
    constraints: Option<Value>,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, true)",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(effect)
    .bind(json!([action]))
    .bind(json!([resource_types]))
    .bind(constraints)
    .bind(json!([format!("user:{user}")]))
    .bind(json!(resources))
    .execute(pool)
    .await?;
    bump_policy_cache().await
}

async fn disable_policy(pool: &sqlx::PgPool, name: &str) -> TestResult {
    sqlx::query("UPDATE rbac_policy SET enabled = false WHERE name = $1")
        .bind(name)
        .execute(pool)
        .await?;
    bump_policy_cache().await
}

async fn send(
    app: &Router,
    cookie: &str,
    method: &str,
    path: &str,
    payload: Option<Value>,
) -> TestResult<(StatusCode, Value)> {
    let body = payload.map(|value| value.to_string());
    let (status, bytes) =
        common::request_with_auth(app, method, path, body.as_deref(), Some(cookie), None).await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    Ok((status, value))
}

/// The stored row's payload-adjacent and non-payload columns, so a write can be
/// proven to leave the latter alone.
#[derive(Debug, Clone)]
struct StoredRack {
    cooling_capability: Option<String>,
    cooling_capacity: Option<f64>,
    custom_field_data: Value,
    group_id: Option<Uuid>,
    location_id: Option<Uuid>,
    name: String,
    owner_id: Option<Uuid>,
    rack_type_id: Option<Uuid>,
    role_id: Option<Uuid>,
    site_id: Uuid,
    /// `dcim_rack.tags` is `text[]`, exactly as the repository record types it.
    tags: Vec<String>,
    tenant_id: Option<Uuid>,
}

async fn stored_rack(pool: &sqlx::PgPool, id: Uuid) -> TestResult<Option<StoredRack>> {
    use sqlx::Row;
    let row = sqlx::query(
        "SELECT name, site_id, tenant_id, role_id, group_id, location_id, rack_type_id, \
         owner_id, tags, custom_field_data, cooling_capability, \
         cooling_capacity::float8 AS cooling_capacity \
         FROM dcim_rack WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        Ok::<StoredRack, Box<dyn std::error::Error + Send + Sync>>(StoredRack {
            cooling_capability: row.try_get("cooling_capability")?,
            cooling_capacity: row.try_get("cooling_capacity")?,
            custom_field_data: row.try_get("custom_field_data")?,
            group_id: row.try_get("group_id")?,
            location_id: row.try_get("location_id")?,
            name: row.try_get("name")?,
            owner_id: row.try_get("owner_id")?,
            rack_type_id: row.try_get("rack_type_id")?,
            role_id: row.try_get("role_id")?,
            site_id: row.try_get("site_id")?,
            tags: row.try_get("tags")?,
            tenant_id: row.try_get("tenant_id")?,
        })
    })
    .transpose()
}

async fn rack_count_by_name(pool: &sqlx::PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM dcim_rack WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

/// One real tag row, so the rack's `tags` array references a canonical id
/// instead of a fabricated UUID.
async fn seed_tag(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let slug = format!("{prefix}-tag-{}", unique_suffix());
    sqlx::query("INSERT INTO inventory_tag (id, name, slug) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(&slug)
        .bind(&slug)
        .execute(pool)
        .await?;
    Ok(id)
}

/// A create is an object `Create` of `dcim.rack` plus its own `Read` of every
/// reference it attaches: the coarse collection grant alone is not enough, an
/// unreadable site is refused without a row, and the same payload succeeds once
/// the independent object `Create` exists.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_write_create_requires_object_create_and_reference_read() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_write_create", 8).await?;
    let pool = harness.state.db_pool.clone();
    let site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("rack-w-site-{}", unique_suffix()),
    )
    .await?;
    let blocked_site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("rack-w-blocked-site-{}", unique_suffix()),
    )
    .await?;
    let tenant = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("rack-w-tenant-{}", unique_suffix()),
    )
    .await?;
    let role = create_rack_role(
        &harness.app,
        &harness.cookie,
        &format!("rack-w-role-{}", unique_suffix()),
    )
    .await?;
    let group = create_rack_group(
        &harness.app,
        &harness.cookie,
        &format!("rack-w-group-{}", unique_suffix()),
    )
    .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-rack-write-create").await?;
    seed_policy(
        &pool,
        user,
        "rack w create collection read",
        "allow",
        "READ",
        "INVENTORY",
        &["*".to_string()],
        None,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // Collection Read only: no object Create exists, so nothing is written.
    let refused_name = format!("rack-w-refused-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        RACKS,
        Some(json!({ "name": refused_name, "site_id": site.to_string() })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        rack_count_by_name(&pool, &refused_name).await?,
        0,
        "a refused create persists no row"
    );

    // The independent object Create allowance authorizes the same row, and the
    // references it attaches are readable.
    seed_policy(
        &pool,
        user,
        "rack w create object",
        "allow",
        "CREATE",
        "INVENTORY",
        &["*".to_string()],
        Some(rack_object_constraints()),
    )
    .await?;
    let created_name = format!("rack-w-created-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        RACKS,
        Some(json!({
            "name": created_name,
            "site_id": site.to_string(),
            "tenant_id": tenant.to_string(),
            "rack_role_id": role.to_string(),
            "group_id": group,
            "cooling_capability": "air-only",
            "cooling_capacity": 4.5
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let created = Uuid::parse_str(body["id"].as_str().ok_or("created id")?)?;
    let stored = stored_rack(&pool, created).await?.ok_or("created row")?;
    assert_eq!(stored.site_id, site);
    assert_eq!(stored.tenant_id, Some(tenant));
    assert_eq!(stored.role_id, Some(role));
    assert_eq!(stored.group_id, Some(group));
    assert_eq!(stored.cooling_capability.as_deref(), Some("air-only"));
    assert_eq!(stored.cooling_capacity, Some(4.5));

    // A site the caller cannot read refuses the create and leaves no row.
    seed_policy(
        &pool,
        user,
        "rack w blocked site deny",
        "deny",
        "READ",
        "INVENTORY",
        &[format!("inventory:{blocked_site}")],
        None,
    )
    .await?;
    let hidden_name = format!("rack-w-hidden-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        RACKS,
        Some(json!({ "name": hidden_name, "site_id": blocked_site.to_string() })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(rack_count_by_name(&pool, &hidden_name).await?, 0);

    // Positive control: the readable site still creates while that deny stands.
    let control_name = format!("rack-w-control-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        RACKS,
        Some(json!({ "name": control_name, "site_id": site.to_string() })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and Delete are per-action object decisions, refusals leave the row
/// byte-identical, and the payload's own columns are the only ones the statement
/// touches: tags, the rack type, the location, the owner and the custom fields
/// survive, the merged cooling state is validated under the row lock, and an
/// unauthorized caller is refused before that guard can answer 400.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_write_update_and_delete_are_mutation_only() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_write_update", 8).await?;
    let pool = harness.state.db_pool.clone();
    let site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("rack-u-site-{}", unique_suffix()),
    )
    .await?;
    let other_site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("rack-u-site2-{}", unique_suffix()),
    )
    .await?;
    let manufacturer_suffix = unique_suffix();
    let manufacturer = create_json(
        &harness.app,
        &harness.cookie,
        MANUFACTURERS,
        json!({
            "name": format!("rack-u-mfr-{manufacturer_suffix}"),
            "slug": format!("rack-u-mfr-{manufacturer_suffix}")
        }),
    )
    .await?;
    let rack_type = create_json(
        &harness.app,
        &harness.cookie,
        RACK_TYPES,
        json!({
            "manufacturer_id": manufacturer.to_string(),
            "model": format!("rack-u-model-{}", unique_suffix()),
            "slug": format!("rack-u-type-{}", unique_suffix())
        }),
    )
    .await?;
    let rack = create_rack(
        &harness.app,
        &harness.cookie,
        &format!("rack-u-{}", unique_suffix()),
        site,
        None,
        None,
        None,
    )
    .await?;

    // Real metadata this REST payload cannot express.
    let tag = seed_tag(&pool, "pip368-rack-update").await?;
    sqlx::query(
        "UPDATE dcim_rack SET tags = ARRAY[$2::text], rack_type_id = $3, \
         custom_field_data = '{\"legacy\":\"keep\"}'::jsonb WHERE id = $1",
    )
    .bind(rack)
    .bind(tag.to_string())
    .bind(rack_type)
    .execute(&pool)
    .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-rack-write-update").await?;
    seed_policy(
        &pool,
        user,
        "rack u collection read",
        "allow",
        "READ",
        "INVENTORY",
        &["*".to_string()],
        None,
    )
    .await?;
    seed_policy(
        &pool,
        user,
        "rack u object update",
        "allow",
        "UPDATE",
        "INVENTORY",
        &["*".to_string()],
        Some(rack_object_constraints()),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // The payload's own column changes; everything the payload cannot express
    // survives, and an omitted cooling field keeps its stored value.
    let renamed = format!("rack-u-renamed-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{RACKS}/{rack}"),
        Some(json!({ "name": renamed })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored = stored_rack(&pool, rack).await?.ok_or("stored rack")?;
    assert_eq!(stored.name, renamed);
    assert_eq!(
        stored.tags,
        vec![tag.to_string()],
        "tags survive the payload write"
    );
    assert_eq!(stored.rack_type_id, Some(rack_type), "rack type survives");
    assert_eq!(stored.location_id, None);
    assert!(stored.owner_id.is_none());
    assert_eq!(
        stored.custom_field_data,
        json!({ "legacy": "keep" }),
        "stored custom fields survive"
    );

    // An explicit null clears the field; the sibling capacity keeps its value.
    sqlx::query(
        "UPDATE dcim_rack SET cooling_capability = 'air-only', cooling_capacity = 7.5 WHERE id = $1",
    )
    .bind(rack)
    .execute(&pool)
    .await?;
    let (status, body) = send(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{RACKS}/{rack}"),
        Some(json!({ "cooling_capability": null })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored = stored_rack(&pool, rack).await?.ok_or("stored rack")?;
    assert!(stored.cooling_capability.is_none(), "null clears it");
    assert_eq!(stored.cooling_capacity, Some(7.5), "omitted capacity stays");

    // A stored cooling state the codec rejects is only reachable under the lock.
    // The database check constraint is dropped on this isolated fixture so the
    // stored preimage can hold a value the product's codec refuses.
    sqlx::query(
        "DO $$DECLARE target record; \
         BEGIN \
             FOR target IN \
                 SELECT conname FROM pg_constraint \
                 WHERE conrelid = 'dcim_rack'::regclass AND contype = 'c' \
                   AND pg_get_constraintdef(oid) ILIKE '%cooling_capability%' \
             LOOP \
                 EXECUTE format('ALTER TABLE dcim_rack DROP CONSTRAINT %I', target.conname); \
             END LOOP; \
         END$$",
    )
    .execute(&pool)
    .await?;
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_constraint \
         WHERE conrelid = 'dcim_rack'::regclass AND contype = 'c' \
           AND pg_get_constraintdef(oid) ILIKE '%cooling_capability%'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(remaining, 0, "the fixture can now store a refused value");
    sqlx::query("UPDATE dcim_rack SET cooling_capability = 'legacy-bogus' WHERE id = $1")
        .bind(rack)
        .execute(&pool)
        .await?;
    let guarded_name = format!("rack-u-guarded-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{RACKS}/{rack}"),
        Some(json!({ "name": guarded_name })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the effective merged state is invalid: {body}"
    );
    assert_ne!(
        stored_rack(&pool, rack).await?.ok_or("stored rack")?.name,
        guarded_name
    );

    // The object deny is answered before that stored-state guard.
    seed_policy(
        &pool,
        user,
        "rack u object update deny",
        "deny",
        "UPDATE",
        "INVENTORY",
        &["*".to_string()],
        Some(rack_object_constraints()),
    )
    .await?;
    let denied_name = format!("rack-u-denied-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{RACKS}/{rack}"),
        Some(json!({ "name": denied_name })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Update decision: {body}");
    disable_policy(&pool, "rack u object update deny").await?;
    // Repair the stored bytes so the reference moves below are decided on a
    // valid effective cooling state.
    sqlx::query("UPDATE dcim_rack SET cooling_capability = 'air-only' WHERE id = $1")
        .bind(rack)
        .execute(&pool)
        .await?;

    // A changed reference needs its own Read; an unreadable site is refused and
    // the stored site survives, while the readable site moves.
    seed_policy(
        &pool,
        user,
        "rack u other site deny",
        "deny",
        "READ",
        "INVENTORY",
        &[format!("inventory:{other_site}")],
        None,
    )
    .await?;
    let (status, body) = send(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{RACKS}/{rack}"),
        Some(json!({ "site_id": other_site.to_string() })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        stored_rack(&pool, rack)
            .await?
            .ok_or("stored rack")?
            .site_id,
        site,
        "the refused move leaves the stored reference"
    );
    let (status, body) = send(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{RACKS}/{rack}"),
        Some(json!({ "site_id": site.to_string() })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged reference needs no new Read: {body}"
    );
    disable_policy(&pool, "rack u other site deny").await?;
    let (status, body) = send(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{RACKS}/{rack}"),
        Some(json!({ "site_id": other_site.to_string(), "name": renamed })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the allowed move commits: {body}");
    assert_eq!(
        stored_rack(&pool, rack)
            .await?
            .ok_or("stored rack")?
            .site_id,
        other_site
    );

    // Delete without its own decision is refused and keeps the row.
    let (status, body) = send(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{RACKS}/{rack}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(stored_rack(&pool, rack).await?.is_some());

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A bulk create decides every candidate and every actual reference before the
/// first insert: one unreadable reference rolls the whole batch back, while
/// conflicts and invalid per-item cooling keep their per-item error contract.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_write_bulk_create_is_atomic_and_keeps_conflict_contract() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_write_bulk", 8).await?;
    let pool = harness.state.db_pool.clone();
    let site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("rack-b-site-{}", unique_suffix()),
    )
    .await?;
    let blocked_site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("rack-b-blocked-{}", unique_suffix()),
    )
    .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-rack-write-bulk").await?;
    seed_policy(
        &pool,
        user,
        "rack b collection read",
        "allow",
        "READ",
        "INVENTORY",
        &["*".to_string()],
        None,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let refused = format!("rack-b-refused-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        &format!("{RACKS}/bulk"),
        Some(json!({ "items": [{ "name": refused, "site_id": site.to_string() }] })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(rack_count_by_name(&pool, &refused).await?, 0);

    seed_policy(
        &pool,
        user,
        "rack b object create",
        "allow",
        "CREATE",
        "INVENTORY",
        &["*".to_string()],
        Some(rack_object_constraints()),
    )
    .await?;
    seed_policy(
        &pool,
        user,
        "rack b blocked site deny",
        "deny",
        "READ",
        "INVENTORY",
        &[format!("inventory:{blocked_site}")],
        None,
    )
    .await?;
    let first = format!("rack-b-first-{}", unique_suffix());
    let second = format!("rack-b-second-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        &format!("{RACKS}/bulk"),
        Some(json!({ "items": [
            { "name": first, "site_id": site.to_string() },
            { "name": second, "site_id": blocked_site.to_string() }
        ] })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        rack_count_by_name(&pool, &first).await? + rack_count_by_name(&pool, &second).await?,
        0,
        "one refused reference rolls the whole batch back"
    );

    // Allowed references: both rows commit.
    disable_policy(&pool, "rack b blocked site deny").await?;
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        &format!("{RACKS}/bulk"),
        Some(json!({ "items": [
            { "name": first, "site_id": site.to_string() },
            { "name": second, "site_id": blocked_site.to_string() }
        ] })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"].as_array().map(Vec::len), Some(2), "{body}");
    assert_eq!(rack_count_by_name(&pool, &first).await?, 1);
    assert_eq!(rack_count_by_name(&pool, &second).await?, 1);

    // A SQL conflict stays a per-item error while the sibling row commits.
    let conflict_tag = format!("rack-b-asset-{}", unique_suffix());
    let conflict_first = format!("rack-b-conflict-a-{}", unique_suffix());
    let conflict_second = format!("rack-b-conflict-b-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        &format!("{RACKS}/bulk"),
        Some(json!({ "items": [
            { "name": conflict_first, "site_id": site.to_string(), "asset_tag": conflict_tag },
            { "name": conflict_second, "site_id": site.to_string(), "asset_tag": conflict_tag }
        ] })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body["errors"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(
        rack_count_by_name(&pool, &conflict_first).await?
            + rack_count_by_name(&pool, &conflict_second).await?,
        1,
        "the conflicting candidate inserted nothing"
    );

    // Invalid per-item cooling keeps the same partial-success shape.
    let cooling_ok = format!("rack-b-cooling-ok-{}", unique_suffix());
    let cooling_bad = format!("rack-b-cooling-bad-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        &format!("{RACKS}/bulk"),
        Some(json!({ "items": [
            { "name": cooling_ok, "site_id": site.to_string(), "cooling_capability": "hybrid" },
            { "name": cooling_bad, "site_id": site.to_string(), "cooling_capability": "legacy-bogus" }
        ] })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body["errors"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(rack_count_by_name(&pool, &cooling_bad).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A rack that still holds a device is hard-blocked: the device keeps its rack
/// pointer, the blocker is private without the canonical Device read ceiling, and
/// an empty rack deletes with 204.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_write_delete_blocks_on_device_and_projects_private_blocker() -> TestResult {
    let harness = isolated_app::harness("pip368_rack_write_delete", 8).await?;
    let pool = harness.state.db_pool.clone();
    let site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("rack-d-site-{}", unique_suffix()),
    )
    .await?;
    let occupied = create_rack(
        &harness.app,
        &harness.cookie,
        &format!("rack-d-occupied-{}", unique_suffix()),
        site,
        None,
        None,
        None,
    )
    .await?;
    let empty = create_rack(
        &harness.app,
        &harness.cookie,
        &format!("rack-d-empty-{}", unique_suffix()),
        site,
        None,
        None,
        None,
    )
    .await?;

    // A real device row (its own FK chain) attached to the rack.
    let (device, device_name) = common::seed_device(&pool, "pip368-rack-delete").await?;
    sqlx::query("UPDATE dcim_device SET rack_id = $2 WHERE id = $1")
        .bind(device)
        .bind(occupied)
        .execute(&pool)
        .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-rack-write-delete").await?;
    seed_policy(
        &pool,
        user,
        "rack d collection read",
        "allow",
        "READ",
        "INVENTORY",
        &["*".to_string()],
        None,
    )
    .await?;
    seed_policy(
        &pool,
        user,
        "rack d object delete",
        "allow",
        "DELETE",
        "INVENTORY",
        &["*".to_string()],
        Some(rack_object_constraints()),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // No `Read × CONNECTION_TARGET`: the device blocker is private.
    let (status, body) = send(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{RACKS}/{occupied}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let rendered = body.to_string();
    assert!(
        !rendered.contains(&device.to_string()) && !rendered.contains(&device_name),
        "the hidden device blocker leaks no pointer or name: {rendered}"
    );
    assert!(
        !rendered.contains("dcim_device"),
        "the hidden blocker class stays private: {rendered}"
    );
    assert!(stored_rack(&pool, occupied).await?.is_some());
    let rack_pointer: Option<Uuid> =
        sqlx::query_scalar("SELECT rack_id FROM dcim_device WHERE id = $1")
            .bind(device)
            .fetch_one(&pool)
            .await?;
    assert_eq!(rack_pointer, Some(occupied), "the device is not detached");

    // The canonical Device read ceiling (Inventory + connection target) makes
    // the same blocker detailed; the rack and the device still survive.
    seed_policy(
        &pool,
        user,
        "rack d connection read",
        "allow",
        "READ",
        "CONNECTION_TARGET",
        &["*".to_string()],
        None,
    )
    .await?;
    let (status, body) = send(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{RACKS}/{occupied}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let rendered = body.to_string();
    assert!(
        rendered.contains("dcim_device") && rendered.contains(&device.to_string()),
        "a readable blocker is named: {rendered}"
    );
    assert!(stored_rack(&pool, occupied).await?.is_some());
    let rack_pointer: Option<Uuid> =
        sqlx::query_scalar("SELECT rack_id FROM dcim_device WHERE id = $1")
            .bind(device)
            .fetch_one(&pool)
            .await?;
    assert_eq!(rack_pointer, Some(occupied));

    // An empty rack deletes with 204.
    let (status, body) = send(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{RACKS}/{empty}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(stored_rack(&pool, empty).await?.is_none());

    isolated_app::shutdown(harness).await?;
    Ok(())
}
