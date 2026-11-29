//! PIP-368: power feeds (`dcim.powerfeed`) are read through the caller's typed
//! Inventory row predicate and written through the transaction-bound mutation
//! port.
//!
//! The class is a registered coarse public type: the closed projection is the
//! `object_type` discriminator plus the row identity. The response exposes no
//! Power Panel, Rack or Tenant name, so a reference needs only its coarse
//! Inventory `Read` and no connection-target ceiling or label masking exists
//! here.
//!
//! Writers take the canonical `MutationAccess` decision on the writer's own
//! transaction: candidate Create plus the newly attached Power Panel, Rack and
//! Tenant Reads, locked Update/Delete, a post-replay stored echo, and one
//! transaction per bulk item. The public payload is a full replacement of the
//! feed columns with the endpoint's existing omission defaults.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::secrets::application::INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const FEEDS: &str = "/api/v1/inventory/power-feeds";
const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// The exact single-object payload: the stored row columns and the structural
/// ids. There is no label and no owner.
const FEED_KEYS: [&str; 17] = [
    "amperage",
    "available_power",
    "comments",
    "custom_fields",
    "description",
    "id",
    "mark_connected",
    "max_utilization",
    "name",
    "phase",
    "power_panel_id",
    "rack_id",
    "status",
    "supply",
    "tenant_id",
    "type",
    "voltage",
];

async fn seed_restricted_user(pool: &PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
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
    let (status, _response) = common::request_with_auth(
        app,
        "POST",
        POLICIES,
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

fn read_policy(user: Uuid, name: &str, resource_types: &[&str], resources: Vec<String>) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": ["READ"],
        "resource_types": resource_types,
        "resources": resources,
        "subjects": [format!("user:{user}")],
        "enabled": true,
    })
}

/// One Inventory grant for the given mutation actions on the given objects, or on
/// every Inventory row when `ids` is empty.
fn action_policy(user: Uuid, name: &str, actions: &[&str], ids: &[Uuid]) -> Value {
    let resources = if ids.is_empty() {
        vec!["*".to_string()]
    } else {
        ids.iter().map(|id| format!("inventory:{id}")).collect()
    };
    json!({
        "name": name,
        "effect": "allow",
        "actions": actions,
        "resource_types": ["inventory"],
        "resources": resources,
        "subjects": [format!("user:{user}")],
        "enabled": true,
    })
}

fn inventory_read(user: Uuid, name: &str, ids: &[Uuid]) -> Value {
    read_policy(
        user,
        name,
        &["inventory"],
        ids.iter().map(|id| format!("inventory:{id}")).collect(),
    )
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

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

async fn seed_site(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    // `dcim_site` carries the inventory capture trigger: fixture seeding declares
    // the native origin on its own transaction, as the shared seeders do.
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL piping.inventory_origin='native'")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO dcim_site \
         (id, custom_field_data, name, slug, status, facility, description, physical_address, \
          shipping_address, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, 'active', '', '', '', '', '')",
    )
    .bind(id)
    .bind(&name)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

async fn seed_panel(pool: &PgPool, site: Uuid, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_powerpanel \
         (id, custom_field_data, name, site_id, location_id, description, comments, tags) \
         VALUES ($1, '{}'::jsonb, $2, $3, NULL, '', '', ARRAY[]::text[])",
    )
    .bind(id)
    .bind(&name)
    .bind(site)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_rack(pool: &PgPool, site: Uuid, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_rack \
         (id, custom_field_data, name, status, serial, width, u_height, desc_units, comments, \
          site_id, description, starting_unit, tags) \
         VALUES ($1, '{}'::jsonb, $2, 'active', '', 19, 42, false, '', $3, '', 1, \
                 ARRAY[]::text[])",
    )
    .bind(id)
    .bind(&name)
    .bind(site)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_tenant(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO tenancy_tenant \
         (id, custom_field_data, name, slug, description, comments, tags) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '', ARRAY[]::text[])",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(id)
}

/// The stored columns of one seeded feed.
struct FeedSeed<'a> {
    name: &'a str,
    status: &'a str,
    type_: &'a str,
    supply: &'a str,
    phase: &'a str,
    voltage: i16,
    amperage: i16,
    max_utilization: i16,
    available_power: i32,
    mark_connected: bool,
    document: &'a Value,
}

/// A real feed row with a stored custom-field document the public payload can
/// never touch.
async fn seed_feed(
    pool: &PgPool,
    panel: Uuid,
    rack: Option<Uuid>,
    tenant: Option<Uuid>,
    seed: FeedSeed<'_>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_powerfeed \
         (id, custom_field_data, name, status, type, supply, phase, voltage, amperage, \
          max_utilization, available_power, power_panel_id, rack_id, mark_connected, \
          description, comments, tenant_id, tags) \
         VALUES ($1, $2::jsonb, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, '', '', \
                 $15, ARRAY[]::text[])",
    )
    .bind(id)
    .bind(seed.document.to_string())
    .bind(seed.name)
    .bind(seed.status)
    .bind(seed.type_)
    .bind(seed.supply)
    .bind(seed.phase)
    .bind(seed.voltage)
    .bind(seed.amperage)
    .bind(seed.max_utilization)
    .bind(seed.available_power)
    .bind(panel)
    .bind(rack)
    .bind(seed.mark_connected)
    .bind(tenant)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn feed_count_named(pool: &PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM dcim_powerfeed WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn power_feed_read_scope_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_power_feed_read", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let namespace = format!("pip368-pf-read-{suffix}");

    let site = seed_site(&pool, &format!("{namespace}-site")).await?;
    let panel_a = seed_panel(&pool, site, &format!("{namespace}-panel-a")).await?;
    let panel_b = seed_panel(&pool, site, &format!("{namespace}-panel-b")).await?;
    let rack_a = seed_rack(&pool, site, &format!("{namespace}-rack-a")).await?;
    let rack_b = seed_rack(&pool, site, &format!("{namespace}-rack-b")).await?;
    let tenant_a = seed_tenant(&pool, &format!("{namespace}-tenant-a")).await?;
    let tenant_b = seed_tenant(&pool, &format!("{namespace}-tenant-b")).await?;

    let row_a = seed_feed(
        &pool,
        panel_a,
        Some(rack_a),
        Some(tenant_a),
        FeedSeed {
            name: &format!("{namespace}-a"),
            status: "active",
            type_: "primary",
            supply: "ac",
            phase: "single-phase",
            voltage: 230,
            amperage: 16,
            max_utilization: 80,
            available_power: 0,
            mark_connected: false,
            document: &json!({"pip368": "keep-me"}),
        },
    )
    .await?;
    let row_b = seed_feed(
        &pool,
        panel_b,
        Some(rack_b),
        Some(tenant_b),
        FeedSeed {
            name: &format!("{namespace}-b"),
            status: "planned",
            type_: "redundant",
            supply: "dc",
            phase: "three-phase",
            voltage: 48,
            amperage: 30,
            max_utilization: 90,
            available_power: 1200,
            mark_connected: true,
            document: &json!({}),
        },
    )
    .await?;
    let row_hidden = seed_feed(
        &pool,
        panel_a,
        None,
        None,
        FeedSeed {
            name: &format!("{namespace}-hidden"),
            status: "active",
            type_: "primary",
            supply: "ac",
            phase: "single-phase",
            voltage: 230,
            amperage: 16,
            max_utilization: 80,
            available_power: 0,
            mark_connected: false,
            document: &json!({}),
        },
    )
    .await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-pf-read").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 pf read rows {reader}"),
            &[row_a, row_b],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    // Scoped page and total.
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{FEEDS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&page), 2, "only the granted rows count: {page}");
    let mut ids = item_ids(&page);
    ids.sort();
    let mut expected = vec![row_a.to_string(), row_b.to_string()];
    expected.sort();
    assert_eq!(ids, expected);
    assert!(
        !item_ids(&page)
            .iter()
            .any(|id| id == &row_hidden.to_string()),
        "a row outside the predicate is absent"
    );

    // Search stays inside the visible set and covers only feed columns.
    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{FEEDS}?limit=100&search={namespace}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&searched),
        2,
        "a hidden row is not searchable: {searched}"
    );

    // Every filter stays inside the same visible set.
    let filters: Vec<(String, Vec<Uuid>)> = vec![
        ("status=planned".to_string(), vec![row_b]),
        ("type=primary".to_string(), vec![row_a]),
        ("supply=dc".to_string(), vec![row_b]),
        ("phase=three-phase".to_string(), vec![row_b]),
        (format!("power_panel_id={panel_b}"), vec![row_b]),
        (format!("rack_id={rack_a}"), vec![row_a]),
        ("mark_connected=true".to_string(), vec![row_b]),
        (format!("tenant_id={tenant_a}"), vec![row_a]),
    ];
    for (filter, expected_ids) in &filters {
        let (status, filtered) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{FEEDS}?limit=100&{filter}"),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "filter {filter}");
        assert_eq!(total(&filtered), 1, "filter {filter}: {filtered}");
        let expected: Vec<String> = expected_ids.iter().map(Uuid::to_string).collect();
        assert_eq!(item_ids(&filtered), expected, "filter {filter}");
    }

    // Ordering and pagination share the visible set and its total.
    let (status, first_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{FEEDS}?limit=1&offset=0&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&first_page), vec![row_a.to_string()]);
    let (status, second_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{FEEDS}?limit=1&offset=1&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&second_page), vec![row_b.to_string()]);
    assert_eq!(total(&second_page), 2);
    let (status, empty_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{FEEDS}?limit=2&offset=2&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty_page["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        total(&empty_page),
        2,
        "the empty-offset fallback keeps the scoped total: {empty_page}"
    );

    // Detail: exact payload shape, the stored columns and structural ids.
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{FEEDS}/{row_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let mut expected_keys = FEED_KEYS.map(str::to_string).to_vec();
    expected_keys.sort();
    assert_eq!(response_keys(&detail), expected_keys);
    assert_eq!(detail["name"], json!(format!("{namespace}-a")));
    assert_eq!(detail["status"], json!("active"));
    assert_eq!(detail["type"], json!("primary"));
    assert_eq!(detail["supply"], json!("ac"));
    assert_eq!(detail["phase"], json!("single-phase"));
    assert_eq!(detail["voltage"], json!(230));
    assert_eq!(detail["amperage"], json!(16));
    assert_eq!(detail["max_utilization"], json!(80));
    assert_eq!(detail["available_power"], json!(0));
    assert_eq!(detail["power_panel_id"], json!(panel_a.to_string()));
    assert_eq!(detail["rack_id"], json!(rack_a.to_string()));
    assert_eq!(detail["tenant_id"], json!(tenant_a.to_string()));
    assert_eq!(detail["mark_connected"], json!(false));
    assert_eq!(detail["description"], json!(""));
    assert_eq!(detail["comments"], json!(""));
    assert_eq!(detail["custom_fields"], json!({}));
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{FEEDS}/{row_hidden}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a hidden row is indistinguishable from a missing one"
    );

    // No applicable read grant is a refusal; a granted-but-empty scope is an empty
    // page, not a 403.
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-pf-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{FEEDS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{FEEDS}/{row_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-pf-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 pf empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_list) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{FEEDS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&empty_list), 0);
    assert_eq!(item_ids(&empty_list), Vec::<String>::new());
    let (status, _) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{FEEDS}/{row_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A personal token narrows the rows of its active scope.
    let (status, token_body) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 pf token {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{row_a}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "token created");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{FEEDS}?limit=100"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let scoped: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(total(&scoped), 1, "the token ceiling selects one row");
    assert_eq!(item_ids(&scoped), vec![row_a.to_string()]);
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{FEEDS}/{row_b}"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a row outside the token scope is hidden"
    );
    assert!(!bytes.is_empty());

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn power_feed_writer_authority_echo_and_bulk() -> TestResult {
    let harness = isolated_app::harness("pip368_power_feed_write", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let namespace = format!("pip368-pf-write-{suffix}");

    let site = seed_site(&pool, &format!("{namespace}-site")).await?;
    let panel_visible = seed_panel(&pool, site, &format!("{namespace}-panel-v")).await?;
    let panel_hidden = seed_panel(&pool, site, &format!("{namespace}-panel-h")).await?;
    let panel_hidden_other = seed_panel(&pool, site, &format!("{namespace}-panel-h2")).await?;
    let rack_visible = seed_rack(&pool, site, &format!("{namespace}-rack-v")).await?;
    let rack_hidden = seed_rack(&pool, site, &format!("{namespace}-rack-h")).await?;
    let tenant_visible = seed_tenant(&pool, &format!("{namespace}-tenant-v")).await?;
    let tenant_hidden = seed_tenant(&pool, &format!("{namespace}-tenant-h")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-pf-w").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 pf actions {writer}"),
            &["CREATE", "UPDATE", "DELETE"],
            &[],
        ),
    )
    .await?;
    // Only the visible references are readable; the writer has no feed Read
    // grant, so update and delete prove mutation-only authority.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 pf refs {writer}"),
            &[panel_visible, rack_visible, tenant_visible],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-pf-w-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;

    // The row the writer updates keeps unreadable references: only the values it
    // does not change may stay undecided.
    let row_update = seed_feed(
        &pool,
        panel_hidden,
        Some(rack_hidden),
        Some(tenant_hidden),
        FeedSeed {
            name: &format!("{namespace}-upd"),
            status: "active",
            type_: "primary",
            supply: "ac",
            phase: "single-phase",
            voltage: 230,
            amperage: 16,
            max_utilization: 80,
            available_power: 0,
            mark_connected: false,
            document: &json!({"pip368": "keep-me"}),
        },
    )
    .await?;
    let row_delete = seed_feed(
        &pool,
        panel_visible,
        None,
        None,
        FeedSeed {
            name: &format!("{namespace}-del"),
            status: "active",
            type_: "primary",
            supply: "ac",
            phase: "single-phase",
            voltage: 230,
            amperage: 16,
            max_utilization: 80,
            available_power: 0,
            mark_connected: false,
            document: &json!({}),
        },
    )
    .await?;

    // An unreadable Power Panel refuses the create and stores nothing.
    let hidden_panel_name = format!("{namespace}-hidden-panel");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        FEEDS,
        Some(json!({
            "name": hidden_panel_name,
            "status": "active",
            "type": "primary",
            "supply": "ac",
            "phase": "single-phase",
            "power_panel_id": panel_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Power Panel refuses the create"
    );
    assert_eq!(feed_count_named(&pool, &hidden_panel_name).await?, 0);

    // An unreadable Rack refuses the create and stores nothing.
    let hidden_rack_name = format!("{namespace}-hidden-rack");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        FEEDS,
        Some(json!({
            "name": hidden_rack_name,
            "status": "active",
            "type": "primary",
            "supply": "ac",
            "phase": "single-phase",
            "power_panel_id": panel_visible.to_string(),
            "rack_id": rack_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Rack refuses the create"
    );
    assert_eq!(feed_count_named(&pool, &hidden_rack_name).await?, 0);

    // An unreadable Tenant refuses the create and stores nothing.
    let hidden_tenant_name = format!("{namespace}-hidden-tenant");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        FEEDS,
        Some(json!({
            "name": hidden_tenant_name,
            "status": "active",
            "type": "primary",
            "supply": "ac",
            "phase": "single-phase",
            "power_panel_id": panel_visible.to_string(),
            "tenant_id": tenant_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Tenant refuses the create"
    );
    assert_eq!(feed_count_named(&pool, &hidden_tenant_name).await?, 0);

    // A new reference that does not exist is a validation failure.
    let missing_reference_name = format!("{namespace}-missing-panel");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        FEEDS,
        Some(json!({
            "name": missing_reference_name,
            "status": "active",
            "type": "primary",
            "supply": "ac",
            "phase": "single-phase",
            "power_panel_id": Uuid::now_v7().to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a missing Power Panel is a validation failure"
    );
    assert_eq!(feed_count_named(&pool, &missing_reference_name).await?, 0);

    // Authorized create: the stored echo, the numeric defaults and no extra
    // fields.
    let created_name = format!("{namespace}-new");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        FEEDS,
        Some(json!({
            "name": created_name,
            "status": "active",
            "type": "primary",
            "supply": "ac",
            "phase": "single-phase",
            "power_panel_id": panel_visible.to_string(),
            "rack_id": rack_visible.to_string(),
            "tenant_id": tenant_visible.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    let mut expected_keys = FEED_KEYS.map(str::to_string).to_vec();
    expected_keys.sort();
    assert_eq!(response_keys(&created), expected_keys);
    assert_eq!(created["name"], json!(created_name.as_str()));
    assert_eq!(created["status"], json!("active"));
    assert_eq!(created["type"], json!("primary"));
    assert_eq!(created["supply"], json!("ac"));
    assert_eq!(created["phase"], json!("single-phase"));
    assert_eq!(
        created["voltage"],
        json!(0),
        "an omitted number defaults to 0"
    );
    assert_eq!(created["amperage"], json!(0));
    assert_eq!(created["max_utilization"], json!(0));
    assert_eq!(created["available_power"], json!(0));
    assert_eq!(created["power_panel_id"], json!(panel_visible.to_string()));
    assert_eq!(created["rack_id"], json!(rack_visible.to_string()));
    assert_eq!(created["tenant_id"], json!(tenant_visible.to_string()));
    assert_eq!(created["mark_connected"], json!(false));
    assert_eq!(created["description"], json!(""));
    assert_eq!(created["comments"], json!(""));
    assert_eq!(created["custom_fields"], json!({}));
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored_document: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_powerfeed WHERE id = $1")
            .bind(created_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_document, json!({}));

    // The stored echo is the GET payload.
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{FEEDS}/{created_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail, created, "the writer echo equals the stored detail");

    // Update needs its own action only. The unchanged Power Panel, Rack and
    // Tenant are not decided again, even though the writer cannot read them.
    let renamed = format!("{namespace}-renamed");
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{FEEDS}/{row_update}"),
        Some(json!({
            "name": renamed,
            "status": "planned",
            "type": "redundant",
            "supply": "dc",
            "phase": "three-phase",
            "voltage": 48,
            "amperage": 30,
            "max_utilization": 90,
            "available_power": 1200,
            "power_panel_id": panel_hidden.to_string(),
            "rack_id": rack_hidden.to_string(),
            "tenant_id": tenant_hidden.to_string(),
            "mark_connected": true,
            "description": "renamed-description",
            "comments": "renamed-comments",
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "mutation-only update with unchanged references: {updated}"
    );
    assert_eq!(updated["name"], json!(renamed.as_str()));
    assert_eq!(updated["status"], json!("planned"));
    assert_eq!(updated["type"], json!("redundant"));
    assert_eq!(updated["supply"], json!("dc"));
    assert_eq!(updated["phase"], json!("three-phase"));
    assert_eq!(updated["voltage"], json!(48));
    assert_eq!(updated["amperage"], json!(30));
    assert_eq!(updated["max_utilization"], json!(90));
    assert_eq!(updated["available_power"], json!(1200));
    assert_eq!(updated["mark_connected"], json!(true));
    assert_eq!(updated["description"], json!("renamed-description"));
    assert_eq!(updated["comments"], json!("renamed-comments"));
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{FEEDS}/{row_update}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail, updated, "the update echo equals the stored detail");
    let stored_document: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_powerfeed WHERE id = $1")
            .bind(row_update)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_document,
        json!({"pip368": "keep-me"}),
        "an update never rewrites the stored custom fields"
    );

    // Moving the feed to an unreadable Power Panel is refused and keeps the row.
    let (status, denial) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{FEEDS}/{row_update}"),
        Some(json!({
            "name": format!("{namespace}-must-not-persist"),
            "status": "active",
            "type": "primary",
            "supply": "ac",
            "phase": "single-phase",
            "power_panel_id": panel_hidden_other.to_string(),
            "rack_id": rack_hidden.to_string(),
            "tenant_id": tenant_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a moved ground reference needs its own Read: {denial}"
    );
    let stored_row: (String, Uuid) =
        sqlx::query_as("SELECT name, power_panel_id FROM dcim_powerfeed WHERE id = $1")
            .bind(row_update)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_row,
        (renamed.clone(), panel_hidden),
        "the refused update stored nothing"
    );

    // A missing row keeps the 404 contract.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{FEEDS}/{}", Uuid::now_v7()),
        Some(json!({
            "name": "missing",
            "status": "active",
            "type": "primary",
            "supply": "ac",
            "phase": "single-phase",
            "power_panel_id": panel_visible.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Delete is its own decision. `dcim_powerfeed` has no inbound foreign key, so
    // the schema permits no referencing-row blocker here; the panel family test
    // proves the shared guard blocks a real reference.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{FEEDS}/{row_delete}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_powerfeed WHERE id = $1")
        .bind(row_delete)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "the stored row is removed");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{FEEDS}/{row_delete}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "a missing row stays 404");

    // Denied writes leave no trace.
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "PUT",
        &format!("{FEEDS}/{row_update}"),
        Some(json!({
            "name": format!("{namespace}-outsider"),
            "status": "active",
            "type": "primary",
            "supply": "ac",
            "phase": "single-phase",
            "power_panel_id": panel_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Update grant is refused");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "DELETE",
        &format!("{FEEDS}/{row_update}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "POST",
        FEEDS,
        Some(json!({
            "name": format!("{namespace}-outsider-create"),
            "status": "active",
            "type": "primary",
            "supply": "ac",
            "phase": "single-phase",
            "power_panel_id": panel_visible.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Create grant is refused");
    assert_eq!(
        feed_count_named(&pool, &format!("{namespace}-outsider-create")).await?,
        0
    );

    // Bulk create keeps the per-item contract: one refused reference and one real
    // constraint failure fail alone while the allowed items commit.
    let bulk_prefix = format!("pip368-bulk-pf-{suffix}");
    let bulk_ok_1 = format!("{bulk_prefix}-1");
    let bulk_too_long = format!("{bulk_prefix}-{}", "x".repeat(101));
    let bulk_denied = format!("{bulk_prefix}-denied");
    let bulk_ok_2 = format!("{bulk_prefix}-2");
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{FEEDS}/bulk"),
        Some(json!({
            "items": [
                {"name": bulk_ok_1, "status": "active", "type": "primary",
                 "supply": "ac", "phase": "single-phase",
                 "power_panel_id": panel_visible.to_string()},
                {"name": bulk_too_long, "status": "active", "type": "primary",
                 "supply": "ac", "phase": "single-phase",
                 "power_panel_id": panel_visible.to_string()},
                {"name": bulk_denied, "status": "active", "type": "primary",
                 "supply": "ac", "phase": "single-phase",
                 "power_panel_id": panel_hidden.to_string()},
                {"name": bulk_ok_2, "status": "active", "type": "primary",
                 "supply": "ac", "phase": "single-phase",
                 "power_panel_id": panel_visible.to_string(),
                 "rack_id": rack_visible.to_string()},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(2));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(2));
    assert_eq!(feed_count_named(&pool, &bulk_ok_1).await?, 1);
    assert_eq!(feed_count_named(&pool, &bulk_ok_2).await?, 1);
    assert_eq!(
        feed_count_named(&pool, &bulk_denied).await?,
        0,
        "a refused item leaves no partial row"
    );
    assert_eq!(
        feed_count_named(&pool, &bulk_too_long).await?,
        0,
        "a constraint failure leaves no partial row"
    );

    // A caller without Create writes no row; the envelope stays per-item.
    let no_create_item = format!("{namespace}-no-create");
    let (status, no_create_bulk) = request(
        &harness.app,
        &outsider_cookie,
        "POST",
        &format!("{FEEDS}/bulk"),
        Some(json!({
            "items": [
                {"name": no_create_item, "status": "active", "type": "primary",
                 "supply": "ac", "phase": "single-phase",
                 "power_panel_id": panel_visible.to_string()},
            ],
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the family keeps its per-item envelope: {no_create_bulk}"
    );
    assert_eq!(no_create_bulk["created"].as_array().map(Vec::len), Some(0));
    assert_eq!(no_create_bulk["errors"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        feed_count_named(&pool, &no_create_item).await?,
        0,
        "a no-Create bulk caller writes no row"
    );

    // An active personal token narrowed while it really waits on the owning graph
    // lock: the current decision refuses and nothing is stored.
    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 pf wait token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{row_update}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "wait token created");
    let waiting_bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let waiting_token_id = Uuid::parse_str(waiting_bearer.split('_').nth(1).ok_or("token id")?)?;
    let name_before: String = sqlx::query_scalar("SELECT name FROM dcim_powerfeed WHERE id = $1")
        .bind(row_update)
        .fetch_one(&pool)
        .await?;
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    // The update payload is a full replacement: a description-only body is rejected
    // by deserialization before the repository and would never queue on the graph
    // lock. Repeat the stored values and change only the description.
    let pending_body = json!({
        "name": renamed,
        "status": "planned",
        "type": "redundant",
        "supply": "dc",
        "phase": "three-phase",
        "voltage": 48,
        "amperage": 30,
        "max_utilization": 90,
        "available_power": 1200,
        "power_panel_id": panel_hidden.to_string(),
        "rack_id": rack_hidden.to_string(),
        "tenant_id": tenant_hidden.to_string(),
        "mark_connected": true,
        "description": format!("must-not-persist-{suffix}"),
        "comments": "renamed-comments",
    })
    .to_string();
    let pending = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("{FEEDS}/{row_update}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {waiting_bearer}"))
        .body(axum::body::Body::from(pending_body))
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let app: Router = harness.app.clone();
    let waiting = tokio::spawn(async move { app.oneshot(pending).await });
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let waiting_now: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                 WHERE l.locktype = 'advisory' AND NOT l.granted \
                   AND $1 = ANY(pg_blocking_pids(l.pid)))",
            )
            .bind(holder_pid)
            .fetch_one(&pool)
            .await?;
            if waiting_now {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    let narrowed = sqlx::query(
        "DELETE FROM auth_user_api_token_scope WHERE token_id = $1 AND action = 'UPDATE'",
    )
    .bind(waiting_token_id)
    .execute(&mut *holder)
    .await?
    .rows_affected();
    assert_eq!(narrowed, 1, "the update scope is removed while it waits");
    holder.commit().await?;
    let response = match tokio::time::timeout(std::time::Duration::from_secs(20), waiting).await?? {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let denial_status = response.status();
    let denial_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let denial: Value = serde_json::from_slice(&denial_bytes)?;
    assert_eq!(
        denial_status,
        StatusCode::FORBIDDEN,
        "the active token lost Update and is refused"
    );
    assert_eq!(
        denial["code"],
        json!("TOKEN_SCOPE_DENIED"),
        "the canonical scope denial, not an auth or validation failure"
    );
    let stored_description: String =
        sqlx::query_scalar("SELECT description FROM dcim_powerfeed WHERE id = $1")
            .bind(row_update)
            .fetch_one(&pool)
            .await?;
    assert!(
        !stored_description.starts_with("must-not-persist"),
        "the denied write stored nothing"
    );
    let name_after: String = sqlx::query_scalar("SELECT name FROM dcim_powerfeed WHERE id = $1")
        .bind(row_update)
        .fetch_one(&pool)
        .await?;
    assert_eq!(name_after, name_before, "the denied write stored nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A real custom-field definition scoped to the power-feed content type, so the
/// masking decision is the owner's registry decision, not a test-local flag.
/// The definition is fixture input, not the subject of this case: it is seeded
/// with the native provenance every inventory-capture trigger requires.
async fn create_power_feed_field(
    harness: &isolated_app::Harness,
    field: &str,
    is_secret: bool,
) -> TestResult {
    let pool = harness.state.db_pool.clone();
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'powerfeed'",
    )
    .fetch_one(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL piping.inventory_origin='native'")
        .execute(&mut *tx)
        .await?;
    let definition = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO custom_field (id,name,label,field_type,is_secret) \
         VALUES ($1,$2,$2,'text',$3)",
    )
    .bind(definition)
    .bind(field)
    .bind(is_secret)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO custom_field_object_type (custom_field_id, content_type_id) VALUES ($1,$2)",
    )
    .bind(definition)
    .bind(content_type_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// The power-feed responses use the same canonical custom-field masking owner as
/// the rest of Inventory: a real classified secret is masked on list, detail,
/// both writer echoes and bulk, a plain value is exposed, an unknown stored key
/// is not, and the stored document/binding survive. The public feed payload has
/// no custom-field member, so a request cannot overwrite the binding through it.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn power_feed_classified_secret_is_masked() -> TestResult {
    let harness = isolated_app::harness("pip368_power_feed_cf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let namespace = format!("pip368pfeedcf-{suffix}");
    let name = format!("{namespace}-row");
    let site = seed_site(&pool, &format!("{namespace}-site")).await?;
    let panel = seed_panel(&pool, site, &namespace).await?;
    let document = json!({"pip368": "keep-me"});
    let row = seed_feed(
        &pool,
        panel,
        None,
        None,
        FeedSeed {
            name: &name,
            status: "active",
            type_: "primary",
            supply: "ac",
            phase: "single-phase",
            voltage: 230,
            amperage: 16,
            max_utilization: 80,
            available_power: 1000,
            mark_connected: false,
            document: &document,
        },
    )
    .await?;

    let secret_field = format!("power_feed_secret_{}", unique_suffix());
    let note_field = format!("power_feed_note_{}", unique_suffix());
    create_power_feed_field(&harness, &secret_field, true).await?;
    create_power_feed_field(&harness, &note_field, false).await?;
    let mut set = Map::new();
    set.insert(secret_field.clone(), json!("power-feed-secret-value"));
    set.insert(note_field.clone(), json!("plain-value"));
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token(
            "dcim.powerfeed",
            &set,
            piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
                existing_values: document.clone(),
                entity_id: Some(row),
                ..Default::default()
            },
        )
        .await?;
    let mut document_tx = pool.begin().await?;
    sqlx::query("SET LOCAL piping.inventory_origin='native'")
        .execute(&mut *document_tx)
        .await?;
    sqlx::query("UPDATE dcim_powerfeed SET custom_field_data = $2 WHERE id = $1")
        .bind(row)
        .bind(outcome.custom_field_data.clone())
        .execute(&mut *document_tx)
        .await?;
    document_tx.commit().await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(row, outcome.secret_intents)
        .await?;

    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{FEEDS}/{row}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "feed detail: {detail}");
    let mut expected_keys = FEED_KEYS.map(str::to_string).to_vec();
    expected_keys.sort();
    assert_eq!(response_keys(&detail), expected_keys);
    assert_eq!(
        detail["custom_fields"][&secret_field],
        json!("****"),
        "the detail uses the canonical masked secret"
    );
    assert_eq!(detail["custom_fields"][&note_field], json!("plain-value"));
    assert!(
        detail["custom_fields"].get("pip368").is_none(),
        "a stored key with no definition is not exposed"
    );

    let (status, page) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{FEEDS}?limit=100&search={name}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "feed page: {page}");
    let page_item = page["items"]
        .as_array()
        .ok_or("feed custom-field page")?
        .iter()
        .find(|item| item["id"] == json!(row.to_string()))
        .ok_or("feed custom-field row in page")?;
    assert_eq!(page_item["custom_fields"][&secret_field], json!("****"));
    assert_eq!(
        page_item["custom_fields"][&note_field],
        json!("plain-value")
    );

    let (status, updated) = request(
        &harness.app,
        &harness.cookie,
        "PUT",
        &format!("{FEEDS}/{row}"),
        Some(json!({
            "name": name,
            "status": "active",
            "type": "primary",
            "supply": "ac",
            "phase": "single-phase",
            "power_panel_id": panel.to_string(),
            "description": "cf-updated",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "feed update echo: {updated}");
    assert_eq!(updated["custom_fields"][&secret_field], json!("****"));
    assert_eq!(updated["custom_fields"][&note_field], json!("plain-value"));

    let created_name = format!("{namespace}-created");
    let (status, created) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        FEEDS,
        Some(json!({
            "name": created_name,
            "status": "active",
            "type": "primary",
            "supply": "ac",
            "phase": "single-phase",
            "power_panel_id": panel.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "feed create echo: {created}");
    assert_eq!(
        created["custom_fields"],
        json!({(secret_field.clone()): Value::Null, (note_field.clone()): Value::Null}),
        "a new feed exposes both definitions unset, never a stored secret"
    );

    let bulk_name = format!("{namespace}-bulk");
    let (status, bulk) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{FEEDS}/bulk"),
        Some(json!({"items": [{
            "name": bulk_name,
            "status": "active",
            "type": "primary",
            "supply": "ac",
            "phase": "single-phase",
            "power_panel_id": panel.to_string(),
        }]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "feed bulk echo: {bulk}");
    let bulk_item = bulk["created"]
        .as_array()
        .and_then(|items| items.first())
        .ok_or("bulk feed echo")?;
    assert_eq!(
        bulk_item["custom_fields"],
        json!({(secret_field.clone()): Value::Null, (note_field.clone()): Value::Null})
    );

    // The public payload has no custom-field member: an injected one is ignored,
    // so the stored binding is not rewritten by a writer who never read it.
    let (status, _ignored) = request(
        &harness.app,
        &harness.cookie,
        "PUT",
        &format!("{FEEDS}/{row}"),
        Some(json!({
            "name": name,
            "status": "active",
            "type": "primary",
            "supply": "ac",
            "phase": "single-phase",
            "power_panel_id": panel.to_string(),
            "custom_fields": {secret_field.clone(): "attacker-value"},
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the unknown member is ignored");

    let (stored, bindings): (Value, i64) = sqlx::query_as(
        "SELECT pf.custom_field_data, \
                (SELECT count(*) FROM secret_usage_binding b \
                 WHERE b.consumer_type = $2 AND b.consumer_id = pf.id AND b.field_key = $3) \
         FROM dcim_powerfeed pf WHERE pf.id = $1",
    )
    .bind(row)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored["pip368"], json!("keep-me"));
    assert_eq!(stored[&note_field], json!("plain-value"));
    assert!(
        stored.get(&secret_field).is_none(),
        "the secret value never enters the JSONB column"
    );
    assert_eq!(bindings, 1, "the secret binding survives the response path");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
