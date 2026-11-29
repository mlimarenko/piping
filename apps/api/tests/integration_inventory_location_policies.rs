//! PIP-368: location reads are filtered by the caller's typed Inventory row
//! predicate, and each hydrated label (site, parent location, tenant) is rendered
//! only for a reference the caller may read. The location row, its total and every
//! structural FK id stay visible while an unreadable reference's name does not, and
//! neither search nor sort can read a hidden name.
//!
//! The route mount is `/api/v1/inventory/locations`. Location scoping is coarse in
//! the current policy matrix (`dcim.location` declares no attribute keys), so the
//! typed class/deny fixtures below are seeded directly and labelled: that shape is
//! not publicly authorable and the matrix is unchanged. The resource-scoped
//! fixtures use the public policy API.
//!
//! Location writes are out of scope here: create/update/bulk/delete
//! authorization, their reference checks and the missing parent-cycle guard stay as
//! they are.
//!
//! The last case is an internal repository contract, not a policy or topology
//! proof: no public endpoint projects `list_descendants` today.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use std::collections::HashSet;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::access_control::domain::VisibilityPredicate;
use piping_inventory_domain::inventory::infrastructure::persistence::{
    LocationRecord, LocationRepository,
};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const LOCATIONS: &str = "/api/v1/inventory/locations";
const SITES: &str = "/api/v1/inventory/sites";
const TENANTS: &str = "/api/v1/inventory/tenants";
const LOCATION_TOKEN: &str = "dcim.location";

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

/// A typed policy seeded directly. Location scoping is coarse, so the public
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

async fn bump_policy_cache() -> TestResult {
    let client = redis::Client::open(common::redis_url(Some(8))?)?;
    let mut connection = redis::aio::ConnectionManager::new(client).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut connection)
        .await?;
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

fn read_allow_resources(user: Uuid, name: &str, resources: &[Uuid]) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": ["READ"],
        "resource_types": ["inventory"],
        "resources": resources
            .iter()
            .map(|id| format!("inventory:{id}"))
            .collect::<Vec<_>>(),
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

async fn create_location(
    app: &Router,
    admin: &str,
    name: &str,
    site: Uuid,
    tenant: Option<Uuid>,
    parent: Option<Uuid>,
) -> TestResult<Uuid> {
    let payload = json!({
        "name": name,
        "site_id": site.to_string(),
        "tenant_id": tenant.map(|id| id.to_string()),
        "parent_id": parent.map(|id| id.to_string()),
    });
    create_json(app, admin, LOCATIONS, payload).await
}

async fn get_json(app: &Router, cookie: &str, path: &str) -> TestResult<Value> {
    let (status, bytes) =
        common::request_with_auth(app, "GET", path, None, Some(cookie), None).await?;
    if !status.is_success() {
        return Err(format!(
            "{path} answered {status}: {}",
            String::from_utf8_lossy(&bytes)
        )
        .into());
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

fn record_ids(rows: &[LocationRecord]) -> HashSet<Uuid> {
    rows.iter().map(|row| row.id).collect()
}

/// A resource-scoped public allow admits exactly its own locations, a coarse allow
/// minus a row deny hides that row from page, count, search, the empty page and
/// detail, a typed READ allow admits the whole class, another class's grant admits
/// nothing, and no applicable grant is refused instead of answering an empty page.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn location_read_scope_scopes_page_search_count_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_location_read", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("loc-read-site-{suffix}"),
    )
    .await?;
    let visible = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-visible-{suffix}"),
        site,
        None,
        None,
    )
    .await?;
    let denied = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-denied-{suffix}"),
        site,
        None,
        None,
    )
    .await?;
    let denied_name: String = sqlx::query_scalar("SELECT name FROM dcim_location WHERE id = $1")
        .bind(denied)
        .fetch_one(&pool)
        .await?;
    // DB anchor: both rows are real children of the created site.
    let stored: (Uuid, Uuid) = sqlx::query_as(
        "SELECT (SELECT site_id FROM dcim_location WHERE id = $1), \
                (SELECT site_id FROM dcim_location WHERE id = $2)",
    )
    .bind(visible)
    .bind(denied)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, (site, site));

    // Public resource-scoped positive control: exactly one admitted location.
    let (scoped_user, scoped_username) = seed_restricted_user(&pool, "pip368-loc-scoped").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow_resources(
            scoped_user,
            &format!("pip368 location scoped read {suffix}"),
            &[visible],
        ),
    )
    .await?;
    let scoped_cookie = login(&harness.app, &scoped_username).await?;
    let scoped_page = get_json(
        &harness.app,
        &scoped_cookie,
        &format!("{LOCATIONS}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&scoped_page),
        1,
        "a public resource-scoped allow lists exactly its own location"
    );
    assert_eq!(item_ids(&scoped_page), vec![visible.to_string()]);
    assert_eq!(
        get_status(
            &harness.app,
            &scoped_cookie,
            &format!("{LOCATIONS}/{visible}")
        )
        .await?,
        StatusCode::OK
    );
    assert_eq!(
        get_status(
            &harness.app,
            &scoped_cookie,
            &format!("{LOCATIONS}/{denied}")
        )
        .await?,
        StatusCode::NOT_FOUND,
        "a location outside the resource grant reads as missing"
    );

    // Coarse public allow minus a row deny.
    let (user, username) = seed_restricted_user(&pool, "pip368-loc-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, &format!("pip368 location read {suffix}")),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_deny(user, &format!("pip368 location row deny {suffix}"), denied),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // The migrated database may ship factory-default locations, so the visible
    // total is the stored row count minus this test's denied row.
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_location")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{LOCATIONS}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored location except the denied row is visible"
    );
    assert!(item_ids(&page).contains(&visible.to_string()));
    assert!(!item_ids(&page).contains(&denied.to_string()));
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
        &format!("{LOCATIONS}?search={denied_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&searched_denied),
        0,
        "a denied location must not match search"
    );

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{LOCATIONS}?limit=1&offset=1000"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{LOCATIONS}/{denied}")).await?,
        StatusCode::NOT_FOUND,
        "a denied location reads as missing"
    );
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{LOCATIONS}/{visible}")).await?,
        StatusCode::OK
    );

    // Class scope: a typed READ allow for this object_type, with no coarse
    // Inventory read, admits every location. Coarse scoping means the public
    // writer refuses this shape, so it is seeded directly.
    let (class_user, class_username) = seed_restricted_user(&pool, "pip368-loc-class").await?;
    typed_policy(
        &pool,
        class_user,
        "pip368 location class read",
        "allow",
        "READ",
        LOCATION_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = get_json(
        &harness.app,
        &class_cookie,
        &format!("{LOCATIONS}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );

    // Class mismatch: a typed READ allow for another class admits no location.
    let (other_user, other_username) = seed_restricted_user(&pool, "pip368-loc-other").await?;
    typed_policy(
        &pool,
        other_user,
        "pip368 location other class read",
        "allow",
        "READ",
        "dcim.site",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = get_json(
        &harness.app,
        &other_cookie,
        &format!("{LOCATIONS}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no location"
    );
    assert!(item_ids(&other_page).is_empty());

    // No applicable grant at all is refused, not rendered as an empty page.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-loc-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    assert_eq!(
        get_status(&harness.app, &none_cookie, LOCATIONS).await?,
        StatusCode::FORBIDDEN,
        "a collection without an Inventory read grant is refused"
    );
    assert_eq!(
        get_status(
            &harness.app,
            &none_cookie,
            &format!("{LOCATIONS}/{visible}")
        )
        .await?,
        StatusCode::FORBIDDEN,
        "a detail without an Inventory read grant does not confirm the row"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A location stays visible with every structural FK id while a reference the
/// caller may not read contributes no name; search and sort read the projected
/// label aliases, so neither can match or order by a hidden name.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn location_collection_hides_unreadable_labels_and_keeps_structural_ids() -> TestResult {
    let harness = isolated_app::harness("pip368_location_labels", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let site_visible = create_site(
        &harness.app,
        &harness.cookie,
        &format!("loc-label-site-visible-{suffix}"),
    )
    .await?;
    let site_hidden = create_site(
        &harness.app,
        &harness.cookie,
        &format!("loc-label-site-hidden-{suffix}"),
    )
    .await?;
    let tenant_visible = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("loc-label-tenant-visible-{suffix}"),
    )
    .await?;
    let tenant_hidden = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("loc-label-tenant-hidden-{suffix}"),
    )
    .await?;

    let parent_visible = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-label-parent-visible-{suffix}"),
        site_visible,
        None,
        None,
    )
    .await?;
    let parent_hidden = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-label-parent-hidden-{suffix}"),
        site_hidden,
        None,
        None,
    )
    .await?;
    let readable = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-label-readable-{suffix}"),
        site_visible,
        Some(tenant_visible),
        Some(parent_visible),
    )
    .await?;
    let labelled_hidden = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-label-hidden-{suffix}"),
        site_hidden,
        Some(tenant_hidden),
        Some(parent_hidden),
    )
    .await?;

    // Real DB anchors: the hidden-label location keeps its stored references.
    let stored: (Uuid, Option<Uuid>, Option<Uuid>) =
        sqlx::query_as("SELECT site_id, tenant_id, parent_id FROM dcim_location WHERE id = $1")
            .bind(labelled_hidden)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored,
        (site_hidden, Some(tenant_hidden), Some(parent_hidden))
    );

    let hidden_site_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id = $1")
        .bind(site_hidden)
        .fetch_one(&pool)
        .await?;
    let visible_site_name: String = sqlx::query_scalar("SELECT name FROM dcim_site WHERE id = $1")
        .bind(site_visible)
        .fetch_one(&pool)
        .await?;
    let visible_tenant_name: String =
        sqlx::query_scalar("SELECT name FROM tenancy_tenant WHERE id = $1")
            .bind(tenant_visible)
            .fetch_one(&pool)
            .await?;
    let visible_parent_name: String =
        sqlx::query_scalar("SELECT name FROM dcim_location WHERE id = $1")
            .bind(parent_visible)
            .fetch_one(&pool)
            .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-loc-labels").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, &format!("pip368 location label read {suffix}")),
    )
    .await?;
    for (name, resource) in [
        (format!("pip368 location hidden site {suffix}"), site_hidden),
        (
            format!("pip368 location hidden tenant {suffix}"),
            tenant_hidden,
        ),
        (
            format!("pip368 location hidden parent {suffix}"),
            parent_hidden,
        ),
    ] {
        create_policy(
            &harness.app,
            &harness.cookie,
            read_deny(user, &name, resource),
        )
        .await?;
    }
    let cookie = login(&harness.app, &username).await?;

    let page = get_json(&harness.app, &cookie, &format!("{LOCATIONS}?limit=100")).await?;
    assert!(
        item_ids(&page).contains(&readable.to_string()),
        "the readable location is listed"
    );
    assert!(
        item_ids(&page).contains(&labelled_hidden.to_string()),
        "an unreadable reference never hides the location row"
    );

    let readable_item = item(&page, readable);
    assert_eq!(readable_item["site_name"], json!(visible_site_name));
    assert_eq!(readable_item["tenant_name"], json!(visible_tenant_name));
    assert_eq!(readable_item["parent_name"], json!(visible_parent_name));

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
        hidden_item["parent_name"].is_null(),
        "an unreadable parent location contributes no label"
    );
    assert_eq!(hidden_item["site_id"], json!(site_hidden.to_string()));
    assert_eq!(
        hidden_item["tenant_id"],
        json!(tenant_hidden.to_string()),
        "the structural tenant id stays visible"
    );
    assert_eq!(
        hidden_item["parent_id"],
        json!(parent_hidden.to_string()),
        "the structural parent id stays visible"
    );

    // Search reads the projected aliases: a hidden name cannot be used to find the
    // location that stores it, and a readable name still finds its location.
    let searched_hidden = get_json(
        &harness.app,
        &cookie,
        &format!("{LOCATIONS}?search={hidden_site_name}&limit=100"),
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
        &format!("{LOCATIONS}?search={visible_site_name}&limit=100"),
    )
    .await?;
    assert!(
        item_ids(&searched_visible).contains(&readable.to_string()),
        "a readable label still matches search"
    );

    // Sorting by a label uses the scoped output column. Postgres sorts NULLs last
    // ascending, so the row whose tenant is hidden is last.
    let sorted = get_json(
        &harness.app,
        &cookie,
        &format!(
            "{LOCATIONS}?tenant_id={tenant_visible},{tenant_hidden}&sort=tenant&order=asc&limit=100"
        ),
    )
    .await?;
    assert_eq!(
        total(&sorted),
        2,
        "the tenant filter selects both locations"
    );
    let sorted_items = sorted["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(sorted_items.len(), 2, "safe sort returns both rows");
    assert_eq!(
        sorted_items[0]["id"],
        json!(readable.to_string()),
        "the readable label sorts before the hidden one"
    );
    assert!(
        sorted_items[1]["tenant_name"].is_null(),
        "the scoped sort never renders the unreadable label"
    );
    assert_eq!(
        sorted_items[1]["tenant_id"],
        json!(tenant_hidden.to_string()),
        "the sorted hidden row keeps its structural tenant id"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The hydrated site label is compiled from `dcim.site`'s declared facets, not from
/// an empty facet set: a public Site READ policy constrained to the declared
/// `tenant_id` facet must render exactly the sites it admits, so the label and
/// `GET /inventory/sites/{id}` agree. A location the caller may read keeps its row
/// and structural site id either way.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn location_site_label_respects_declared_facet_policy() -> TestResult {
    let harness = isolated_app::harness("pip368_location_facet", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let tenant_allowed = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("loc-facet-tenant-allowed-{suffix}"),
    )
    .await?;
    let tenant_blocked = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("loc-facet-tenant-blocked-{suffix}"),
    )
    .await?;
    let site_allowed = create_json(
        &harness.app,
        &harness.cookie,
        SITES,
        json!({
            "name": format!("loc-facet-site-allowed-{suffix}"),
            "tenant_id": tenant_allowed.to_string(),
        }),
    )
    .await?;
    let site_blocked = create_json(
        &harness.app,
        &harness.cookie,
        SITES,
        json!({
            "name": format!("loc-facet-site-blocked-{suffix}"),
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

    let location_allowed = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-facet-allowed-{suffix}"),
        site_allowed,
        None,
        None,
    )
    .await?;
    let location_blocked = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-facet-blocked-{suffix}"),
        site_blocked,
        None,
        None,
    )
    .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-loc-facet").await?;
    // Public resource-scoped Location read: exactly these two locations and no
    // other Inventory row, so nothing broad could render the site labels.
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow_resources(
            user,
            &format!("pip368 location facet row read {suffix}"),
            &[location_allowed, location_blocked],
        ),
    )
    .await?;
    // Public-authorable Site READ limited to the declared `tenant_id` facet.
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": format!("pip368 location facet site read {suffix}"),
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

    let page = get_json(&harness.app, &cookie, &format!("{LOCATIONS}?limit=100")).await?;
    assert_eq!(total(&page), 2, "both location resource grants are listed");
    let allowed_item = item(&page, location_allowed);
    assert_eq!(
        allowed_item["site_name"],
        json!(site_allowed_name),
        "the label of a site the facet policy admits is rendered"
    );
    let blocked_item = item(&page, location_blocked);
    assert!(
        blocked_item["site_name"].is_null(),
        "the label of a site the facet policy excludes is withheld"
    );
    assert_eq!(allowed_item["site_id"], json!(site_allowed.to_string()));
    assert_eq!(
        blocked_item["site_id"],
        json!(site_blocked.to_string()),
        "the excluded site stays structural on the location row"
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
    // location rows stay listed.
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": format!("pip368 location facet site deny {suffix}"),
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
    let denied_page = get_json(&harness.app, &cookie, &format!("{LOCATIONS}?limit=100")).await?;
    assert_eq!(
        total(&denied_page),
        2,
        "the location rows are not scoped by sites"
    );
    assert!(
        item(&denied_page, location_allowed)["site_name"].is_null(),
        "the denied facility label is withheld"
    );
    assert_eq!(
        item(&denied_page, location_allowed)["site_id"],
        json!(site_allowed.to_string()),
        "the location keeps its structural site id after the deny"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Internal repository contract, not policy or topology proof: no public endpoint
/// projects this read today.
///
/// `list_descendants` gates the whole answer on a readable root, scopes every
/// returned row on its own while the walk may still pass through an unreadable
/// intermediate row, and terminates on pre-existing cyclic `parent_id` data. The
/// writer-side cycle guard is a later phase, so the cycle is seeded through the
/// schema directly.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn location_descendant_read_is_root_gated_and_cycle_safe() -> TestResult {
    let harness = isolated_app::harness("pip368_location_tree", 8).await?;
    let pool = harness.state.db_pool.clone();
    let locations = harness.state.repositories.locations.clone();
    let suffix = unique_suffix();
    let site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("loc-tree-site-{suffix}"),
    )
    .await?;
    let root = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-tree-root-{suffix}"),
        site,
        None,
        None,
    )
    .await?;
    let child = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-tree-child-{suffix}"),
        site,
        None,
        Some(root),
    )
    .await?;
    let grandchild = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-tree-grandchild-{suffix}"),
        site,
        None,
        Some(child),
    )
    .await?;

    // DB anchor: the real parent edges the walk follows.
    let stored: (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT (SELECT parent_id FROM dcim_location WHERE id = $1), \
                (SELECT parent_id FROM dcim_location WHERE id = $2)",
    )
    .bind(child)
    .bind(grandchild)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, (Some(root), Some(child)));

    let expected: HashSet<Uuid> = [root, child, grandchild].into_iter().collect();

    let subtree = locations.list_descendants(root, None).await?;
    assert_eq!(
        subtree.len(),
        3,
        "an unscoped walk returns the whole subtree"
    );
    assert_eq!(record_ids(&subtree), expected);

    // Root gate: a caller that cannot read the root learns nothing, not even that
    // descendants exist.
    let gated = locations
        .list_descendants(root, Some(&VisibilityPredicate::Never))
        .await?;
    assert!(
        gated.is_empty(),
        "an unreadable root yields an empty answer"
    );

    // Independent row scope: root and grandchild readable, the intermediate child
    // hidden. The walk reaches the grandchild through the hidden child and never
    // returns the hidden row itself.
    let scope = VisibilityPredicate::Or(vec![
        VisibilityPredicate::IdMatch {
            pattern: root.to_string(),
        },
        VisibilityPredicate::IdMatch {
            pattern: grandchild.to_string(),
        },
    ]);
    let scoped = locations.list_descendants(root, Some(&scope)).await?;
    assert_eq!(
        record_ids(&scoped),
        [root, grandchild].into_iter().collect::<HashSet<Uuid>>(),
        "only the rows the predicate admits are returned"
    );

    // Pre-existing cycle: close root -> grandchild -> root. Native CYCLE must
    // terminate the walk instead of recursing forever.
    sqlx::query("UPDATE dcim_location SET parent_id = $1 WHERE id = $2")
        .bind(grandchild)
        .bind(root)
        .execute(&pool)
        .await?;
    let stored_root_parent: Option<Uuid> =
        sqlx::query_scalar("SELECT parent_id FROM dcim_location WHERE id = $1")
            .bind(root)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_root_parent, Some(grandchild));

    let cyclic = tokio::time::timeout(
        Duration::from_secs(20),
        locations.list_descendants(root, None),
    )
    .await
    .map_err(|_| "location subtree did not terminate on cyclic parent data")??;
    assert!(
        !cyclic.is_empty(),
        "a cyclic subtree still returns the rows it can reach"
    );
    assert_eq!(
        record_ids(&cyclic).len(),
        cyclic.len(),
        "a cyclic walk returns each entity once, not the cycle-closing duplicate"
    );
    assert_eq!(
        record_ids(&cyclic),
        expected,
        "the walk returns exactly the reachable fixture rows"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Location writers. Object decisions use the closed `dcim.location` projection
// (`object_type` only, because the coarse class declares no attribute keys), so
// the fixtures below are public resource/coarse grants; every referenced row is a
// real row created through the public API or the schema's own writer.
// ---------------------------------------------------------------------------

fn location_object_constraints() -> Value {
    json!({ "attributes": { "object_type": LOCATION_TOKEN } })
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

/// One action policy seeded directly, for the shapes the public writer does not
/// author for this coarse class.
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

/// The stored row's payload-adjacent and non-payload columns, so a write can be
/// proven to leave the latter alone.
#[derive(Debug, Clone)]
struct StoredLocation {
    custom_field_data: Value,
    name: String,
    owner_id: Option<Uuid>,
    parent_id: Option<Uuid>,
    site_id: Uuid,
    tags: Vec<String>,
    tenant_id: Option<Uuid>,
}

async fn stored_location(pool: &sqlx::PgPool, id: Uuid) -> TestResult<Option<StoredLocation>> {
    use sqlx::Row;
    let row = sqlx::query(
        "SELECT name, site_id, parent_id, tenant_id, owner_id, tags, custom_field_data \
         FROM dcim_location WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        Ok::<StoredLocation, Box<dyn std::error::Error + Send + Sync>>(StoredLocation {
            custom_field_data: row.try_get("custom_field_data")?,
            name: row.try_get("name")?,
            owner_id: row.try_get("owner_id")?,
            parent_id: row.try_get("parent_id")?,
            site_id: row.try_get("site_id")?,
            tags: row.try_get("tags")?,
            tenant_id: row.try_get("tenant_id")?,
        })
    })
    .transpose()
}

async fn location_count_by_name(pool: &sqlx::PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM dcim_location WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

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

/// One real `users_owner` row, so the stored owner is a real foreign key and not a
/// fabricated identity.
async fn seed_owner(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-owner-{}", unique_suffix());
    sqlx::query("INSERT INTO users_owner (id, name) VALUES ($1, $2)")
        .bind(id)
        .bind(&name)
        .execute(pool)
        .await?;
    Ok(id)
}

/// A conditional typed `Create` for this coarse class is not authorable through the
/// public policy writer; the collection grant alone is not an object `Create`, and
/// a public resource/coarse `Create` writes the row.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn location_write_typed_create_is_not_authorable_and_coarse_create_writes() -> TestResult {
    let harness = isolated_app::harness("pip368_location_write_create", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("loc-w-site-{}", unique_suffix()),
    )
    .await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-loc-write-create").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, &format!("pip368 location w read {suffix}")),
    )
    .await?;

    // The conditional typed shape is refused by the public writer for a coarse
    // class, so it cannot be granted through the product.
    let refused = json!({
        "name": format!("pip368 location w typed create {suffix}"),
        "effect": "allow",
        "actions": ["CREATE"],
        "resource_types": ["inventory"],
        "resources": ["*"],
        "constraints": location_object_constraints(),
        "subjects": [format!("user:{user}")],
        "enabled": true
    })
    .to_string();
    let (status, _) = common::request_with_auth(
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
        "a conditional typed Create is not authorable for dcim.location: {status}"
    );

    let cookie = login(&harness.app, &username).await?;
    // Collection Read only: no object Create exists, so nothing is written.
    let refused_name = format!("loc-w-refused-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        LOCATIONS,
        Some(json!({ "name": refused_name, "site_id": site.to_string() })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        location_count_by_name(&pool, &refused_name).await?,
        0,
        "a refused create persists no row"
    );

    // A public coarse resource grant is the authorable path and writes the row.
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": format!("pip368 location w coarse create {}", unique_suffix()),
            "effect": "allow",
            "actions": ["CREATE"],
            "resource_types": ["inventory"],
            "resources": ["*"],
            "subjects": [format!("user:{user}")],
            "enabled": true
        }),
    )
    .await?;
    let created_name = format!("loc-w-created-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        LOCATIONS,
        Some(json!({ "name": created_name, "site_id": site.to_string() })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let created = Uuid::parse_str(body["id"].as_str().ok_or("created id")?)?;
    let stored = stored_location(&pool, created)
        .await?
        .ok_or("created row")?;
    assert_eq!(stored.name, created_name);
    assert_eq!(stored.site_id, site);
    assert_eq!(stored.parent_id, None);
    // The response carries no derived or custom-field projection.
    assert!(body.get("custom_fields").is_none());
    assert!(body.get("depth").is_none());
    assert!(body.get("device_count").is_none());

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A create attaches real references: an unreadable site, parent or tenant refuses
/// the write without a row, and the readable site still creates while that deny
/// stands.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn location_write_create_denies_unreadable_references() -> TestResult {
    let harness = isolated_app::harness("pip368_location_write_refs", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("loc-wr-site-{suffix}"),
    )
    .await?;
    let blocked_site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("loc-wr-blocked-site-{suffix}"),
    )
    .await?;
    let parent = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-wr-parent-{suffix}"),
        site,
        None,
        None,
    )
    .await?;
    let blocked_parent = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-wr-blocked-parent-{suffix}"),
        site,
        None,
        None,
    )
    .await?;
    let tenant = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("loc-wr-tenant-{suffix}"),
    )
    .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-loc-write-refs").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, &format!("pip368 location wr read {suffix}")),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": format!("pip368 location wr create {suffix}"),
            "effect": "allow",
            "actions": ["CREATE"],
            "resource_types": ["inventory"],
            "resources": ["*"],
            "subjects": [format!("user:{user}")],
            "enabled": true
        }),
    )
    .await?;
    seed_policy(
        &pool,
        user,
        &format!("pip368 location wr blocked refs {suffix}"),
        "deny",
        "READ",
        "INVENTORY",
        &[
            format!("inventory:{blocked_site}"),
            format!("inventory:{blocked_parent}"),
            format!("inventory:{tenant}"),
        ],
        None,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    for (label, payload) in [
        (
            "site",
            json!({ "name": format!("loc-wr-hidden-site-{}", unique_suffix()), "site_id": blocked_site.to_string() }),
        ),
        (
            "parent",
            json!({ "name": format!("loc-wr-hidden-parent-{}", unique_suffix()), "site_id": site.to_string(), "parent_id": blocked_parent.to_string() }),
        ),
        (
            "tenant",
            json!({ "name": format!("loc-wr-hidden-tenant-{}", unique_suffix()), "site_id": site.to_string(), "tenant_id": tenant.to_string() }),
        ),
    ] {
        let name = payload["name"].as_str().ok_or("payload name")?.to_owned();
        let (status, body) = send(&harness.app, &cookie, "POST", LOCATIONS, Some(payload)).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{label}: {body}");
        assert_eq!(
            location_count_by_name(&pool, &name).await?,
            0,
            "{label}: a refused reference persists no row"
        );
    }

    // Positive control: the readable site and parent still create.
    let control_name = format!("loc-wr-control-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        LOCATIONS,
        Some(json!({
            "name": control_name,
            "site_id": site.to_string(),
            "parent_id": parent.to_string()
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let control = Uuid::parse_str(body["id"].as_str().ok_or("control id")?)?;
    assert_eq!(
        stored_location(&pool, control)
            .await?
            .ok_or("control row")?
            .parent_id,
        Some(parent)
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and Delete are per-action object decisions: a refusal leaves the row
/// byte-identical, an unchanged reference needs no new Read while a changed one
/// does, and the payload's own columns are the only ones the statement touches.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn location_write_update_and_delete_are_mutation_only() -> TestResult {
    let harness = isolated_app::harness("pip368_location_write_update", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("loc-wu-site-{suffix}"),
    )
    .await?;
    let other_site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("loc-wu-site2-{suffix}"),
    )
    .await?;
    let tenant = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("loc-wu-tenant-{suffix}"),
    )
    .await?;
    let blocked_tenant = create_tenant(
        &harness.app,
        &harness.cookie,
        &format!("loc-wu-tenant2-{suffix}"),
    )
    .await?;
    let new_parent = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-wu-parent-{suffix}"),
        site,
        None,
        None,
    )
    .await?;
    let location = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-wu-{suffix}"),
        site,
        Some(tenant),
        None,
    )
    .await?;

    // Real metadata this REST payload cannot express.
    let tag = seed_tag(&pool, "pip368-loc-update").await?;
    let owner = seed_owner(&pool, "pip368-loc-update").await?;
    sqlx::query(
        "UPDATE dcim_location SET tags = ARRAY[$2::text], owner_id = $3, \
         custom_field_data = '{\"legacy\":\"keep\"}'::jsonb WHERE id = $1",
    )
    .bind(location)
    .bind(tag.to_string())
    .bind(owner)
    .execute(&pool)
    .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-loc-write-update").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, &format!("pip368 location wu read {suffix}")),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": format!("pip368 location wu update {suffix}"),
            "effect": "allow",
            "actions": ["UPDATE"],
            "resource_types": ["inventory"],
            "resources": ["*"],
            "subjects": [format!("user:{user}")],
            "enabled": true
        }),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // The payload's own column changes; everything it cannot express survives.
    let renamed = format!("loc-wu-renamed-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{LOCATIONS}/{location}"),
        Some(json!({ "name": renamed })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored = stored_location(&pool, location)
        .await?
        .ok_or("stored location")?;
    assert_eq!(stored.name, renamed);
    assert_eq!(
        stored.tags,
        vec![tag.to_string()],
        "tags survive the payload write"
    );
    assert_eq!(stored.owner_id, Some(owner), "the owner survives");
    assert_eq!(
        stored.custom_field_data,
        json!({ "legacy": "keep" }),
        "stored custom fields survive"
    );
    assert_eq!(stored.tenant_id, Some(tenant));

    // An unreadable changed tenant is refused and the stored value survives; the
    // unchanged stored tenant needs no new Read.
    seed_policy(
        &pool,
        user,
        &format!("pip368 location wu tenant deny {suffix}"),
        "deny",
        "READ",
        "INVENTORY",
        &[format!("inventory:{blocked_tenant}")],
        None,
    )
    .await?;
    let (status, body) = send(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{LOCATIONS}/{location}"),
        Some(json!({ "tenant_id": blocked_tenant.to_string() })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        stored_location(&pool, location)
            .await?
            .ok_or("stored location")?
            .tenant_id,
        Some(tenant),
        "the refused move leaves the stored reference"
    );
    let (status, body) = send(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{LOCATIONS}/{location}"),
        Some(json!({ "tenant_id": tenant.to_string() })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged reference needs no new Read: {body}"
    );

    // The readable site and parent still move.
    let (status, body) = send(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{LOCATIONS}/{location}"),
        Some(json!({
            "site_id": other_site.to_string(),
            "parent_id": new_parent.to_string()
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the allowed move commits: {body}");
    let stored = stored_location(&pool, location)
        .await?
        .ok_or("stored location")?;
    assert_eq!(stored.site_id, other_site);
    assert_eq!(stored.parent_id, Some(new_parent));

    // Delete without its own decision is refused and keeps the row.
    let (status, body) = send(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{LOCATIONS}/{location}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(stored_location(&pool, location).await?.is_some());

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A `parent_id` edge that would close a cycle is refused without touching the
/// stored tree, a permitted reparent commits, and an unauthorized caller is
/// refused before the tree is even read.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn location_write_rejects_parent_cycles_without_changing_the_tree() -> TestResult {
    let harness = isolated_app::harness("pip368_location_write_cycle", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("loc-wc-site-{suffix}"),
    )
    .await?;
    let root = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-wc-root-{suffix}"),
        site,
        None,
        None,
    )
    .await?;
    let child = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-wc-child-{suffix}"),
        site,
        None,
        Some(root),
    )
    .await?;
    let grandchild = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-wc-grandchild-{suffix}"),
        site,
        None,
        Some(child),
    )
    .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-loc-write-cycle").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, &format!("pip368 location wc read {suffix}")),
    )
    .await?;
    let update_policy = format!("pip368 location wc update {suffix}");
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": update_policy.clone(),
            "effect": "allow",
            "actions": ["UPDATE"],
            "resource_types": ["inventory"],
            "resources": ["*"],
            "subjects": [format!("user:{user}")],
            "enabled": true
        }),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // Self-parent and descendant-as-parent are both validation refusals.
    for (label, id, parent, expected_parent) in [
        ("self", root, root, None),
        ("child-as-own-descendant", child, grandchild, Some(root)),
        ("root-as-descendant", root, grandchild, None),
    ] {
        let (status, body) = send(
            &harness.app,
            &cookie,
            "PUT",
            &format!("{LOCATIONS}/{id}"),
            Some(json!({ "parent_id": parent.to_string() })),
        )
        .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
        assert_eq!(
            stored_location(&pool, id)
                .await?
                .ok_or("stored location")?
                .parent_id,
            expected_parent,
            "{label}: a refused cycle leaves the stored tree"
        );
    }

    // A permitted reparent still commits.
    let (status, body) = send(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{LOCATIONS}/{grandchild}"),
        Some(json!({ "parent_id": root.to_string() })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stored_location(&pool, grandchild)
            .await?
            .ok_or("stored location")?
            .parent_id,
        Some(root)
    );

    // Without its own Update decision the same invalid tree is refused as denied
    // authority (403), never as a data refusal.
    disable_policy(&pool, &update_policy).await?;
    let (status, body) = send(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{LOCATIONS}/{root}"),
        Some(json!({ "parent_id": grandchild.to_string() })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A bulk create decides every candidate and every actual reference before the
/// first insert: one unreadable reference rolls the whole batch back, while a real
/// uniqueness conflict keeps the per-item error contract.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn location_write_bulk_create_is_atomic_and_keeps_conflict_contract() -> TestResult {
    let harness = isolated_app::harness("pip368_location_write_bulk", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("loc-wb-site-{suffix}"),
    )
    .await?;
    let blocked_site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("loc-wb-blocked-{suffix}"),
    )
    .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-loc-write-bulk").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, &format!("pip368 location wb read {suffix}")),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let refused = format!("loc-wb-refused-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        &format!("{LOCATIONS}/bulk"),
        Some(json!({ "items": [{ "name": refused, "site_id": site.to_string() }] })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(location_count_by_name(&pool, &refused).await?, 0);

    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": format!("pip368 location wb create {suffix}"),
            "effect": "allow",
            "actions": ["CREATE"],
            "resource_types": ["inventory"],
            "resources": ["*"],
            "subjects": [format!("user:{user}")],
            "enabled": true
        }),
    )
    .await?;
    let blocked_deny = format!("pip368 location wb blocked {suffix}");
    seed_policy(
        &pool,
        user,
        &blocked_deny,
        "deny",
        "READ",
        "INVENTORY",
        &[format!("inventory:{blocked_site}")],
        None,
    )
    .await?;
    let first = format!("loc-wb-first-{}", unique_suffix());
    let second = format!("loc-wb-second-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        &format!("{LOCATIONS}/bulk"),
        Some(json!({ "items": [
            { "name": first, "site_id": site.to_string() },
            { "name": second, "site_id": blocked_site.to_string() }
        ] })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        location_count_by_name(&pool, &first).await?
            + location_count_by_name(&pool, &second).await?,
        0,
        "one refused reference rolls the whole batch back"
    );

    // Allowed references: both rows commit.
    disable_policy(&pool, &blocked_deny).await?;
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        &format!("{LOCATIONS}/bulk"),
        Some(json!({ "items": [
            { "name": first, "site_id": site.to_string() },
            { "name": second, "site_id": blocked_site.to_string() }
        ] })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"].as_array().map(Vec::len), Some(2), "{body}");
    assert_eq!(location_count_by_name(&pool, &first).await?, 1);
    assert_eq!(location_count_by_name(&pool, &second).await?, 1);

    // A real root-name uniqueness conflict stays a per-item error while the
    // sibling candidate commits.
    let conflict = format!("loc-wb-conflict-{}", unique_suffix());
    let (status, body) = send(
        &harness.app,
        &cookie,
        "POST",
        &format!("{LOCATIONS}/bulk"),
        Some(json!({ "items": [
            { "name": conflict, "site_id": site.to_string() },
            { "name": conflict, "site_id": site.to_string() }
        ] })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body["errors"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(
        location_count_by_name(&pool, &conflict).await?,
        1,
        "the conflicting candidate inserted nothing"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A location that still holds a device is hard-blocked: the device keeps its
/// location pointer, the blocker is private without the canonical Device read
/// ceiling, and an empty location deletes with 204.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn location_write_delete_blocks_on_device_and_projects_private_blocker() -> TestResult {
    let harness = isolated_app::harness("pip368_location_write_delete", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let site = create_site(
        &harness.app,
        &harness.cookie,
        &format!("loc-wd-site-{suffix}"),
    )
    .await?;
    let occupied = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-wd-occupied-{suffix}"),
        site,
        None,
        None,
    )
    .await?;
    let empty = create_location(
        &harness.app,
        &harness.cookie,
        &format!("loc-wd-empty-{suffix}"),
        site,
        None,
        None,
    )
    .await?;

    // A real device row (its own FK chain) attached to the location.
    let (device, device_name) = common::seed_device(&pool, "pip368-location-delete").await?;
    sqlx::query("UPDATE dcim_device SET location_id = $2 WHERE id = $1")
        .bind(device)
        .bind(occupied)
        .execute(&pool)
        .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-loc-write-delete").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, &format!("pip368 location wd read {suffix}")),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": format!("pip368 location wd delete {suffix}"),
            "effect": "allow",
            "actions": ["DELETE"],
            "resource_types": ["inventory"],
            "resources": ["*"],
            "subjects": [format!("user:{user}")],
            "enabled": true
        }),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // No `Read x CONNECTION_TARGET`: the device blocker is private.
    let (status, body) = send(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{LOCATIONS}/{occupied}"),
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
    assert!(stored_location(&pool, occupied).await?.is_some());
    let device_pointer: Option<Uuid> =
        sqlx::query_scalar("SELECT location_id FROM dcim_device WHERE id = $1")
            .bind(device)
            .fetch_one(&pool)
            .await?;
    assert_eq!(device_pointer, Some(occupied), "the device is not detached");

    // The canonical Device read ceiling makes the same blocker detailed; the
    // location and the device still survive.
    seed_policy(
        &pool,
        user,
        &format!("pip368 location wd connection read {suffix}"),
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
        &format!("{LOCATIONS}/{occupied}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let rendered = body.to_string();
    assert!(
        rendered.contains("dcim_device") && rendered.contains(&device.to_string()),
        "a readable blocker is named: {rendered}"
    );
    assert!(stored_location(&pool, occupied).await?.is_some());

    // An empty location deletes with 204.
    let (status, body) = send(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{LOCATIONS}/{empty}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(stored_location(&pool, empty).await?.is_none());

    isolated_app::shutdown(harness).await?;
    Ok(())
}
