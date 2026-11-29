//! PIP-368: VLAN-group reads are filtered by the caller's typed Inventory row
//! predicate, and the materialized polymorphic scope label is resolved through
//! the canonical per-type visible association resolver — a grant for a VLAN group
//! never renders the name of a scope row (Site, Rack, Cluster, …) the caller may
//! not read, while the structural `object_type`/`object_id` pair survives.
//!
//! The route mount is `/api/v1/inventory/vlan_groups`. VLAN-group scoping is
//! derived coarse in the current policy matrix (`ipam.vlangroup` declares no
//! attribute keys and has no explicit policy row), so the typed fixtures below
//! are seeded directly and labelled: that shape is not publicly authorable and
//! the matrix is unchanged. Facet-constrained Site policies, in contrast, stay
//! publicly authorable and are created through the admin policies API.
//!
//! `ipam_vlangroup.vid_ranges` is a real `int4range[]`; the cases assert the
//! stored ranges round-trip unchanged. `_total_vlan_ids` is the NetBox-maintained
//! range-capacity cache, not an identity count: it is seeded as stored and is
//! never exposed as a public field.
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

const VLAN_GROUPS: &str = "/api/v1/inventory/vlan_groups";
const SITES: &str = "/api/v1/inventory/sites";
const VLAN_GROUP_TOKEN: &str = "ipam.vlangroup";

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

/// The public resource-level Inventory READ grant: no typed constraint, so every
/// row of the collection and of every referenced class is readable.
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

/// A typed policy seeded directly. VLAN-group scoping is derived coarse, so the
/// public writer rejects an `object_type`-discriminated policy for it; the
/// fixture is labelled for that reason and the cache is bumped.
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
    .bind(json!({"attributes": {"object_type": VLAN_GROUP_TOKEN}}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await
}

async fn content_type_id(pool: &sqlx::PgPool, app_label: &str, model: &str) -> TestResult<Uuid> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = $1 AND model = $2",
    )
    .bind(app_label)
    .bind(model)
    .fetch_one(pool)
    .await?)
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

async fn seed_rack(pool: &sqlx::PgPool, prefix: &str, site: Uuid) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-rack-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_rack (id, custom_field_data, name, status, serial, width, u_height, \
         desc_units, comments, site_id, description, starting_unit) \
         VALUES ($1, '{}'::jsonb, $2, 'active', '', 19, 42, false, '', $3, '', 1)",
    )
    .bind(id)
    .bind(&name)
    .bind(site)
    .execute(pool)
    .await?;
    Ok((id, name))
}

async fn seed_cluster(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let type_id = Uuid::now_v7();
    let suffix = unique_suffix();
    sqlx::query(
        "INSERT INTO virtualization_clustertype (id, custom_field_data, name, slug, description, \
         comments) VALUES ($1, '{}'::jsonb, $2, $2, '', '')",
    )
    .bind(type_id)
    .bind(format!("{prefix}-clustertype-{suffix}"))
    .execute(pool)
    .await?;
    let id = Uuid::now_v7();
    let name = format!("{prefix}-cluster-{suffix}");
    sqlx::query(
        "INSERT INTO virtualization_cluster (id, custom_field_data, name, comments, type_id, \
         status, description) VALUES ($1, '{}'::jsonb, $2, '', $3, 'active', '')",
    )
    .bind(id)
    .bind(&name)
    .bind(type_id)
    .execute(pool)
    .await?;
    Ok((id, name))
}

async fn seed_tenant(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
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

/// Seed one `ipam_vlangroup` row with its stored scope pair and stored range
/// capacity. The scope type id is the `inventory_content_type` id the domain
/// stores, never a made-up FK target.
async fn seed_group(
    pool: &sqlx::PgPool,
    prefix: &str,
    scope_type: Option<Uuid>,
    scope_id: Option<Uuid>,
    vid_ranges: &[&str],
) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-vlangroup-{}", unique_suffix());
    let ranges: Vec<String> = vid_ranges
        .iter()
        .map(|value| (*value).to_string())
        .collect();
    sqlx::query(
        "INSERT INTO ipam_vlangroup \
         (id, custom_field_data, name, slug, description, vid_ranges, _total_vlan_ids, comments, \
          tags, scope_type_id, scope_id) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', $3::text[]::int4range[], 0, '', '{}', $4, $5)",
    )
    .bind(id)
    .bind(&name)
    .bind(&ranges)
    .bind(scope_type)
    .bind(scope_id)
    .execute(pool)
    .await?;
    Ok((id, name))
}

async fn seed_group_metadata(
    pool: &sqlx::PgPool,
    id: Uuid,
    tenant: Uuid,
    owner: Uuid,
    tag: Uuid,
    description: &str,
) -> TestResult {
    sqlx::query(
        "UPDATE ipam_vlangroup SET tenant_id = $2, owner_id = $3, tags = ARRAY[$4]::text[], \
         description = $5, external_id = 7311 WHERE id = $1",
    )
    .bind(id)
    .bind(tenant)
    .bind(owner)
    .bind(tag.to_string())
    .bind(description)
    .execute(pool)
    .await?;
    Ok(())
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

/// The typed row predicate of the collection, the coarse allow plus a
/// resource-scoped row deny, the no-grant refusal, the single-object allow, the
/// labelled class fixture, the visible scope labels (hidden, restored and
/// facet-gated), the Site facet parity, the non-searchable scope label, the
/// structural scope filters, stored ordering, the empty offset and the detail:
/// every view of one request describes the same filtered set.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vlan_group_read_scope_filters_page_scope_labels_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_vlangroup", 8).await?;
    let pool = harness.state.db_pool.clone();
    let site_type = content_type_id(&pool, "dcim", "site").await?;
    let rack_type = content_type_id(&pool, "dcim", "rack").await?;
    let cluster_type = content_type_id(&pool, "virtualization", "cluster").await?;

    let (visible_site, visible_site_name) =
        seed_site(&pool, "pip368-vlangroup-site", "active").await?;
    let (planned_site, planned_site_name) =
        seed_site(&pool, "pip368-vlangroup-site-planned", "planned").await?;
    let (rack_site, _) = seed_site(&pool, "pip368-vlangroup-site-rack", "active").await?;
    let (rack, rack_name) = seed_rack(&pool, "pip368-vlangroup", rack_site).await?;
    let (cluster, cluster_name) = seed_cluster(&pool, "pip368-vlangroup").await?;
    let tenant = seed_tenant(&pool, "pip368-vlangroup").await?;
    let owner = seed_owner(&pool, "pip368-vlangroup").await?;
    let tag = seed_tag(&pool, "pip368-vlangroup").await?;

    let (readable, readable_name) = seed_group(
        &pool,
        "pip368-vlangroup-readable",
        Some(site_type),
        Some(visible_site),
        &["[100,200)", "[300,399)"],
    )
    .await?;
    seed_group_metadata(&pool, readable, tenant, owner, tag, "scoped group").await?;
    let second = seed_group(
        &pool,
        "pip368-vlangroup-second",
        Some(site_type),
        Some(visible_site),
        &[],
    )
    .await?;
    let row_denied = seed_group(
        &pool,
        "pip368-vlangroup-denied",
        Some(rack_type),
        Some(rack),
        &[],
    )
    .await?;
    let planned = seed_group(
        &pool,
        "pip368-vlangroup-planned",
        Some(site_type),
        Some(planned_site),
        &[],
    )
    .await?;
    let clustered = seed_group(
        &pool,
        "pip368-vlangroup-cluster",
        Some(cluster_type),
        Some(cluster),
        &[],
    )
    .await?;
    let racked = seed_group(
        &pool,
        "pip368-vlangroup-rack",
        Some(rack_type),
        Some(rack),
        &[],
    )
    .await?;
    let global = seed_group(&pool, "pip368-vlangroup-global", None, None, &[]).await?;
    // A registered scope type whose target row is gone: the pair survives, the
    // label cannot be rendered, and the VLAN-group row stays visible.
    let dangling = seed_group(
        &pool,
        "pip368-vlangroup-dangling",
        Some(site_type),
        Some(Uuid::now_v7()),
        &[],
    )
    .await?;
    // A scope type id that no registered content type names: fail closed with no
    // label and no raw lookup, never a refused parent row.
    let unknown = seed_group(
        &pool,
        "pip368-vlangroup-unknown",
        Some(Uuid::now_v7()),
        Some(Uuid::now_v7()),
        &[],
    )
    .await?;
    let dangling_target: Uuid =
        sqlx::query_scalar("SELECT scope_id FROM ipam_vlangroup WHERE id = $1")
            .bind(dangling.0)
            .fetch_one(&pool)
            .await?;
    let unknown_target: Uuid =
        sqlx::query_scalar("SELECT scope_id FROM ipam_vlangroup WHERE id = $1")
            .bind(unknown.0)
            .fetch_one(&pool)
            .await?;

    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlangroup")
        .fetch_one(&pool)
        .await?;

    // Coarse allow plus a resource-scoped row deny: one row disappears, no other
    // grant or constraint masks either side.
    let (user, username) = seed_restricted_user(&pool, "pip368-vlangroup-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, &format!("pip368 vlangroup read {user}")),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 vlangroup row deny {user}"),
            "deny",
            "READ",
            row_denied.0,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;
    let expected_visible = (db_total - 1) as u64;

    let page = get_json(&harness.app, &cookie, &format!("{VLAN_GROUPS}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored VLAN group except the denied row is visible"
    );
    assert!(!item_ids(&page).contains(&row_denied.0.to_string()));
    for (visible_id, visible_name) in [
        (readable, readable_name.as_str()),
        (second.0, second.1.as_str()),
        (planned.0, planned.1.as_str()),
        (clustered.0, clustered.1.as_str()),
        (racked.0, racked.1.as_str()),
        (global.0, global.1.as_str()),
        (dangling.0, dangling.1.as_str()),
        (unknown.0, unknown.1.as_str()),
    ] {
        assert!(
            item_ids(&page).contains(&visible_id.to_string()),
            "an authorized row stays visible: {visible_name}"
        );
    }

    let readable_item = item(&page, readable).expect("the readable row is in the page");
    assert_eq!(readable_item["name"], json!(readable_name.as_str()));
    assert_eq!(readable_item["slug"], json!(readable_name.as_str()));
    assert_eq!(
        readable_item["vid_ranges"],
        json!(["[100,200)", "[300,399)"]),
        "the stored int4range[] array round-trips unchanged"
    );
    assert_eq!(readable_item["tenant_id"], json!(tenant.to_string()));
    assert_eq!(readable_item["owner_id"], json!(owner.to_string()));
    assert_eq!(readable_item["tags"], json!([tag.to_string()]));
    assert_eq!(readable_item["description"], json!("scoped group"));
    assert_eq!(
        readable_item["external_id"],
        json!(7311),
        "the stored import identity is projected as stored"
    );
    assert_eq!(
        readable_item["scope"],
        json!({
            "object_type": "dcim.site",
            "object_id": visible_site.to_string(),
            "label": visible_site_name.as_str(),
        }),
        "an unrestricted caller reads the scope label"
    );
    assert!(
        readable_item.get("tenant_name").is_none()
            && readable_item.get("owner_name").is_none()
            && readable_item.get("vlan_count").is_none()
            && readable_item.get("_total_vlan_ids").is_none(),
        "the response exposes no tenant/owner label and no child count: {readable_item}"
    );
    assert_eq!(
        item(&page, global.0).expect("the global row is in the page")["scope"],
        Value::Null,
        "a global group carries no scope pair"
    );
    let racked_item = item(&page, racked.0).expect("the rack-scoped row is in the page");
    assert_eq!(racked_item["scope"]["object_type"], json!("dcim.rack"));
    assert_eq!(racked_item["scope"]["object_id"], json!(rack.to_string()));
    let rack_label = racked_item["scope"]["label"]
        .as_str()
        .expect("a readable rack renders its label");
    assert!(
        rack_label.contains(&rack_name),
        "the rack label names the referenced row: {rack_label}"
    );
    let racked = item(&page, clustered.0).expect("the cluster-scoped row is in the page");
    assert_eq!(
        racked["scope"]["object_type"],
        json!("virtualization.cluster")
    );
    assert_eq!(racked["scope"]["object_id"], json!(cluster.to_string()));
    assert_eq!(racked["scope"]["label"], json!(cluster_name));
    let dangling_item = item(&page, dangling.0).expect("the dangling-scope row is visible");
    assert_eq!(
        dangling_item["scope"],
        json!({
            "object_type": "dcim.site",
            "object_id": dangling_target.to_string(),
            "label": null,
        }),
        "a missing target keeps the structural type/id and withholds only the label"
    );
    let unknown_item = item(&page, unknown.0).expect("the unknown-scope row is visible");
    assert_eq!(
        unknown_item["scope"]["object_id"],
        json!(unknown_target.to_string())
    );
    assert_eq!(
        unknown_item["scope"]["label"],
        Value::Null,
        "an unknown scope type yields no label"
    );

    // Search runs over the projected row columns only: the scope label is
    // resolved after SQL and stays non-searchable.
    let searched_name = get_json(
        &harness.app,
        &cookie,
        &format!("{VLAN_GROUPS}?search={readable_name}&limit=100"),
    )
    .await?;
    assert_eq!(item_ids(&searched_name), vec![readable.to_string()]);
    for name in [visible_site_name.as_str(), planned_site_name.as_str()] {
        let searched_label = get_json(
            &harness.app,
            &cookie,
            &format!("{VLAN_GROUPS}?search={name}&limit=100"),
        )
        .await?;
        assert_eq!(
            total(&searched_label),
            0,
            "a scope label is not a searchable column: {name}"
        );
    }
    let searched_dangling = get_json(
        &harness.app,
        &cookie,
        &format!("{VLAN_GROUPS}?search={}&limit=100", dangling.1),
    )
    .await?;
    assert_eq!(
        item_ids(&searched_dangling),
        vec![dangling.0.to_string()],
        "a missing scope target neither hides nor breaks its parent row"
    );

    // The structural filters still name the stored columns of the visible set.
    let by_site = get_json(
        &harness.app,
        &cookie,
        &format!("{VLAN_GROUPS}?scope_id={visible_site}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&by_site),
        2,
        "the scope filter selects its two visible rows"
    );
    let by_site_type = get_json(
        &harness.app,
        &cookie,
        &format!("{VLAN_GROUPS}?scope_type_id={site_type}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&by_site_type),
        4,
        "the scope-type filter selects every visible site-scoped row"
    );
    let by_tenant = get_json(
        &harness.app,
        &cookie,
        &format!("{VLAN_GROUPS}?tenant_id={tenant}&limit=100"),
    )
    .await?;
    assert_eq!(item_ids(&by_tenant), vec![readable.to_string()]);
    let by_owner = get_json(
        &harness.app,
        &cookie,
        &format!("{VLAN_GROUPS}?owner_id={owner}&limit=100"),
    )
    .await?;
    assert_eq!(item_ids(&by_owner), vec![readable.to_string()]);

    // Stored ordering over the filtered set, compared with the database itself.
    let expected_asc: Vec<String> =
        sqlx::query_scalar("SELECT id::text FROM ipam_vlangroup WHERE id <> $1 ORDER BY name ASC")
            .bind(row_denied.0)
            .fetch_all(&pool)
            .await?;
    let ascending = get_json(
        &harness.app,
        &cookie,
        &format!("{VLAN_GROUPS}?sort=name&order=asc&limit=100"),
    )
    .await?;
    assert_eq!(item_ids(&ascending), expected_asc);
    let expected_desc: Vec<String> =
        sqlx::query_scalar("SELECT id::text FROM ipam_vlangroup WHERE id <> $1 ORDER BY name DESC")
            .bind(row_denied.0)
            .fetch_all(&pool)
            .await?;
    let descending = get_json(
        &harness.app,
        &cookie,
        &format!("{VLAN_GROUPS}?sort=name&order=desc&limit=100"),
    )
    .await?;
    assert_eq!(item_ids(&descending), expected_desc);
    assert_eq!(
        total(&ascending),
        expected_visible,
        "ordering never changes the filtered total"
    );

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{VLAN_GROUPS}?limit=1&offset=100"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(
            &harness.app,
            &cookie,
            &format!("{VLAN_GROUPS}/{}", row_denied.0)
        )
        .await?,
        StatusCode::NOT_FOUND,
        "a hidden row reads as missing"
    );
    let detail = get_json(
        &harness.app,
        &cookie,
        &format!("{VLAN_GROUPS}/{}", readable),
    )
    .await?;
    assert_eq!(detail["id"], json!(readable.to_string()));
    assert_eq!(detail["vid_ranges"], json!(["[100,200)", "[300,399)"]));
    assert_eq!(
        detail["scope"], readable_item["scope"],
        "the detail and the batch list resolve the same scope"
    );

    // A single-object READ allow with no coarse grant admits exactly its row; the
    // scope label needs its own class read and is withheld here.
    let (scoped_user, scoped_username) =
        seed_restricted_user(&pool, "pip368-vlangroup-scoped").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            scoped_user,
            &format!("pip368 vlangroup row read {scoped_user}"),
            "allow",
            "READ",
            readable,
        ),
    )
    .await?;
    let scoped_cookie = login(&harness.app, &scoped_username).await?;
    let scoped_page = get_json(
        &harness.app,
        &scoped_cookie,
        &format!("{VLAN_GROUPS}?limit=100"),
    )
    .await?;
    assert_eq!(
        item_ids(&scoped_page),
        vec![readable.to_string()],
        "a single-object read grant admits only its row"
    );
    let scoped_item = item(&scoped_page, readable).expect("the allowed row is in the page");
    assert_eq!(
        scoped_item["scope"],
        json!({
            "object_type": "dcim.site",
            "object_id": visible_site.to_string(),
            "label": null,
        }),
        "a scope the caller cannot read keeps its pair and loses its label"
    );
    let scoped_detail = get_json(
        &harness.app,
        &scoped_cookie,
        &format!("{VLAN_GROUPS}/{}", readable),
    )
    .await?;
    assert_eq!(
        scoped_detail["scope"], scoped_item["scope"],
        "the detail withholds exactly the label the list withholds"
    );
    let scoped_search = get_json(
        &harness.app,
        &scoped_cookie,
        &format!("{VLAN_GROUPS}?search={visible_site_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&scoped_search),
        0,
        "a withheld label is not leaked by search"
    );

    // Class fixture: a typed READ allow for this object_type admits the whole
    // class without any coarse Inventory read. Seeded directly because this
    // type's scoping is derived coarse; the fixture is not publicly authorable.
    let (class_user, class_username) =
        seed_restricted_user(&pool, "pip368-vlangroup-class").await?;
    typed_policy(
        &pool,
        class_user,
        &format!("pip368 vlangroup class read {class_user}"),
        "allow",
        "READ",
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = get_json(
        &harness.app,
        &class_cookie,
        &format!("{VLAN_GROUPS}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );
    assert_eq!(
        item(&class_page, readable).expect("the class page holds every row")["scope"]["label"],
        Value::Null,
        "the class grant does not carry a Site read"
    );

    // No applicable grant at all is refused, not rendered as an empty page and
    // not as a hidden row.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-vlangroup-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    assert_eq!(
        get_status(&harness.app, &none_cookie, VLAN_GROUPS).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_status(
            &harness.app,
            &none_cookie,
            &format!("{VLAN_GROUPS}/{}", readable)
        )
        .await?,
        StatusCode::FORBIDDEN
    );

    // The scope label is the referenced row's own facet-aware class scope: a
    // facet-constrained Site READ deny withholds that site's label only, while
    // an admitted site still renders its label and the Sites collection hides the
    // same planned row.
    let (facet_user, facet_username) =
        seed_restricted_user(&pool, "pip368-vlangroup-facet").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(
            facet_user,
            &format!("pip368 vlangroup facet read {facet_user}"),
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        facet_deny(
            facet_user,
            &format!("pip368 vlangroup planned site deny {facet_user}"),
            "dcim.site",
            "status",
            "planned",
        ),
    )
    .await?;
    let facet_cookie = login(&harness.app, &facet_username).await?;
    let facet_page = get_json(
        &harness.app,
        &facet_cookie,
        &format!("{VLAN_GROUPS}?limit=100"),
    )
    .await?;
    let planned_item = item(&facet_page, planned.0).expect("the planned-scope row stays visible");
    assert_eq!(
        planned_item["scope"],
        json!({
            "object_type": "dcim.site",
            "object_id": planned_site.to_string(),
            "label": null,
        }),
        "a facet-hidden site withholds its label and keeps the pair"
    );
    assert_eq!(
        item(&facet_page, readable).expect("the active-scope row stays visible")["scope"]["label"],
        json!(visible_site_name.as_str()),
        "an admitted site restores its label"
    );
    let facet_planned_detail = get_json(
        &harness.app,
        &facet_cookie,
        &format!("{VLAN_GROUPS}/{}", planned.0),
    )
    .await?;
    assert_eq!(
        facet_planned_detail["scope"], planned_item["scope"],
        "the detail agrees with the batch label decision"
    );
    let site_parity = get_json(&harness.app, &facet_cookie, &format!("{SITES}?limit=100")).await?;
    let site_ids = item_ids(&site_parity);
    assert!(
        site_ids.contains(&visible_site.to_string()),
        "the Sites collection shows the admitted site"
    );
    assert!(
        !site_ids.contains(&planned_site.to_string()),
        "the Sites collection hides the same planned site whose label is withheld"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Writers
// ---------------------------------------------------------------------------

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

/// One object-scoped READ allow per reference row a writer must decide.
async fn grant_object_reads(
    app: &Router,
    admin: &str,
    user: Uuid,
    label: &str,
    resources: &[Uuid],
) -> TestResult {
    for (index, resource) in resources.iter().copied().enumerate() {
        create_policy(
            app,
            admin,
            inventory_scoped(
                user,
                &format!("pip368 vlangroup {label} read {user} {index}"),
                "allow",
                "READ",
                resource,
            ),
        )
        .await?;
    }
    Ok(())
}

/// Write the columns other owners own: the owner, the tag catalogue value, the
/// custom-field document, the comments and the import watermark. No REST payload
/// may change them.
async fn seed_group_owned_metadata(
    pool: &sqlx::PgPool,
    id: Uuid,
    tenant: Uuid,
    owner: Uuid,
    tag: Uuid,
    description: &str,
    synced_at: chrono::DateTime<chrono::Utc>,
) -> TestResult {
    sqlx::query(
        "UPDATE ipam_vlangroup SET tenant_id = $2, owner_id = $3, tags = ARRAY[$4]::text[], \
         description = $5, external_id = 8411, \
         custom_field_data = '{\"group_note\":\"kept\"}'::jsonb, \
         comments = 'owned elsewhere', piping_synced_at = $6 WHERE id = $1",
    )
    .bind(id)
    .bind(tenant)
    .bind(owner)
    .bind(tag.to_string())
    .bind(description)
    .bind(synced_at)
    .execute(pool)
    .await?;
    Ok(())
}

async fn group_rows_named(pool: &sqlx::PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM ipam_vlangroup WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

/// Create is decided on the candidate row and on the scope and Tenant it
/// attaches: the labelled typed conditional Create and the public coarse Create
/// both work with exactly those reference reads, a typed Create deny, a missing
/// Create grant or an unreadable/absent reference persists nothing, and the
/// stored row keeps the payload's own columns only.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vlan_group_writer_create_authority_and_references() -> TestResult {
    let harness = isolated_app::harness("pip368_vlangroup", 8).await?;
    let pool = harness.state.db_pool.clone();
    let site_type = content_type_id(&pool, "dcim", "site").await?;
    let cluster_type = content_type_id(&pool, "virtualization", "cluster").await?;
    let (site, site_name) = seed_site(&pool, "pip368-vlangroup-wsite", "active").await?;
    let (cluster, cluster_name) = seed_cluster(&pool, "pip368-vlangroup-wcluster").await?;
    let tenant = seed_tenant(&pool, "pip368-vlangroup-wtenant").await?;
    let scope = json!({"object_type": "dcim.site", "object_id": site.to_string()});

    // The labelled typed conditional Create: `ipam.vlangroup` scoping is derived
    // coarse, so this row is seeded directly and is not publicly authorable.
    let (user, username) = seed_restricted_user(&pool, "pip368-vlangroup-wcond").await?;
    typed_policy(
        &pool,
        user,
        &format!("pip368 vlangroup conditional create {user}"),
        "allow",
        "CREATE",
    )
    .await?;
    grant_object_reads(
        &harness.app,
        &harness.cookie,
        user,
        "conditional",
        &[site, tenant],
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;
    let name = format!("pip368-vlangroup-wcond-{}", unique_suffix());
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        VLAN_GROUPS,
        Some(json!({
            "name": name,
            "vid_ranges": ["[100,200)"],
            "scope": scope,
            "tenant_id": tenant,
            "description": "conditional create"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create: {body}");
    assert_eq!(body["name"], json!(name.as_str()));
    assert_eq!(body["slug"], json!(name.as_str()));
    assert_eq!(body["vid_ranges"], json!(["[100,200)"]));
    assert_eq!(body["tenant_id"], json!(tenant.to_string()));
    assert_eq!(body["description"], json!("conditional create"));
    assert_eq!(
        body["scope"],
        json!({
            "object_type": "dcim.site",
            "object_id": site.to_string(),
            "label": site_name.as_str(),
        }),
        "an attached readable scope renders its label: {body}"
    );
    let created = Uuid::parse_str(body["id"].as_str().ok_or("created id")?)?;
    let stored: (
        Vec<String>,
        i64,
        Option<Uuid>,
        Option<Uuid>,
        String,
        Option<Uuid>,
        Value,
        String,
        Option<i64>,
        Vec<String>,
    ) = sqlx::query_as(
        "SELECT vid_ranges::text[], _total_vlan_ids, scope_id, scope_type_id, comments, \
         owner_id, custom_field_data, description, external_id, tags \
         FROM ipam_vlangroup WHERE id = $1",
    )
    .bind(created)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored.0, vec!["[100,200)".to_string()]);
    assert_eq!(
        stored.1, 0,
        "the range-capacity cache keeps its create default"
    );
    assert_eq!(
        (stored.2, stored.3),
        (Some(site), Some(site_type)),
        "the stored pair is the actual local scope row and its real type id"
    );
    assert_eq!(stored.4, "", "comments keep their schema default");
    assert_eq!(stored.5, None, "the payload sets no owner");
    assert_eq!(
        stored.6,
        json!({}),
        "the custom-field document keeps its default"
    );
    assert_eq!(stored.7, "conditional create");
    assert_eq!(stored.8, None, "no import identity is written");
    assert!(stored.9.is_empty(), "the created row starts untagged");

    // The public coarse resource-level Create grant is sufficient on its own,
    // given readable references; omitted payload columns stay stored defaults.
    let (coarse_user, coarse_username) =
        seed_restricted_user(&pool, "pip368-vlangroup-wcoarse").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            coarse_user,
            &format!("pip368 vlangroup coarse create {coarse_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    grant_object_reads(
        &harness.app,
        &harness.cookie,
        coarse_user,
        "coarse",
        &[site, tenant, cluster],
    )
    .await?;
    let coarse_cookie = login(&harness.app, &coarse_username).await?;
    let coarse_name = format!("pip368-vlangroup-wcoarse-{}", unique_suffix());
    let (status, coarse_body) = request(
        &harness.app,
        &coarse_cookie,
        "POST",
        VLAN_GROUPS,
        Some(json!({"name": coarse_name, "scope": scope})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "public coarse create: {coarse_body}"
    );
    assert_eq!(
        coarse_body["vid_ranges"],
        json!([]),
        "an omitted range list is stored empty"
    );
    assert_eq!(
        coarse_body["description"],
        json!(""),
        "the response is the stored row: the NOT NULL description keeps its empty default"
    );
    assert_eq!(coarse_body["tenant_id"], Value::Null);
    assert_eq!(coarse_body["owner_id"], Value::Null);

    // A second allowed scope token resolves through the same registry path, so
    // the writer is not limited to one hand-picked scope class.
    let cluster_scope_name = format!("pip368-vlangroup-wcluster-scope-{}", unique_suffix());
    let (status, cluster_body) = request(
        &harness.app,
        &coarse_cookie,
        "POST",
        VLAN_GROUPS,
        Some(json!({
            "name": cluster_scope_name,
            "scope": {"object_type": "virtualization.cluster", "object_id": cluster.to_string()}
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "cluster-scoped create: {cluster_body}"
    );
    assert_eq!(
        cluster_body["scope"]["object_type"],
        json!("virtualization.cluster")
    );
    assert_eq!(
        cluster_body["scope"]["label"],
        json!(cluster_name.as_str()),
        "the granted cluster READ renders its label"
    );
    let cluster_id = Uuid::parse_str(cluster_body["id"].as_str().ok_or("cluster id")?)?;
    let cluster_pair: (Option<Uuid>, Option<Uuid>) =
        sqlx::query_as("SELECT scope_type_id, scope_id FROM ipam_vlangroup WHERE id = $1")
            .bind(cluster_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(cluster_pair, (Some(cluster_type), Some(cluster)));

    // The same public coarse Create with a labelled typed CREATE deny refuses.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-vlangroup-wdeny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            &format!("pip368 vlangroup coarse create deny {denied_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        &format!("pip368 vlangroup create deny {denied_user}"),
        "deny",
        "CREATE",
    )
    .await?;
    grant_object_reads(
        &harness.app,
        &harness.cookie,
        denied_user,
        "denied",
        &[site, tenant],
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let denied_name = format!("pip368-vlangroup-wdeny-{}", unique_suffix());
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        VLAN_GROUPS,
        Some(json!({"name": denied_name, "scope": scope})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed create deny status");
    assert_eq!(group_rows_named(&pool, &denied_name).await?, 0);

    // No Create grant at all persists nothing, with readable references.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-vlangroup-wnocreate").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(
            reader_user,
            &format!("pip368 vlangroup no-create read {reader_user}"),
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let unprivileged_name = format!("pip368-vlangroup-wnocreate-{}", unique_suffix());
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        VLAN_GROUPS,
        Some(json!({"name": unprivileged_name, "scope": scope})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no-create status");
    assert_eq!(group_rows_named(&pool, &unprivileged_name).await?, 0);

    // Create is granted, but the attached scope row is not readable.
    let (scope_user, scope_username) =
        seed_restricted_user(&pool, "pip368-vlangroup-wscope").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            scope_user,
            &format!("pip368 vlangroup scope create {scope_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(
            scope_user,
            &format!("pip368 vlangroup scope read {scope_user}"),
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            scope_user,
            &format!("pip368 vlangroup refused scope {scope_user}"),
            "deny",
            "READ",
            site,
        ),
    )
    .await?;
    let scope_cookie = login(&harness.app, &scope_username).await?;
    let refused_scope_name = format!("pip368-vlangroup-wscope-{}", unique_suffix());
    let (status, _) = request(
        &harness.app,
        &scope_cookie,
        "POST",
        VLAN_GROUPS,
        Some(json!({"name": refused_scope_name, "scope": scope})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable scope refuses the create"
    );
    assert_eq!(group_rows_named(&pool, &refused_scope_name).await?, 0);

    // The same Create with a readable scope but an unreadable Tenant refuses.
    let (tenant_user, tenant_username) =
        seed_restricted_user(&pool, "pip368-vlangroup-wtenantref").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            tenant_user,
            &format!("pip368 vlangroup tenant create {tenant_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(
            tenant_user,
            &format!("pip368 vlangroup tenant read {tenant_user}"),
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            tenant_user,
            &format!("pip368 vlangroup refused tenant {tenant_user}"),
            "deny",
            "READ",
            tenant,
        ),
    )
    .await?;
    let tenant_cookie = login(&harness.app, &tenant_username).await?;
    let refused_tenant_name = format!("pip368-vlangroup-wtenantref-{}", unique_suffix());
    let (status, _) = request(
        &harness.app,
        &tenant_cookie,
        "POST",
        VLAN_GROUPS,
        Some(json!({"name": refused_tenant_name, "scope": scope, "tenant_id": tenant})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Tenant refuses the create"
    );
    assert_eq!(group_rows_named(&pool, &refused_tenant_name).await?, 0);

    // A scope row that does not exist is a refused payload, not a stored NULL
    // and not a database error.
    let missing_target = Uuid::now_v7();
    let missing_name = format!("pip368-vlangroup-wmissing-{}", unique_suffix());
    let (status, body) = request(
        &harness.app,
        &coarse_cookie,
        "POST",
        VLAN_GROUPS,
        Some(json!({
            "name": missing_name,
            "scope": {"object_type": "dcim.site", "object_id": missing_target.to_string()}
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "missing scope: {body}");
    assert!(
        body.to_string().contains("scope does not exist"),
        "unexpected missing-scope refusal: {body}"
    );
    assert_eq!(group_rows_named(&pool, &missing_name).await?, 0);

    // An unsupported scope token is validation, refused before any write.
    let unsupported_name = format!("pip368-vlangroup-wunsupported-{}", unique_suffix());
    let (status, body) = request(
        &harness.app,
        &coarse_cookie,
        "POST",
        VLAN_GROUPS,
        Some(json!({
            "name": unsupported_name,
            "scope": {"object_type": "dcim.device", "object_id": missing_target.to_string()}
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unsupported token: {body}");
    assert!(
        body.to_string().contains("Unsupported object_type"),
        "unexpected unsupported-scope refusal: {body}"
    );
    assert_eq!(group_rows_named(&pool, &unsupported_name).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the locked stored/candidate row: an
/// object-scoped UPDATE deny leaves scalar and reference state untouched, a
/// mutation-only update needs no standalone READ and echoes the unchanged
/// unreadable scope with its structural pair and a `null` label, a changed scope
/// needs its own READ and rolls the whole statement back when refused, and the
/// stored owner, tags, custom fields, comments and import metadata survive.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vlan_group_writer_update_and_delete_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_vlangroup", 8).await?;
    let pool = harness.state.db_pool.clone();
    let site_type = content_type_id(&pool, "dcim", "site").await?;
    let (site, _) = seed_site(&pool, "pip368-vlangroup-mutsite", "active").await?;
    let (other_site, _) = seed_site(&pool, "pip368-vlangroup-mutsite-b", "active").await?;
    let (control_site, control_site_name) =
        seed_site(&pool, "pip368-vlangroup-mutsite-c", "active").await?;
    let tenant = seed_tenant(&pool, "pip368-vlangroup-muttenant").await?;
    let owner = seed_owner(&pool, "pip368-vlangroup-mutowner").await?;
    let tag = seed_tag(&pool, "pip368-vlangroup-muttag").await?;
    let (group, group_name) = seed_group(
        &pool,
        "pip368-vlangroup-mut",
        Some(site_type),
        Some(site),
        &["[100,200)"],
    )
    .await?;
    let synced_at = chrono::Utc::now().trunc_subsecs(6);
    seed_group_owned_metadata(
        &pool,
        group,
        tenant,
        owner,
        tag,
        "stored description",
        synced_at,
    )
    .await?;
    let (spare, _) = seed_group(&pool, "pip368-vlangroup-spare", None, None, &[]).await?;

    // A broad UPDATE allow with a labelled typed UPDATE deny on this class.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-vlangroup-mutdeny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            &format!("pip368 vlangroup update deny broad {denied_user}"),
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        &format!("pip368 vlangroup update deny {denied_user}"),
        "deny",
        "UPDATE",
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "PUT",
        &format!("{VLAN_GROUPS}/{group}"),
        Some(json!({"name": "denied rewrite", "scope": {"object_type": "dcim.site", "object_id": other_site.to_string()}})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let kept: (String, Option<Uuid>, String, Vec<String>) = sqlx::query_as(
        "SELECT name, scope_id, description, vid_ranges::text[] FROM ipam_vlangroup WHERE id = $1",
    )
    .bind(group)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        kept,
        (
            group_name.clone(),
            Some(site),
            "stored description".to_string(),
            vec!["[100,200)".to_string()]
        ),
        "a denied update changes neither scalar nor pair"
    );

    // Mutation-only authority: typed UPDATE and DELETE allows, no standalone
    // READ grant and no READ on the unchanged scope or Tenant.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-vlangroup-mutallow").await?;
    typed_policy(
        &pool,
        allowed_user,
        &format!("pip368 vlangroup update allow {allowed_user}"),
        "allow",
        "UPDATE",
    )
    .await?;
    typed_policy(
        &pool,
        allowed_user,
        &format!("pip368 vlangroup delete allow {allowed_user}"),
        "allow",
        "DELETE",
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{VLAN_GROUPS}/{group}"),
        Some(json!({"description": "first description"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "mutation-only update status: {body}"
    );
    assert_eq!(
        body["description"],
        json!("first description"),
        "the stored row is echoed"
    );
    assert_eq!(body["name"], json!(group_name.as_str()));
    assert_eq!(
        body["scope"],
        json!({
            "object_type": "dcim.site",
            "object_id": site.to_string(),
            "label": Value::Null,
        }),
        "an unchanged unreadable scope keeps its type and id and only hides the label: {body}"
    );
    assert_eq!(body["tenant_id"], json!(tenant.to_string()));

    let preserved: (
        Option<Uuid>,
        Vec<String>,
        Value,
        Option<i64>,
        String,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT owner_id, tags, custom_field_data, external_id, comments, piping_synced_at \
         FROM ipam_vlangroup WHERE id = $1",
    )
    .bind(group)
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
        json!({"group_note": "kept"}),
        "a payload without custom fields must not rewrite the stored column"
    );
    assert_eq!(preserved.3, Some(8411), "import metadata survives");
    assert_eq!(preserved.4, "owned elsewhere", "comments survive");
    assert_eq!(preserved.5, Some(synced_at), "the watermark survives");

    // The stored int4range[] array round-trips unchanged, and the range-capacity
    // cache is not recomputed by a payload write.
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{VLAN_GROUPS}/{group}"),
        Some(json!({"vid_ranges": ["[300,400)", "[500,600)"]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "range update status: {body}");
    assert_eq!(body["vid_ranges"], json!(["[300,400)", "[500,600)"]));
    let ranges: (Vec<String>, i64) = sqlx::query_as(
        "SELECT vid_ranges::text[], _total_vlan_ids FROM ipam_vlangroup WHERE id = $1",
    )
    .bind(group)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        ranges,
        (vec!["[300,400)".to_string(), "[500,600)".to_string()], 0),
        "the ranges round-trip and the capacity cache keeps its stored value"
    );

    // A changed scope the caller may not read is refused, and the scalar the same
    // payload carries is rolled back with it.
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            allowed_user,
            &format!("pip368 vlangroup refused new scope {allowed_user}"),
            "deny",
            "READ",
            other_site,
        ),
    )
    .await?;
    let (status, _) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{VLAN_GROUPS}/{group}"),
        Some(json!({
            "scope": {"object_type": "dcim.site", "object_id": other_site.to_string()},
            "description": "rolled back"
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "changed-scope reference denial status"
    );
    let after_refusal: (Option<Uuid>, String) =
        sqlx::query_as("SELECT scope_id, description FROM ipam_vlangroup WHERE id = $1")
            .bind(group)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        after_refusal,
        (Some(site), "first description".to_string()),
        "a refused change keeps the stored pair and scalar"
    );

    // The same change with a narrow READ on a different, non-denied scope
    // succeeds, and the mutation echo renders that label.
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            allowed_user,
            &format!("pip368 vlangroup allowed new scope {allowed_user}"),
            "allow",
            "READ",
            control_site,
        ),
    )
    .await?;
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{VLAN_GROUPS}/{group}"),
        Some(json!({
            "scope": {"object_type": "dcim.site", "object_id": control_site.to_string()}
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "allowed scope change status: {body}"
    );
    assert_eq!(
        body["scope"],
        json!({
            "object_type": "dcim.site",
            "object_id": control_site.to_string(),
            "label": control_site_name.as_str(),
        }),
        "the echoed stored pair resolves through the visible scope mapper"
    );

    // An explicit `null` scope or description is not a documented clear: the
    // stored pair and scalar are kept.
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{VLAN_GROUPS}/{group}"),
        Some(json!({"scope": null, "description": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "null omission status: {body}");
    assert_eq!(
        body["description"],
        json!("first description"),
        "no payload field clears the stored description"
    );
    assert_eq!(body["scope"]["object_id"], json!(control_site.to_string()));
    assert_eq!(body["name"], json!(group_name.as_str()));

    // Delete authority is decided separately: a denied delete keeps the row, an
    // authorized delete removes it.
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            denied_user,
            &format!("pip368 vlangroup delete deny {denied_user}"),
            "deny",
            "DELETE",
            spare,
        ),
    )
    .await?;
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "DELETE",
        &format!("{VLAN_GROUPS}/{spare}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let kept_spare: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlangroup WHERE id = $1")
        .bind(spare)
        .fetch_one(&pool)
        .await?;
    assert_eq!(kept_spare, 1, "a denied delete keeps the row");

    let (status, _) = request(
        &harness.app,
        &allowed_cookie,
        "DELETE",
        &format!("{VLAN_GROUPS}/{spare}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete status");
    let removed: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlangroup WHERE id = $1")
        .bind(spare)
        .fetch_one(&pool)
        .await?;
    assert_eq!(removed, 0, "an authorized delete removes the row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Bulk create keeps its actual contract: one transaction, all candidate and
/// reference decisions before the first insert, one savepoint per item, so an
/// authority refusal refuses the request and persists nothing, while a real
/// `UNIQUE (scope_type_id, scope_id, name)` conflict stays a per-item error and
/// its sibling persists.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vlan_group_writer_bulk_authority_and_savepoints() -> TestResult {
    let harness = isolated_app::harness("pip368_vlangroup", 8).await?;
    let pool = harness.state.db_pool.clone();
    let site_type = content_type_id(&pool, "dcim", "site").await?;
    let (site, _) = seed_site(&pool, "pip368-vlangroup-bulksite", "active").await?;
    let scope = json!({"object_type": "dcim.site", "object_id": site.to_string()});

    let (user, username) = seed_restricted_user(&pool, "pip368-vlangroup-bulk").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            user,
            &format!("pip368 vlangroup bulk create {user}"),
            &["CREATE"],
        ),
    )
    .await?;
    grant_object_reads(&harness.app, &harness.cookie, user, "bulk", &[site]).await?;
    let cookie = login(&harness.app, &username).await?;

    let suffix = unique_suffix();
    let first = format!("pip368-vlangroup-bulk-a-{suffix}");
    let second = format!("pip368-vlangroup-bulk-b-{suffix}");
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{VLAN_GROUPS}/bulk"),
        Some(json!({"items": [
            {"name": first.clone(), "scope": scope, "vid_ranges": ["[700,710)"]},
            {"name": second.clone(), "scope": scope}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk create status: {body}");
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(2),
        "both admitted items are created: {body}"
    );
    assert_eq!(
        body["errors"].as_array().map(Vec::len),
        Some(0),
        "no item reports an error: {body}"
    );
    let created = body["created"].as_array().ok_or("created missing")?;
    for row in created {
        assert_eq!(
            row["scope"]["object_id"],
            json!(site.to_string()),
            "every created row keeps its actual bound scope"
        );
        assert_eq!(row["owner_id"], Value::Null);
    }
    let stored: (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE scope_type_id = $2 AND scope_id = $3) \
         FROM ipam_vlangroup WHERE name = ANY($1)",
    )
    .bind(vec![first.clone(), second.clone()])
    .bind(site_type)
    .bind(site)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, (2, 2), "both rows keep the real scope pair");

    // A real unique conflict on `(scope_type_id, scope_id, name)` stays a
    // per-item error while its sibling persists.
    let conflict_name = format!("pip368-vlangroup-bulk-conflict-{suffix}");
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{VLAN_GROUPS}/bulk"),
        Some(json!({"items": [
            {"name": conflict_name.clone(), "scope": scope},
            {"name": conflict_name.clone(), "scope": scope}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk conflict status: {body}");
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(1),
        "only the first duplicate name is created: {body}"
    );
    assert_eq!(
        body["errors"].as_array().map(Vec::len),
        Some(1),
        "the duplicate reports its own error: {body}"
    );
    assert_eq!(
        group_rows_named(&pool, &conflict_name).await?,
        1,
        "the savepoint keeps the successful sibling and rolls back only the conflict"
    );

    // A batch whose items attach an unreadable scope is refused as a request:
    // the original contract has no per-item authorization, and the single
    // transaction persists neither item.
    let (ref_user, ref_username) = seed_restricted_user(&pool, "pip368-vlangroup-bulkref").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            ref_user,
            &format!("pip368 vlangroup bulk ref create {ref_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            ref_user,
            &format!("pip368 vlangroup bulk refused scope {ref_user}"),
            "deny",
            "READ",
            site,
        ),
    )
    .await?;
    let ref_cookie = login(&harness.app, &ref_username).await?;
    let refused_a = format!("pip368-vlangroup-bulkref-a-{suffix}");
    let refused_b = format!("pip368-vlangroup-bulkref-b-{suffix}");
    let (status, _) = request(
        &harness.app,
        &ref_cookie,
        "POST",
        &format!("{VLAN_GROUPS}/bulk"),
        Some(json!({"items": [
            {"name": refused_a.clone(), "scope": scope},
            {"name": refused_b.clone(), "scope": scope}
        ]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable scope refuses the whole batch"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_vlangroup WHERE name = ANY($1)")
            .bind(vec![refused_a, refused_b])
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        persisted, 0,
        "a refused batch persists neither item, including its sibling"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Delete is decided on the requested identity and then through the shared FK
/// guard: a real inbound `ipam_vlan.group_id` blocks it without detaching or
/// cascading anything, the blocker identity is projected only to a caller that
/// may read the VLAN, and the missing-id authority pair keeps its contract.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vlan_group_writer_delete_blocked_by_inbound_vlan() -> TestResult {
    let harness = isolated_app::harness("pip368_vlangroup", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (group, group_name) = seed_group(&pool, "pip368-vlangroup-del", None, None, &[]).await?;
    let vlan = Uuid::now_v7();
    let vlan_name = format!("pip368-vlangroup-del-vlan-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO ipam_vlan \
         (id, custom_field_data, vid, name, status, description, group_id, comments) \
         VALUES ($1, '{}'::jsonb, 4242, $2, 'active', '', $3, '')",
    )
    .bind(vlan)
    .bind(&vlan_name)
    .bind(group)
    .execute(&pool)
    .await?;

    // A caller with Delete authority and no READ: the guard's block is refused
    // privately, without naming the referencing VLAN.
    let (private_user, private_username) =
        seed_restricted_user(&pool, "pip368-vlangroup-del-private").await?;
    typed_policy(
        &pool,
        private_user,
        &format!("pip368 vlangroup delete private {private_user}"),
        "allow",
        "DELETE",
    )
    .await?;
    let private_cookie = login(&harness.app, &private_username).await?;
    let (status, body) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{VLAN_GROUPS}/{group}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a referenced group is blocked"
    );
    assert_eq!(body["code"], json!("CONFLICT"), "private refusal: {body}");
    assert!(
        body["details"].is_null(),
        "the private refusal carries no blocker projection: {body}"
    );
    assert!(
        !body.to_string().contains(&vlan.to_string()) && !body.to_string().contains(&vlan_name),
        "the refusal must not expose the referencing VLAN: {body}"
    );

    // A caller that may also read the VLAN sees the structured blocker.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-vlangroup-del-reader").await?;
    typed_policy(
        &pool,
        reader_user,
        &format!("pip368 vlangroup delete reader {reader_user}"),
        "allow",
        "DELETE",
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(
            reader_user,
            &format!("pip368 vlangroup blocker read {reader_user}"),
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, body) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{VLAN_GROUPS}/{group}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "readable blocker status: {body}"
    );
    assert_eq!(body["code"], json!("DELETE_BLOCKED"));
    assert_eq!(body["details"]["total_count"], json!(1));
    assert_eq!(body["details"]["blockers"][0]["table"], json!("ipam_vlan"));
    assert_eq!(
        body["details"]["blockers"][0]["examples"][0]["id"],
        json!(vlan.to_string()),
        "the readable blocker names the VLAN that holds the group: {body}"
    );

    // The database anchor: the group and the member VLAN keep their real link.
    let retained: (i64, Option<Uuid>, String) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM ipam_vlangroup WHERE id = $1), \
                (SELECT group_id FROM ipam_vlan WHERE id = $2), \
                (SELECT name FROM ipam_vlangroup WHERE id = $1)",
    )
    .bind(group)
    .bind(vlan)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        retained,
        (1, Some(group), group_name.clone()),
        "a blocked delete keeps the group and an unchanged foreign key"
    );

    // Once the member is gone, the same delete succeeds.
    sqlx::query("DELETE FROM ipam_vlan WHERE id = $1")
        .bind(vlan)
        .execute(&pool)
        .await?;
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{VLAN_GROUPS}/{group}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlangroup WHERE id = $1")
        .bind(group)
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 0, "an unreferenced group is removed");

    // Delete authority is decided on the requested identity: no Delete grant is
    // refused even for an id that does not exist, while an authorized caller
    // keeps the existing zero-row 204.
    let missing = Uuid::now_v7();
    let (reader_only_user, reader_only_username) =
        seed_restricted_user(&pool, "pip368-vlangroup-del-none").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(
            reader_only_user,
            &format!("pip368 vlangroup delete none read {reader_only_user}"),
        ),
    )
    .await?;
    let reader_only_cookie = login(&harness.app, &reader_only_username).await?;
    let (status, _) = request(
        &harness.app,
        &reader_only_cookie,
        "DELETE",
        &format!("{VLAN_GROUPS}/{missing}"),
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
        &format!("{VLAN_GROUPS}/{missing}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized missing id");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
