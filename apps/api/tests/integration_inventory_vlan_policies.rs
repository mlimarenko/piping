//! PIP-368: VLAN reads are filtered by the caller's typed Inventory row
//! predicate, the hydrated site and tenant names are gated by their own classes'
//! read scopes, and create/update/delete/bulk are decided on the stored
//! preimage, the effective candidate and every newly attached reference by the
//! canonical authorizer inside the write transaction — no coarse Inventory
//! preflight and no standalone READ on any mutation path.
//!
//! The route mount is `/api/v1/inventory/vlans`. VLAN scoping is derived coarse
//! in the current policy matrix (`ipam.vlan` declares no attribute keys and has
//! no explicit policy row), so the typed fixtures below are seeded directly and
//! labelled: this shape is not publicly authorable and the matrix is unchanged.
//! Facet-constrained Site policies, in contrast, stay publicly authorable and are
//! created through the admin policies API.
//!
//! `ipam_vlan` carries the real `UNIQUE (group_id, vid)` and
//! `UNIQUE (group_id, name)` constraints, and `vid` is a stored `smallint` whose
//! only own rule is `vid >= 0`. The bulk conflict case uses the real group and
//! that real unique constraint; no case invents a `1..=4094` domain or calls a
//! check violation a duplicate.
//!
//! `ipam_vlan` also carries `custom_field_data`, `comments`, `tags`, `owner_id`,
//! `external_id`, `piping_synced_at` and the QinQ pair outside the REST payload,
//! so those columns belong to other owners and must survive every payload write.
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

const VLANS: &str = "/api/v1/inventory/vlans";
const SITES: &str = "/api/v1/inventory/sites";
const VLAN_TOKEN: &str = "ipam.vlan";

/// A distinct stored `vid`. `ipam_vlan.vid` is a `smallint`; every fixture below
/// stays inside that stored range because the range itself is the payload
/// contract.
fn unique_vid() -> i32 {
    let value = Uuid::now_v7().as_u128();
    1000 + (value % 30_000) as i32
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

/// The public resource-level Inventory READ grant: no typed constraint.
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

/// A coarse Inventory grant over every resource of the collection.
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

/// An object- or reference-scoped allow/deny on one `inventory:<id>`.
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

/// A facet-constrained Inventory deny, publicly authorable exactly like the
/// Audit inventory-visibility slice's typed rule.
fn facet_deny(user: Uuid, name: &str, object_type: &str, key: &str, value: &str) -> Value {
    let mut attributes = serde_json::Map::new();
    attributes.insert("object_type".to_string(), json!(object_type));
    attributes.insert(key.to_string(), json!(value));
    json!({
        "name": name,
        "effect": "deny",
        "actions": ["READ"],
        "resource_types": ["inventory"],
        "constraints": {"attributes": attributes},
        "subjects": [format!("user:{user}")],
        "resources": [],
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

/// A typed policy seeded directly. VLAN scoping is derived coarse, so the public
/// writer rejects an `object_type`-discriminated policy for it; the fixture is
/// labelled for that reason and the cache is bumped.
async fn typed_policy(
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
    .bind(json!({"attributes": {"object_type": VLAN_TOKEN}}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await
}

async fn seed_site(pool: &sqlx::PgPool, prefix: &str, status: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-site-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_site \
         (id, custom_field_data, name, slug, status, facility, description, physical_address, \
          shipping_address, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, $3, '', '', '', '', '')",
    )
    .bind(id)
    .bind(&name)
    .bind(status)
    .execute(pool)
    .await?;
    Ok((id, name))
}

async fn seed_tenant(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-tenant-{}", unique_suffix());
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

async fn seed_group(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-group-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO ipam_vlangroup \
         (id, custom_field_data, name, slug, description, vid_ranges, _total_vlan_ids, comments, tags) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '{}'::int4range[], 0, '', '{}')",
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
         (id, custom_field_data, name, slug, weight, description, comments, tags) \
         VALUES ($1, '{}'::jsonb, $2, $2, 0, '', '', '{}')",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok((id, name))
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

async fn seed_owner(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-owner-{}", unique_suffix());
    sqlx::query("INSERT INTO users_owner (id, name, description) VALUES ($1, $2, '')")
        .bind(id)
        .bind(&name)
        .execute(pool)
        .await?;
    Ok((id, name))
}

struct VlanSeed {
    site: Option<Uuid>,
    group: Option<Uuid>,
    tenant: Option<Uuid>,
    role: Option<Uuid>,
    vid: i32,
    name: String,
}

impl VlanSeed {
    fn new(prefix: &str) -> Self {
        Self {
            site: None,
            group: None,
            tenant: None,
            role: None,
            vid: unique_vid(),
            name: format!("{prefix}-vlan-{}", unique_suffix()),
        }
    }
}

/// Seed one `ipam_vlan` row directly, with the columns other owners write left
/// at their schema defaults.
async fn seed_vlan(pool: &sqlx::PgPool, seed: VlanSeed) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_vlan \
         (id, custom_field_data, vid, name, status, description, group_id, role_id, site_id, \
          tenant_id, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, 'active', '', $4, $5, $6, $7, '')",
    )
    .bind(id)
    .bind(seed.vid)
    .bind(&seed.name)
    .bind(seed.group)
    .bind(seed.role)
    .bind(seed.site)
    .bind(seed.tenant)
    .execute(pool)
    .await?;
    Ok(id)
}

/// Write the columns that belong to other owners: the owner relationship, the
/// tag catalogue value, the custom-field document, the comments, the import
/// watermark and the QinQ pair. No REST payload may change them.
async fn seed_metadata(
    pool: &sqlx::PgPool,
    id: Uuid,
    owner: Uuid,
    tag: Uuid,
    timestamp: chrono::DateTime<chrono::Utc>,
    qinq_svlan_id: Uuid,
) -> TestResult {
    sqlx::query(
        "UPDATE ipam_vlan SET owner_id = $2, tags = ARRAY[$3]::text[], \
         custom_field_data = '{\"vlan_note\":\"reserved\"}'::jsonb, \
         comments = 'owned elsewhere', external_id = 5311, piping_synced_at = $4, \
         qinq_role = 'service', qinq_svlan_id = $5 \
         WHERE id = $1",
    )
    .bind(id)
    .bind(owner)
    .bind(tag.to_string())
    .bind(timestamp)
    .bind(qinq_svlan_id)
    .execute(pool)
    .await?;
    Ok(())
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

fn item<'a>(body: &'a Value, id: Uuid) -> Option<&'a Value> {
    body["items"]
        .as_array()?
        .iter()
        .find(|item| item["id"] == json!(id.to_string()))
}

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

/// A public resource-scoped READ allow, a resource-scoped row deny, a
/// single-resource allow, the class scope and the no-grant refusal: the page, its
/// total, search, the structural filters, the stored order, an empty offset and
/// the detail all describe the same visible set. The hydrated site and tenant
/// labels are decided by their own classes, including a facet-constrained Site
/// rule that is checked against the Sites collection itself.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vlan_read_scope_filters_page_labels_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_vlan", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (visible_site, visible_site_name) = seed_site(&pool, "pip368-vlan-site", "active").await?;
    let (other_site, other_site_name) = seed_site(&pool, "pip368-vlan-site-b", "active").await?;
    let (planned_site, planned_site_name) =
        seed_site(&pool, "pip368-vlan-site-planned", "planned").await?;
    let (tenant, tenant_name) = seed_tenant(&pool, "pip368-vlan-tenant").await?;

    let readable = seed_vlan(
        &pool,
        VlanSeed {
            site: Some(visible_site),
            tenant: Some(tenant),
            ..VlanSeed::new("pip368-vlan-readable")
        },
    )
    .await?;
    let second = seed_vlan(
        &pool,
        VlanSeed {
            site: Some(visible_site),
            ..VlanSeed::new("pip368-vlan-second")
        },
    )
    .await?;
    let row_denied = seed_vlan(
        &pool,
        VlanSeed {
            site: Some(other_site),
            ..VlanSeed::new("pip368-vlan-denied")
        },
    )
    .await?;
    let planned = seed_vlan(
        &pool,
        VlanSeed {
            site: Some(planned_site),
            ..VlanSeed::new("pip368-vlan-planned")
        },
    )
    .await?;
    let stored: (i32, String) =
        sqlx::query_as("SELECT vid::integer, name FROM ipam_vlan WHERE id = $1")
            .bind(readable)
            .fetch_one(&pool)
            .await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-vlan-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 vlan read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(user, "pip368 vlan row deny", "deny", "READ", row_denied),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlan")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{VLANS}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored VLAN except the denied row is visible"
    );
    assert!(item_ids(&page).contains(&readable.to_string()));
    assert!(item_ids(&page).contains(&second.to_string()));
    assert!(!item_ids(&page).contains(&row_denied.to_string()));

    let readable_item = item(&page, readable).expect("the readable row is in the page");
    assert_eq!(readable_item["vid"], json!(stored.0));
    assert_eq!(readable_item["name"], json!(stored.1));
    assert_eq!(readable_item["status"], json!("active"));
    assert_eq!(
        readable_item["description"],
        json!(""),
        "the stored NOT NULL description keeps its empty default"
    );
    assert_eq!(
        readable_item["site_id"],
        json!(visible_site.to_string()),
        "the structural site id stays visible"
    );
    assert_eq!(
        readable_item["tenant_id"],
        json!(tenant.to_string()),
        "the structural tenant id stays visible"
    );
    assert_eq!(
        readable_item["site_name"],
        json!(visible_site_name),
        "an unrestricted caller reads the hydrated site label"
    );
    assert_eq!(
        readable_item["tenant_name"],
        json!(tenant_name),
        "an unrestricted caller reads the hydrated tenant label"
    );
    assert!(
        readable_item.get("owner_id").is_none()
            && readable_item.get("tags").is_none()
            && readable_item.get("custom_fields").is_none(),
        "the VLAN DTO carries no owner, tag or custom-field projection: {readable_item}"
    );
    let second_item = item(&page, second).expect("the second visible row is in the page");
    assert_eq!(
        second_item["tenant_name"],
        Value::Null,
        "a row without a tenant renders no tenant label"
    );

    // Search runs over the projected row and label aliases.
    let searched_vid = get_json(
        &harness.app,
        &cookie,
        &format!("{VLANS}?search={}&limit=100", stored.0),
    )
    .await?;
    assert!(
        item_ids(&searched_vid).contains(&readable.to_string()),
        "the stored vid matches its visible row"
    );
    let searched_site = get_json(
        &harness.app,
        &cookie,
        &format!("{VLANS}?search={visible_site_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&searched_site),
        2,
        "a readable site label matches its two visible rows"
    );
    let searched_denied = get_json(
        &harness.app,
        &cookie,
        &format!("{VLANS}?search={other_site_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&searched_denied),
        0,
        "a hidden row must not match search through its site label"
    );

    // The structural filters still name the stored columns of the visible set.
    let by_site = get_json(
        &harness.app,
        &cookie,
        &format!("{VLANS}?site_id={visible_site}&limit=100"),
    )
    .await?;
    assert_eq!(total(&by_site), 2, "the site filter selects its two rows");
    let by_tenant = get_json(
        &harness.app,
        &cookie,
        &format!("{VLANS}?tenant_id={tenant}&limit=100"),
    )
    .await?;
    assert_eq!(total(&by_tenant), 1, "the tenant filter selects its row");
    assert_eq!(item_ids(&by_tenant), vec![readable.to_string()]);
    let by_status = get_json(
        &harness.app,
        &cookie,
        &format!("{VLANS}?status=active&limit=100"),
    )
    .await?;
    assert_eq!(total(&by_status), expected_visible);

    // Stored ordering, compared against the order the database itself reports.
    let expected_ids: Vec<String> =
        sqlx::query_scalar("SELECT id::text FROM ipam_vlan WHERE id <> $1 ORDER BY vid ASC")
            .bind(row_denied)
            .fetch_all(&pool)
            .await?;
    let ascending = get_json(
        &harness.app,
        &cookie,
        &format!("{VLANS}?sort=vid&order=asc&limit=100"),
    )
    .await?;
    assert_eq!(
        item_ids(&ascending),
        expected_ids,
        "ascending order keeps the stored vid order"
    );
    let descending = get_json(
        &harness.app,
        &cookie,
        &format!("{VLANS}?sort=vid&order=desc&limit=100"),
    )
    .await?;
    let expected_descending: Vec<String> =
        sqlx::query_scalar("SELECT id::text FROM ipam_vlan WHERE id <> $1 ORDER BY vid DESC")
            .bind(row_denied)
            .fetch_all(&pool)
            .await?;
    assert_eq!(item_ids(&descending), expected_descending);
    let sorted_site = get_json(
        &harness.app,
        &cookie,
        &format!("{VLANS}?sort=site&order=asc&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&sorted_site),
        expected_visible,
        "sorting by a label keeps the filtered total"
    );

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{VLANS}?limit=1&offset=100"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{VLANS}/{row_denied}")).await?,
        StatusCode::NOT_FOUND,
        "a hidden row reads as missing"
    );
    let detail = get_json(&harness.app, &cookie, &format!("{VLANS}/{readable}")).await?;
    assert_eq!(detail["id"], json!(readable.to_string()));
    assert_eq!(detail["vid"], json!(stored.0));
    assert_eq!(detail["site_id"], json!(visible_site.to_string()));
    assert_eq!(detail["tenant_id"], json!(tenant.to_string()));
    assert!(
        detail.get("site_name").is_none(),
        "the detail carries no hydrated label"
    );

    // A single-resource READ allow admits exactly its row, with no label the
    // caller cannot read: the site and tenant classes are decided separately.
    let (scoped_user, scoped_username) = seed_restricted_user(&pool, "pip368-vlan-scoped").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            scoped_user,
            "pip368 vlan row read",
            "allow",
            "READ",
            readable,
        ),
    )
    .await?;
    let scoped_cookie = login(&harness.app, &scoped_username).await?;
    let scoped_page = get_json(&harness.app, &scoped_cookie, &format!("{VLANS}?limit=100")).await?;
    assert_eq!(
        item_ids(&scoped_page),
        vec![readable.to_string()],
        "a single-resource read grant admits only its row"
    );
    let scoped_item = item(&scoped_page, readable).expect("the allowed row is in the page");
    assert_eq!(
        scoped_item["site_name"],
        Value::Null,
        "a site the caller cannot read renders no label"
    );
    assert_eq!(
        scoped_item["tenant_name"],
        Value::Null,
        "a tenant the caller cannot read renders no label"
    );
    assert_eq!(
        scoped_item["site_id"],
        json!(visible_site.to_string()),
        "the structural site id stays visible without its label"
    );
    let scoped_search = get_json(
        &harness.app,
        &scoped_cookie,
        &format!("{VLANS}?search={visible_site_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&scoped_search),
        0,
        "a withheld label is not searchable"
    );

    // Class scope: a typed READ allow for this object_type, with no coarse
    // Inventory read, admits every VLAN row and no unreadable label.
    let (class_user, class_username) = seed_restricted_user(&pool, "pip368-vlan-class").await?;
    typed_policy(&pool, class_user, "pip368 vlan class read", "allow", "READ").await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = get_json(&harness.app, &class_cookie, &format!("{VLANS}?limit=100")).await?;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );
    assert_eq!(
        item(&class_page, row_denied).expect("the class page holds every row")["site_name"],
        Value::Null,
        "the class grant does not carry a site read"
    );

    // Class mismatch: a typed READ allow for another class admits no row here.
    let (other_user, other_username) = seed_restricted_user(&pool, "pip368-vlan-other").await?;
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) \
         VALUES ($1, $2, 'allow', '[\"READ\"]'::jsonb, '[\"INVENTORY\"]'::jsonb, $3, $4, \
         '[]'::jsonb, true)",
    )
    .bind(Uuid::now_v7())
    .bind("pip368 vlan other class read")
    .bind(json!({"attributes": {"object_type": "dcim.site"}}))
    .bind(json!([format!("user:{other_user}")]))
    .execute(&pool)
    .await?;
    bump_policy_cache().await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = get_json(&harness.app, &other_cookie, &format!("{VLANS}?limit=100")).await?;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no VLAN"
    );
    assert!(item_ids(&other_page).is_empty());

    // No applicable grant at all is refused, not rendered as an empty page.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-vlan-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    assert_eq!(
        get_status(&harness.app, &none_cookie, VLANS).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_status(&harness.app, &none_cookie, &format!("{VLANS}/{readable}")).await?,
        StatusCode::FORBIDDEN
    );

    // A facet-constrained Site READ deny withholds that site's label only, and
    // the Sites collection hides the same row: the label class is the site's
    // own facet-aware scope, not a VLAN-side copy.
    let (facet_user, facet_username) = seed_restricted_user(&pool, "pip368-vlan-facet").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(facet_user, "pip368 vlan facet read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        facet_deny(
            facet_user,
            "pip368 vlan planned site deny",
            "dcim.site",
            "status",
            "planned",
        ),
    )
    .await?;
    let facet_cookie = login(&harness.app, &facet_username).await?;
    let facet_page = get_json(&harness.app, &facet_cookie, &format!("{VLANS}?limit=100")).await?;
    let planned_item = item(&facet_page, planned).expect("the planned-site VLAN row stays visible");
    assert_eq!(
        planned_item["site_id"],
        json!(planned_site.to_string()),
        "the structural site id stays visible"
    );
    assert_eq!(
        planned_item["site_name"],
        Value::Null,
        "a site the caller's facet rule hides renders no label"
    );
    assert_eq!(
        item(&facet_page, readable).expect("the active-site row is visible")["site_name"],
        json!(visible_site_name),
        "an admitted site still renders its label"
    );
    assert_eq!(
        item(&facet_page, row_denied).expect("the other active-site row is visible")["site_name"],
        json!(other_site_name),
        "an admitted site still renders its label"
    );
    let hidden_label_search = get_json(
        &harness.app,
        &facet_cookie,
        &format!("{VLANS}?search={planned_site_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&hidden_label_search),
        0,
        "a withheld site label is not searchable"
    );
    let site_parity = get_json(&harness.app, &facet_cookie, &format!("{SITES}?limit=100")).await?;
    let site_ids = item_ids(&site_parity);
    assert!(
        site_ids.contains(&visible_site.to_string()),
        "the Sites collection shows the admitted site"
    );
    assert!(
        !site_ids.contains(&planned_site.to_string()),
        "the Sites collection hides the same planned site the VLAN label withholds"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is decided on the candidate row and on the four references it
/// attaches: a typed CREATE allowance is enough without a coarse collection
/// Create (labelled, not publicly authorable), the public coarse Create alone
/// also permits the write, and a missing Create grant, a typed deny, an
/// unreadable reference or a missing reference refuses it and persists nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vlan_create_is_decided_on_the_candidate_and_its_four_references() -> TestResult {
    let harness = isolated_app::harness("pip368_vlan", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (site, _) = seed_site(&pool, "pip368-vlan-create-site", "active").await?;
    let (group, _) = seed_group(&pool, "pip368-vlan-create-group").await?;
    let (tenant, _) = seed_tenant(&pool, "pip368-vlan-create-tenant").await?;
    let (role, _) = seed_role(&pool, "pip368-vlan-create-role").await?;

    /// The four independent reference reads one create needs.
    async fn grant_reference_reads(
        app: &Router,
        admin: &str,
        user: Uuid,
        refs: &[Uuid],
    ) -> TestResult {
        for (index, reference) in refs.iter().copied().enumerate() {
            create_policy(
                app,
                admin,
                inventory_scoped(
                    user,
                    &format!("pip368 vlan reference read {user} {index}"),
                    "allow",
                    "READ",
                    reference,
                ),
            )
            .await?;
        }
        Ok(())
    }

    // The object decision and the four reference decisions are separate grants.
    let (user, username) = seed_restricted_user(&pool, "pip368-vlan-create").await?;
    typed_policy(
        &pool,
        user,
        "pip368 vlan conditional create",
        "allow",
        "CREATE",
    )
    .await?;
    grant_reference_reads(
        &harness.app,
        &harness.cookie,
        user,
        &[site, group, tenant, role],
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let vid = unique_vid();
    let (status, created) = request(
        &harness.app,
        &cookie,
        "POST",
        VLANS,
        Some(json!({
            "vid": vid,
            "name": "conditional create",
            "site_id": site,
            "group_id": group,
            "tenant_id": tenant,
            "role_id": role,
            "description": "conditional create"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");
    assert_eq!(created["vid"], json!(vid));
    assert_eq!(created["name"], json!("conditional create"));
    assert_eq!(
        created["status"],
        json!("active"),
        "an omitted status keeps the create-time default"
    );
    assert_eq!(created["site_id"], json!(site.to_string()));
    assert_eq!(created["group_id"], json!(group.to_string()));
    assert_eq!(created["tenant_id"], json!(tenant.to_string()));
    assert_eq!(created["role_id"], json!(role.to_string()));
    assert_eq!(created["description"], json!("conditional create"));
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored: (i32, Uuid, Option<Uuid>, Option<Uuid>, Option<Uuid>, String) = sqlx::query_as(
        "SELECT vid::integer, site_id, group_id, tenant_id, role_id, status FROM ipam_vlan WHERE id = $1",
    )
    .bind(created_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored,
        (
            vid,
            site,
            Some(group),
            Some(tenant),
            Some(role),
            "active".to_string()
        )
    );
    let untouched: (
        Option<Uuid>,
        Vec<String>,
        Value,
        String,
        Option<i64>,
        Option<String>,
        Option<Uuid>,
    ) = sqlx::query_as(
        "SELECT owner_id, tags, custom_field_data, comments, external_id, qinq_role, \
             qinq_svlan_id FROM ipam_vlan WHERE id = $1",
    )
    .bind(created_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(untouched.0, None, "the payload sets no owner");
    assert!(untouched.1.is_empty(), "the created row starts untagged");
    assert_eq!(
        untouched.2,
        json!({}),
        "the custom-field document keeps its default"
    );
    assert_eq!(untouched.3, "", "comments keep their schema default");
    assert_eq!(untouched.4, None, "no import identity is written");
    assert_eq!(untouched.5, None, "the QinQ role is not a payload column");
    assert_eq!(
        untouched.6, None,
        "the QinQ service VLAN is not a payload column"
    );

    // The public resource-level Create grant is sufficient on its own, given
    // readable references; an omitted description is stored, not echoed.
    let (coarse_user, coarse_username) = seed_restricted_user(&pool, "pip368-vlan-coarse").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(coarse_user, "pip368 vlan coarse create", &["CREATE"]),
    )
    .await?;
    grant_reference_reads(
        &harness.app,
        &harness.cookie,
        coarse_user,
        &[site, group, tenant, role],
    )
    .await?;
    let coarse_cookie = login(&harness.app, &coarse_username).await?;
    let coarse_vid = unique_vid();
    let (status, coarse_body) = request(
        &harness.app,
        &coarse_cookie,
        "POST",
        VLANS,
        Some(json!({"vid": coarse_vid, "name": "coarse create", "site_id": site})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "public coarse create status");
    assert_eq!(coarse_body["tenant_id"], Value::Null);
    assert_eq!(coarse_body["group_id"], Value::Null);
    assert_eq!(
        coarse_body["description"],
        json!(""),
        "the response is the stored row: the NOT NULL description keeps its empty default"
    );
    assert_eq!(coarse_body["status"], json!("active"));

    // The same public coarse Create with a typed CREATE deny refuses.
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-vlan-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(denied_user, "pip368 vlan coarse create deny", &["CREATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 vlan create deny",
        "deny",
        "CREATE",
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let denied_vid = unique_vid();
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        VLANS,
        Some(json!({"vid": denied_vid, "name": "typed denied", "site_id": site})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed create deny status");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlan WHERE vid = $1")
        .bind(denied_vid)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused create persists nothing");

    // A Create grant with no READ on the supplied role is a reference denial;
    // the other three references stay readable, so the refusal is that one.
    let (ref_user, ref_username) = seed_restricted_user(&pool, "pip368-vlan-ref").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(ref_user, "pip368 vlan reference create", &["CREATE"]),
    )
    .await?;
    grant_reference_reads(
        &harness.app,
        &harness.cookie,
        ref_user,
        &[site, group, tenant],
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            ref_user,
            "pip368 vlan refused role read",
            "deny",
            "READ",
            role,
        ),
    )
    .await?;
    let ref_cookie = login(&harness.app, &ref_username).await?;
    let refused_vid = unique_vid();
    let (status, _) = request(
        &harness.app,
        &ref_cookie,
        "POST",
        VLANS,
        Some(json!({
            "vid": refused_vid,
            "name": "refused role",
            "site_id": site,
            "group_id": group,
            "tenant_id": tenant,
            "role_id": role
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "unreadable VLAN-group/role reference status"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlan WHERE vid = $1")
        .bind(refused_vid)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused reference persists nothing");

    // A reference that does not exist is a refused payload, not a database
    // error and not a silently stored NULL.
    let missing_vid = unique_vid();
    let (status, body) = request(
        &harness.app,
        &coarse_cookie,
        "POST",
        VLANS,
        Some(json!({
            "vid": missing_vid,
            "name": "missing group",
            "group_id": Uuid::now_v7()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a missing VLAN group is a refused payload"
    );
    assert!(
        body.to_string().contains("group_id does not exist"),
        "unexpected missing-group refusal: {body}"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlan WHERE vid = $1")
        .bind(missing_vid)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused payload persists nothing");

    // A caller with no Create grant persists nothing, even with readable
    // references.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-vlan-create-none").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(reader_user, "pip368 vlan create none read"),
    )
    .await?;
    grant_reference_reads(
        &harness.app,
        &harness.cookie,
        reader_user,
        &[site, group, tenant, role],
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let unprivileged_vid = unique_vid();
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        VLANS,
        Some(json!({"vid": unprivileged_vid, "name": "no create", "site_id": site})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no-create status");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlan WHERE vid = $1")
        .bind(unprivileged_vid)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "no-create persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the stored/candidate row: an object-scoped
/// UPDATE or DELETE deny leaves both scalar and reference state untouched, a
/// changed site needs its own READ and rolls the whole statement back when
/// refused, an unchanged reference needs no new READ, an explicit `null`
/// reference is an omission, and a mutation-only update (no standalone READ)
/// returns the stored row with its real owner, tag, import metadata, custom
/// fields and QinQ pair intact.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vlan_update_and_delete_authority_keeps_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_vlan", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (site, _) = seed_site(&pool, "pip368-vlan-mut-site", "active").await?;
    let (other_site, _) = seed_site(&pool, "pip368-vlan-mut-site-b", "active").await?;
    let (tenant, _) = seed_tenant(&pool, "pip368-vlan-mut-tenant").await?;
    let (group, _) = seed_group(&pool, "pip368-vlan-mut-group").await?;
    let (role, _) = seed_role(&pool, "pip368-vlan-mut-role").await?;

    let svlan = seed_vlan(&pool, VlanSeed::new("pip368-vlan-mut-svlan")).await?;
    let vlan = seed_vlan(
        &pool,
        VlanSeed {
            site: Some(site),
            group: Some(group),
            tenant: Some(tenant),
            role: Some(role),
            ..VlanSeed::new("pip368-vlan-mut")
        },
    )
    .await?;
    let deletable = seed_vlan(&pool, VlanSeed::new("pip368-vlan-mut-deletable")).await?;
    let tag = seed_tag(&pool, "pip368-vlan-tag").await?;
    let (owner, _) = seed_owner(&pool, "pip368-vlan-owner").await?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    seed_metadata(&pool, vlan, owner, tag, piping_synced_at, svlan).await?;
    let original: (i32, String, String) =
        sqlx::query_as("SELECT vid::integer, name, status FROM ipam_vlan WHERE id = $1")
            .bind(vlan)
            .fetch_one(&pool)
            .await?;

    // The denied caller holds a broad Inventory UPDATE/DELETE allow; every
    // refusal below is the object-scoped deny.
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-vlan-denied").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            "pip368 vlan denied broad",
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 vlan update deny",
        "deny",
        "UPDATE",
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            denied_user,
            "pip368 vlan delete deny",
            "deny",
            "DELETE",
            deletable,
        ),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;

    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "PUT",
        &format!("{VLANS}/{vlan}"),
        Some(json!({"vid": unique_vid(), "name": "denied rewrite", "site_id": other_site})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let kept: (i32, String, String, Uuid, Uuid, Uuid) = sqlx::query_as(
        "SELECT vid::integer, name, status, site_id, group_id, tenant_id FROM ipam_vlan WHERE id = $1",
    )
    .bind(vlan)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        (kept.0, kept.1.as_str(), kept.2.as_str()),
        (original.0, original.1.as_str(), original.2.as_str()),
        "a denied update changes no scalar"
    );
    assert_eq!((kept.3, kept.4, kept.5), (site, group, tenant));

    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "DELETE",
        &format!("{VLANS}/{deletable}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let still_there: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlan WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(still_there, 1, "a denied delete must keep the row");

    // Mutation-only authority: typed UPDATE and DELETE allows, no standalone
    // READ grant for the caller and no READ on the unchanged references.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-vlan-allowed").await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 vlan update allow",
        "allow",
        "UPDATE",
    )
    .await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 vlan delete allow",
        "allow",
        "DELETE",
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let renamed_vid = unique_vid();
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{VLANS}/{vlan}"),
        Some(json!({"vid": renamed_vid, "description": "kept description"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update status");
    assert_eq!(body["vid"], json!(renamed_vid));
    assert_eq!(body["description"], json!("kept description"));
    assert_eq!(
        body["site_id"],
        json!(site.to_string()),
        "an omitted site stays attached without a new Read"
    );
    assert_eq!(body["group_id"], json!(group.to_string()));
    assert_eq!(body["tenant_id"], json!(tenant.to_string()));
    assert_eq!(body["role_id"], json!(role.to_string()));
    assert!(
        body.get("owner_id").is_none() && body.get("qinq_role").is_none(),
        "the stored response keeps the bounded payload shape"
    );

    let (
        stored_owner,
        stored_custom_fields,
        stored_external_id,
        stored_piping,
        stored_comments,
        stored_tags,
        stored_qinq_role,
        stored_qinq_svlan,
    ): (
        Option<Uuid>,
        Value,
        Option<i64>,
        Option<chrono::DateTime<chrono::Utc>>,
        String,
        Vec<String>,
        Option<String>,
        Option<Uuid>,
    ) = sqlx::query_as(
        "SELECT owner_id, custom_field_data, external_id, piping_synced_at, comments, tags, \
         qinq_role, qinq_svlan_id FROM ipam_vlan WHERE id = $1",
    )
    .bind(vlan)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored_owner, Some(owner), "owner preserved");
    assert_eq!(
        stored_external_id,
        Some(5311),
        "external metadata preserved"
    );
    assert_eq!(
        stored_piping,
        Some(piping_synced_at),
        "piping watermark preserved"
    );
    assert_eq!(stored_comments, "owned elsewhere", "comments preserved");
    assert_eq!(stored_tags, vec![tag.to_string()], "tag UUID preserved");
    assert_eq!(
        stored_custom_fields,
        json!({"vlan_note": "reserved"}),
        "a payload without custom fields must not rewrite the stored column"
    );
    assert_eq!(
        (stored_qinq_role, stored_qinq_svlan),
        (Some("service".to_string()), Some(svlan)),
        "the QinQ pair keeps its stored values"
    );

    // An unchanged reference needs no new Read: neither the site nor the tenant
    // is readable by this caller, yet a description-only update keeps both.
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{VLANS}/{vlan}"),
        Some(json!({"description": "second description"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "unchanged-reference update status");
    assert_eq!(
        body["site_id"],
        json!(site.to_string()),
        "the unchanged site stays attached without a new Read"
    );
    assert_eq!(body["description"], json!("second description"));

    // A changed site the caller may not read is refused, and the whole
    // statement rolls back, keeping the scalar change it carried as well.
    let (status, _) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{VLANS}/{vlan}"),
        Some(json!({"site_id": other_site, "description": "rolled back"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "changed-site reference denial status"
    );
    let (stored_site, stored_description): (Uuid, String) =
        sqlx::query_as("SELECT site_id, description FROM ipam_vlan WHERE id = $1")
            .bind(vlan)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_site, site, "a refused change keeps the stored site");
    assert_eq!(
        stored_description, "second description",
        "a refused change keeps the stored scalar state"
    );

    // The same change with READ on the new site succeeds.
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            allowed_user,
            "pip368 vlan changed site read",
            "allow",
            "READ",
            other_site,
        ),
    )
    .await?;
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{VLANS}/{vlan}"),
        Some(json!({"site_id": other_site})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "changed-site update status");
    assert_eq!(body["site_id"], json!(other_site.to_string()));

    // The payload has no documented explicit-clear, so an explicit null is an
    // omission and the stored tenant stays attached.
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{VLANS}/{vlan}"),
        Some(json!({"tenant_id": null, "description": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "explicit-null update status");
    assert_eq!(
        body["tenant_id"],
        json!(tenant.to_string()),
        "an explicit null tenant is an omission, not a clear"
    );
    assert_eq!(
        body["description"],
        json!("second description"),
        "a null description is an omission, not a clear"
    );

    // Mutation-only delete of a childless VLAN.
    let (status, _) = request(
        &harness.app,
        &allowed_cookie,
        "DELETE",
        &format!("{VLANS}/{deletable}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "allowed delete status");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlan WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "the deleted row is gone");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Bulk create keeps its actual contract: the request runs in one transaction
/// with one savepoint per item, so an authority refusal refuses the request and
/// persists nothing, while a real unique-constraint conflict stays a per-item
/// error and its siblings persist.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vlan_bulk_create_rolls_back_authority_refusals_and_keeps_savepoints() -> TestResult {
    let harness = isolated_app::harness("pip368_vlan", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (site, _) = seed_site(&pool, "pip368-vlan-bulk-site", "active").await?;
    let (group, _) = seed_group(&pool, "pip368-vlan-bulk-group").await?;
    let (tenant, _) = seed_tenant(&pool, "pip368-vlan-bulk-tenant").await?;
    let (role, _) = seed_role(&pool, "pip368-vlan-bulk-role").await?;

    async fn grant_reference_reads(
        app: &Router,
        admin: &str,
        user: Uuid,
        refs: &[Uuid],
    ) -> TestResult {
        for (index, reference) in refs.iter().copied().enumerate() {
            create_policy(
                app,
                admin,
                inventory_scoped(
                    user,
                    &format!("pip368 vlan bulk reference read {user} {index}"),
                    "allow",
                    "READ",
                    reference,
                ),
            )
            .await?;
        }
        Ok(())
    }

    let (user, username) = seed_restricted_user(&pool, "pip368-vlan-bulk").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(user, "pip368 vlan bulk create", &["CREATE"]),
    )
    .await?;
    grant_reference_reads(
        &harness.app,
        &harness.cookie,
        user,
        &[site, group, tenant, role],
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // Two admitted items in one real group.
    let base_vid = unique_vid();
    let first_vid = base_vid;
    let second_vid = base_vid + 1;
    let conflict_vid = base_vid + 2;
    let first_name = format!("pip368-bulk-a-{}", unique_suffix());
    let second_name = format!("pip368-bulk-b-{}", unique_suffix());
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{VLANS}/bulk"),
        Some(json!({"items": [
            {"vid": first_vid, "name": first_name.clone(), "group_id": group, "site_id": site},
            {"vid": second_vid, "name": second_name.clone(), "group_id": group, "site_id": site}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk create status");
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(2),
        "both items are created: {body}"
    );
    assert_eq!(
        body["errors"].as_array().map(Vec::len),
        Some(0),
        "no item reports an error: {body}"
    );
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlan WHERE group_id = $1")
        .bind(group)
        .fetch_one(&pool)
        .await?;
    assert_eq!(stored, 2, "both rows are stored");

    // A batch whose second item attaches an unreadable role is refused as a
    // request: the original contract has no per-item authorization, and the
    // single transaction persists neither item.
    let (ref_user, ref_username) = seed_restricted_user(&pool, "pip368-vlan-bulk-ref").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(ref_user, "pip368 vlan bulk ref create", &["CREATE"]),
    )
    .await?;
    grant_reference_reads(
        &harness.app,
        &harness.cookie,
        ref_user,
        &[site, group, tenant],
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            ref_user,
            "pip368 vlan bulk refused role",
            "deny",
            "READ",
            role,
        ),
    )
    .await?;
    let ref_cookie = login(&harness.app, &ref_username).await?;
    let refused_a = format!("pip368-bulk-refused-a-{}", unique_suffix());
    let refused_b = format!("pip368-bulk-refused-b-{}", unique_suffix());
    let (status, _) = request(
        &harness.app,
        &ref_cookie,
        "POST",
        &format!("{VLANS}/bulk"),
        Some(json!({"items": [
            {"vid": unique_vid(), "name": refused_a, "site_id": site},
            {"vid": unique_vid(), "name": refused_b, "role_id": role}
        ]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable reference refuses the whole batch"
    );
    let persisted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ipam_vlan WHERE name LIKE 'pip368-bulk-refused-%'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        persisted, 0,
        "a refused batch persists nothing, including its authorized sibling"
    );

    // A real `UNIQUE (group_id, vid)` conflict stays a per-item error while the
    // sibling item persists.
    let conflict_a = format!("pip368-bulk-conflict-a-{}", unique_suffix());
    let conflict_b = format!("pip368-bulk-conflict-b-{}", unique_suffix());
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{VLANS}/bulk"),
        Some(json!({"items": [
            {"vid": conflict_vid, "name": conflict_a, "group_id": group},
            {"vid": conflict_vid, "name": conflict_b, "group_id": group}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk conflict status");
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(1),
        "only the first of the duplicate (group, vid) pair is created: {body}"
    );
    assert_eq!(
        body["errors"].as_array().map(Vec::len),
        Some(1),
        "the duplicate reports its own error: {body}"
    );
    let conflict_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_vlan WHERE group_id = $1 AND vid = $2")
            .bind(group)
            .bind(conflict_vid)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        conflict_rows, 1,
        "the savepoint keeps the successful sibling and rolls back only the conflict"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Delete is decided on the requested identity through the canonical authorizer
/// and then through the shared FK guard: a real inbound prefix blocks it without
/// detaching or cascading anything, the blocker identity is projected only to a
/// caller that may read that prefix row, and the missing-id authority pair keeps
/// its existing contract.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vlan_delete_is_blocked_by_a_real_inbound_prefix() -> TestResult {
    let harness = isolated_app::harness("pip368_vlan", 8).await?;
    let pool = harness.state.db_pool.clone();
    let referenced = seed_vlan(&pool, VlanSeed::new("pip368-vlan-del")).await?;
    let prefix = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_prefix \
         (id, custom_field_data, prefix, status, is_pool, description, _children, _depth, \
          mark_utilized, comments, vlan_id) \
         VALUES ($1, '{}'::jsonb, '10.0.0.0/24'::cidr, 'active', false, '', 0, 0, false, '', $2)",
    )
    .bind(prefix)
    .bind(referenced)
    .execute(&pool)
    .await?;

    // A caller with Delete authority and no READ: the guard's block is refused
    // privately, without naming the referencing row.
    let (private_user, private_username) =
        seed_restricted_user(&pool, "pip368-vlan-del-private").await?;
    typed_policy(
        &pool,
        private_user,
        "pip368 vlan delete private",
        "allow",
        "DELETE",
    )
    .await?;
    let private_cookie = login(&harness.app, &private_username).await?;
    let (status, body) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{VLANS}/{referenced}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "a referenced VLAN is blocked");
    assert_eq!(
        body["code"],
        json!("CONFLICT"),
        "the unreadable blocker stays a private refusal: {body}"
    );
    assert!(
        body["details"].is_null(),
        "the private refusal carries no blocker projection: {body}"
    );
    assert!(
        !body.to_string().contains(&prefix.to_string()),
        "the refusal must not expose the referencing row: {body}"
    );

    // A caller that may also read the prefix sees the structured blocker.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-vlan-del-reader").await?;
    typed_policy(
        &pool,
        reader_user,
        "pip368 vlan delete reader",
        "allow",
        "DELETE",
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(reader_user, "pip368 vlan delete blocker read"),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, body) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{VLANS}/{referenced}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "readable blocker status");
    assert_eq!(body["code"], json!("DELETE_BLOCKED"));
    assert_eq!(body["details"]["total_count"], json!(1));
    assert_eq!(
        body["details"]["blockers"][0]["table"],
        json!("ipam_prefix")
    );
    assert_eq!(
        body["details"]["blockers"][0]["examples"][0]["id"],
        json!(prefix.to_string()),
        "the readable blocker names the prefix that holds the VLAN"
    );

    // The database anchor: the VLAN and the prefix keep their stored link.
    let retained: (i64, Option<Uuid>) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM ipam_vlan WHERE id = $1), \
                (SELECT vlan_id FROM ipam_prefix WHERE id = $2)",
    )
    .bind(referenced)
    .bind(prefix)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        retained,
        (1, Some(referenced)),
        "a blocked delete keeps the VLAN and an unchanged foreign key"
    );

    // Once the referencing row is gone, the same delete succeeds.
    sqlx::query("DELETE FROM ipam_prefix WHERE id = $1")
        .bind(prefix)
        .execute(&pool)
        .await?;
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{VLANS}/{referenced}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlan WHERE id = $1")
        .bind(referenced)
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 0, "an unreferenced VLAN is removed");

    // Delete authority is decided on the requested identity: a caller without a
    // Delete grant is refused even for an id that does not exist, while an
    // authorized caller keeps the existing zero-row 204.
    let missing = Uuid::now_v7();
    let (reader_only_user, reader_only_username) =
        seed_restricted_user(&pool, "pip368-vlan-del-none").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(reader_only_user, "pip368 vlan delete none read"),
    )
    .await?;
    let reader_only_cookie = login(&harness.app, &reader_only_username).await?;
    let (status, _) = request(
        &harness.app,
        &reader_only_cookie,
        "DELETE",
        &format!("{VLANS}/{missing}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "no Delete authority is refused before the row lookup"
    );
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{VLANS}/{missing}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized missing id");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
