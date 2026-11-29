//! PIP-368: Aggregate reads are filtered by the caller's typed Inventory row
//! predicate, and create/update/delete/bulk are decided on the stored preimage,
//! the effective candidate and every newly attached reference by the canonical
//! authorizer inside the write transaction — no coarse Inventory preflight and no
//! standalone READ on any mutation path.
//!
//! The route mount is `/api/v1/inventory/aggregates`. Aggregate scoping is
//! derived coarse in the current policy matrix (`ipam.aggregate` declares no
//! attribute keys and has no explicit policy row), so the typed fixtures below
//! are seeded directly and labelled: this shape is not publicly authorable and
//! the matrix is unchanged.
//!
//! `ipam_aggregate` carries `owner_id`, `tags`, `external_id`,
//! `piping_synced_at` and `custom_field_data` outside the REST payload. The
//! payload can edit prefix/rir/tenant/date_added/description/comments only, so
//! those columns belong to other owners and must survive every payload write.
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

const AGGREGATES: &str = "/api/v1/inventory/aggregates";
const AGGREGATE_TOKEN: &str = "ipam.aggregate";

/// A unique `/24` inside `10.0.0.0/8`, so two concurrent fixtures never share a
/// network and every value stays a legal `cidr` for the stored column.
fn aggregate_prefix() -> String {
    let value = Uuid::now_v7().as_u128();
    let second = u8::try_from((value >> 16) % 254).unwrap_or(1) + 1;
    let third = u8::try_from((value >> 8) % 254).unwrap_or(1) + 1;
    format!("10.{second}.{third}.0/24")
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

/// An object- or reference-scoped deny/allow on one `inventory:<id>`.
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

async fn bump_policy_cache() -> TestResult {
    let client = redis::Client::open(common::redis_url(Some(8))?)?;
    let mut connection = redis::aio::ConnectionManager::new(client).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut connection)
        .await?;
    Ok(())
}

/// A typed policy seeded directly. Aggregate scoping is derived coarse, so the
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

/// A real RIR row; `ipam_aggregate.rir_id` is a required foreign key to it.
async fn seed_rir(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-rir-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO ipam_rir (id, custom_field_data, name, slug, is_private, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, false, '', '')",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok((id, name))
}

/// A real Tenant row; `ipam_aggregate.tenant_id` is an optional foreign key.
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

/// A real Tag row; the stored UUID is what an aggregate's `tags` column keeps.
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

/// A real Owner row; `ipam_aggregate.owner_id` is a foreign key to it.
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

/// Seed one `ipam_aggregate` row directly, returning its identity and the
/// network the `cidr` column stores.
async fn seed_aggregate(
    pool: &sqlx::PgPool,
    rir: Uuid,
    tenant: Option<Uuid>,
) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let network = aggregate_prefix();
    sqlx::query(
        "INSERT INTO ipam_aggregate \
         (id, custom_field_data, prefix, description, rir_id, tenant_id, comments) \
         VALUES ($1, '{}'::jsonb, $2::cidr, '', $3, $4, '')",
    )
    .bind(id)
    .bind(&network)
    .bind(rir)
    .bind(tenant)
    .execute(pool)
    .await?;
    Ok((id, network))
}

/// Write the columns that belong to other owners: the owner relationship, the
/// tag catalogue value, the custom-field document, the comments and the import
/// watermark. No REST payload may change them.
async fn seed_metadata(
    pool: &sqlx::PgPool,
    id: Uuid,
    owner: Uuid,
    tag: Uuid,
    timestamp: chrono::DateTime<chrono::Utc>,
) -> TestResult {
    sqlx::query(
        "UPDATE ipam_aggregate SET owner_id = $2, tags = ARRAY[$3]::text[], \
         custom_field_data = '{\"aggregate_note\":\"reserved\"}'::jsonb, \
         comments = 'owned elsewhere', external_id = 5100, piping_synced_at = $4 \
         WHERE id = $1",
    )
    .bind(id)
    .bind(owner)
    .bind(tag.to_string())
    .bind(timestamp)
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

/// A public resource-scoped READ allow, a resource-scoped row deny, the
/// per-class label scopes, the page/search/empty-offset set and the detail: the
/// page, its total, search and the detail all describe the same visible set, and
/// a RIR or tenant the caller may not read contributes no label while its
/// structural id and the aggregate row stay visible.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn aggregate_read_scope_filters_page_labels_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_aggregate", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (visible_rir, visible_rir_name) = seed_rir(&pool, "pip368-agg-rir").await?;
    let (hidden_rir, hidden_rir_name) = seed_rir(&pool, "pip368-agg-rir-hidden").await?;
    let (visible_tenant, visible_tenant_name) = seed_tenant(&pool, "pip368-agg-tenant").await?;
    let (hidden_tenant, hidden_tenant_name) =
        seed_tenant(&pool, "pip368-agg-tenant-hidden").await?;

    let (readable, readable_prefix) =
        seed_aggregate(&pool, visible_rir, Some(visible_tenant)).await?;
    let (hidden_labels, _) = seed_aggregate(&pool, hidden_rir, Some(hidden_tenant)).await?;
    let (row_denied, _) = seed_aggregate(&pool, visible_rir, None).await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-agg-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 aggregate read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            "pip368 aggregate row deny",
            "deny",
            "READ",
            row_denied,
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            "pip368 aggregate rir label deny",
            "deny",
            "READ",
            hidden_rir,
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            "pip368 aggregate tenant label deny",
            "deny",
            "READ",
            hidden_tenant,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_aggregate")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{AGGREGATES}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored aggregate except the denied row is visible"
    );
    assert!(item_ids(&page).contains(&readable.to_string()));
    assert!(item_ids(&page).contains(&hidden_labels.to_string()));
    assert!(!item_ids(&page).contains(&row_denied.to_string()));

    let readable_item = item(&page, readable).expect("a readable aggregate must be in the page");
    assert_eq!(readable_item["prefix"], json!(readable_prefix));
    assert_eq!(
        readable_item["rir_name"],
        json!(visible_rir_name),
        "a readable RIR renders its name"
    );
    assert_eq!(
        readable_item["tenant_name"],
        json!(visible_tenant_name),
        "a readable tenant renders its name"
    );
    assert!(
        readable_item.get("custom_fields").is_none(),
        "the aggregate response carries no custom-field projection"
    );

    let hidden_item = item(&page, hidden_labels).expect("the row itself stays visible");
    assert_eq!(
        hidden_item["rir_id"],
        json!(hidden_rir.to_string()),
        "a hidden RIR keeps its structural id"
    );
    assert_eq!(
        hidden_item["rir_name"],
        Value::Null,
        "a hidden RIR renders no name"
    );
    assert_eq!(
        hidden_item["tenant_id"],
        json!(hidden_tenant.to_string()),
        "a hidden tenant keeps its structural id"
    );
    assert_eq!(
        hidden_item["tenant_name"],
        Value::Null,
        "a hidden tenant renders no name"
    );

    // Search runs over the projected aliases: a denied row and a hidden label
    // are both unreachable through the text search.
    let searched_hidden_rir = get_json(
        &harness.app,
        &cookie,
        &format!("{AGGREGATES}?search={hidden_rir_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&searched_hidden_rir),
        0,
        "a hidden RIR name must not match search"
    );
    let searched_hidden_tenant = get_json(
        &harness.app,
        &cookie,
        &format!("{AGGREGATES}?search={hidden_tenant_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&searched_hidden_tenant),
        0,
        "a hidden tenant name must not match search"
    );
    let searched_visible = get_json(
        &harness.app,
        &cookie,
        &format!("{AGGREGATES}?search={visible_rir_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        item_ids(&searched_visible),
        vec![readable.to_string()],
        "a readable RIR name matches only the visible set"
    );

    // Sorting by the hydrated label uses the projected alias, never the joined
    // name of a row the caller cannot see.
    let sorted = get_json(
        &harness.app,
        &cookie,
        &format!("{AGGREGATES}?sort=rirName&order=asc&limit=100"),
    )
    .await?;
    assert_eq!(total(&sorted), expected_visible, "sorting keeps the total");
    assert_eq!(
        sorted["items"][0]["id"],
        json!(readable.to_string()),
        "the only non-null RIR label sorts first ascending"
    );

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{AGGREGATES}?limit=1&offset=100"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{AGGREGATES}/{row_denied}")).await?,
        StatusCode::NOT_FOUND,
        "a hidden row reads as missing"
    );
    let detail = get_json(&harness.app, &cookie, &format!("{AGGREGATES}/{readable}")).await?;
    assert_eq!(detail["id"], json!(readable.to_string()));
    assert!(
        detail.get("custom_fields").is_none() && detail.get("tenant_name").is_none(),
        "the detail response exposes no custom fields and no labels"
    );

    // Class scope: a typed READ allow for this object_type, with no coarse
    // Inventory read, admits every aggregate and renders no label.
    let (class_user, class_username) = seed_restricted_user(&pool, "pip368-agg-class").await?;
    typed_policy(
        &pool,
        class_user,
        "pip368 aggregate class read",
        "allow",
        "READ",
        AGGREGATE_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = get_json(
        &harness.app,
        &class_cookie,
        &format!("{AGGREGATES}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );
    assert!(
        class_page["items"].as_array().is_some_and(|items| items
            .iter()
            .all(|item| item["rir_name"].is_null() && item["tenant_name"].is_null())),
        "a class grant for aggregates renders no RIR or tenant label"
    );

    // Class mismatch: a typed READ allow for another class admits no row here.
    let (other_user, other_username) = seed_restricted_user(&pool, "pip368-agg-other").await?;
    typed_policy(
        &pool,
        other_user,
        "pip368 aggregate other class read",
        "allow",
        "READ",
        "dcim.site",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = get_json(
        &harness.app,
        &other_cookie,
        &format!("{AGGREGATES}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no aggregate"
    );
    assert!(item_ids(&other_page).is_empty());

    // No applicable grant at all is refused, not rendered as an empty page.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-agg-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    assert_eq!(
        get_status(&harness.app, &none_cookie, AGGREGATES).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_status(
            &harness.app,
            &none_cookie,
            &format!("{AGGREGATES}/{readable}")
        )
        .await?,
        StatusCode::FORBIDDEN
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is decided on the candidate row and on the RIR and tenant it
/// attaches: a typed CREATE allowance is enough without a coarse collection
/// Create (labelled, not publicly authorable), the public coarse Create alone
/// also permits the write, and a missing Create grant, a typed deny, an
/// unreadable reference or a missing reference refuses it and persists nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn aggregate_create_is_decided_on_the_candidate_and_its_references() -> TestResult {
    let harness = isolated_app::harness("pip368_aggregate", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (rir, _) = seed_rir(&pool, "pip368-agg-create-rir").await?;
    let (tenant, _) = seed_tenant(&pool, "pip368-agg-create-tenant").await?;

    // The object decision and the two reference decisions are separate grants:
    // the typed CREATE allow authorizes the candidate, the row-scoped READ
    // allows authorize exactly the RIR and tenant it attaches.
    let (user, username) = seed_restricted_user(&pool, "pip368-agg-create").await?;
    typed_policy(
        &pool,
        user,
        "pip368 aggregate conditional create",
        "allow",
        "CREATE",
        AGGREGATE_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            "pip368 aggregate create rir read",
            "allow",
            "READ",
            rir,
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            "pip368 aggregate create tenant read",
            "allow",
            "READ",
            tenant,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // The positive fixture names a canonical network: PostgreSQL `text::cidr`
    // rejects a value with host bits set right of the mask, so a host-bit
    // spelling is not a create this endpoint accepts at all.
    let network = aggregate_prefix();
    let payload = json!({
        "prefix": network.clone(),
        "rir_id": rir,
        "tenant_id": tenant,
        "date_added": "2026-02-03",
        "description": "conditional create",
        "comments": "conditional create comment"
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        AGGREGATES,
        Some(payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");
    let created: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        created["prefix"],
        json!(network),
        "the response carries the canonical network the request named"
    );
    assert_eq!(created["rir_id"], json!(rir.to_string()));
    assert_eq!(created["tenant_id"], json!(tenant.to_string()));
    assert_eq!(created["date_added"], json!("2026-02-03"));
    assert_eq!(created["description"], json!("conditional create"));
    assert_eq!(created["comments"], json!("conditional create comment"));
    assert_eq!(
        created["owner_id"],
        Value::Null,
        "the route pins the owner to None"
    );
    assert!(
        created.get("custom_fields").is_none(),
        "the create response carries no custom-field projection"
    );
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored: (String, String, String) = sqlx::query_as(
        "SELECT prefix::text, description, comments FROM ipam_aggregate WHERE id = $1",
    )
    .bind(created_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored.0, network,
        "the stored cidr is the canonical network the request named"
    );
    assert_eq!(stored.1, "conditional create");
    assert_eq!(stored.2, "conditional create comment");

    // The public resource-level Create grant is sufficient on its own, given
    // readable references.
    let (coarse_user, coarse_username) = seed_restricted_user(&pool, "pip368-agg-coarse").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(coarse_user, "pip368 aggregate coarse create", &["CREATE"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            coarse_user,
            "pip368 aggregate coarse rir read",
            "allow",
            "READ",
            rir,
        ),
    )
    .await?;
    let coarse_cookie = login(&harness.app, &coarse_username).await?;
    let coarse_payload = json!({"prefix": aggregate_prefix(), "rir_id": rir}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        AGGREGATES,
        Some(coarse_payload.as_str()),
        Some(&coarse_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "public coarse create status");

    // The same public coarse Create with an object-scoped CREATE deny refuses.
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-agg-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            "pip368 aggregate coarse create deny",
            &["CREATE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 aggregate create deny",
        "deny",
        "CREATE",
        AGGREGATE_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let denied_network = aggregate_prefix();
    let denied_payload = json!({"prefix": denied_network, "rir_id": rir}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        AGGREGATES,
        Some(denied_payload.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed create deny status");
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_aggregate WHERE prefix = $1::cidr")
            .bind(&denied_network)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "a refused create persists nothing");

    // A Create grant with no READ on the supplied RIR is a reference denial.
    let (ref_user, ref_username) = seed_restricted_user(&pool, "pip368-agg-ref").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(ref_user, "pip368 aggregate reference create", &["CREATE"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            ref_user,
            "pip368 aggregate refused rir read",
            "deny",
            "READ",
            rir,
        ),
    )
    .await?;
    let ref_cookie = login(&harness.app, &ref_username).await?;
    let refused_network = aggregate_prefix();
    let refused_payload = json!({"prefix": refused_network, "rir_id": rir}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        AGGREGATES,
        Some(refused_payload.as_str()),
        Some(&ref_cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "unreadable RIR reference status"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_aggregate WHERE prefix = $1::cidr")
            .bind(&refused_network)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "a refused reference persists nothing");

    // A tenant the caller cannot read refuses the create the same way.
    let (tenant_user, tenant_username) =
        seed_restricted_user(&pool, "pip368-agg-ref-tenant").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(tenant_user, "pip368 aggregate tenant create", &["CREATE"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            tenant_user,
            "pip368 aggregate rir read ok",
            "allow",
            "READ",
            rir,
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            tenant_user,
            "pip368 aggregate tenant refused",
            "deny",
            "READ",
            tenant,
        ),
    )
    .await?;
    let tenant_cookie = login(&harness.app, &tenant_username).await?;
    let refused_tenant_network = aggregate_prefix();
    let refused_tenant_payload = json!({
        "prefix": refused_tenant_network,
        "rir_id": rir,
        "tenant_id": tenant
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        AGGREGATES,
        Some(refused_tenant_payload.as_str()),
        Some(&tenant_cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "unreadable tenant reference status"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_aggregate WHERE prefix = $1::cidr")
            .bind(&refused_tenant_network)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "a refused tenant reference persists nothing");

    // A RIR that does not exist is a refused payload, not a database error and
    // not a silently stored NULL.
    let missing_rir_network = aggregate_prefix();
    let missing_payload =
        json!({"prefix": missing_rir_network, "rir_id": Uuid::now_v7()}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        AGGREGATES,
        Some(missing_payload.as_str()),
        Some(&coarse_cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a missing RIR is a refused payload"
    );
    let body: Value = serde_json::from_slice(&bytes)?;
    assert!(
        body.to_string().contains("rir_id does not exist"),
        "unexpected missing-RIR refusal: {body}"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_aggregate WHERE prefix = $1::cidr")
            .bind(&missing_rir_network)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "a refused payload persists nothing");

    // No Create grant at all: a read-only caller is refused and stores nothing.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-agg-create-none").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(reader_user, "pip368 aggregate create none read"),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let unprivileged_network = aggregate_prefix();
    let unprivileged_payload = json!({"prefix": unprivileged_network, "rir_id": rir}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        AGGREGATES,
        Some(unprivileged_payload.as_str()),
        Some(&reader_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no-create status");
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_aggregate WHERE prefix = $1::cidr")
            .bind(&unprivileged_network)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "no-create persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the stored/candidate row: an object-scoped
/// UPDATE or DELETE deny leaves both scalar and reference state untouched, a
/// changed RIR needs its own READ and rolls the whole statement back when
/// refused, an unchanged reference needs no new READ, and a mutation-only update
/// (no standalone READ) returns the stored row with its real tag UUID, owner,
/// import metadata and stored custom fields intact.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn aggregate_update_and_delete_authority_keeps_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_aggregate", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (rir, _) = seed_rir(&pool, "pip368-agg-mut-rir").await?;
    let (other_rir, _) = seed_rir(&pool, "pip368-agg-mut-rir-b").await?;
    let (tenant, _) = seed_tenant(&pool, "pip368-agg-mut-tenant").await?;
    let (aggregate, original_prefix) = seed_aggregate(&pool, rir, Some(tenant)).await?;
    let (deletable, _) = seed_aggregate(&pool, rir, None).await?;
    let tag = seed_tag(&pool, "pip368-agg-tag").await?;
    let owner = seed_owner(&pool, "pip368-agg-owner").await?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    seed_metadata(&pool, aggregate, owner, tag, piping_synced_at).await?;

    // The denied caller holds a broad Inventory UPDATE/DELETE allow; every
    // refusal below is the object-scoped deny.
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-agg-denied").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            "pip368 agg denied broad",
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 agg update deny",
        "deny",
        "UPDATE",
        AGGREGATE_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            denied_user,
            "pip368 agg delete deny",
            "deny",
            "DELETE",
            deletable,
        ),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;

    let update = json!({"prefix": aggregate_prefix(), "description": "denied rewrite"}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{AGGREGATES}/{aggregate}"),
        Some(update.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let (stored_prefix, stored_description, stored_rir, stored_tenant): (
        String,
        String,
        Uuid,
        Option<Uuid>,
    ) = sqlx::query_as(
        "SELECT prefix::text, description, rir_id, tenant_id FROM ipam_aggregate WHERE id = $1",
    )
    .bind(aggregate)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored_prefix, original_prefix,
        "a denied update must not change the network"
    );
    assert_eq!(
        stored_description, "",
        "a denied update must not change the text"
    );
    assert_eq!(stored_rir, rir, "a denied update must not change the RIR");
    assert_eq!(
        stored_tenant,
        Some(tenant),
        "a denied update must not drop the tenant"
    );

    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{AGGREGATES}/{deletable}"),
        None,
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let still_there: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_aggregate WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(still_there, 1, "a denied delete must keep the row");

    // Mutation-only authority: typed UPDATE and DELETE allows, no standalone
    // READ grant for the caller and no READ on the unchanged tenant.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-agg-allowed").await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 agg update allow",
        "allow",
        "UPDATE",
        AGGREGATE_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 agg delete allow",
        "allow",
        "DELETE",
        AGGREGATE_TOKEN,
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    // A canonical network: PostgreSQL `text::cidr` rejects a value with host
    // bits set right of the mask, so the positive payload names the network it
    // means instead of relying on a normalisation the database does not do.
    let renamed_network = aggregate_prefix();
    let allowed =
        json!({"prefix": renamed_network.clone(), "description": "kept description"}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{AGGREGATES}/{aggregate}"),
        Some(allowed.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["prefix"],
        json!(renamed_network),
        "the response carries the canonical network the request named"
    );
    assert_eq!(body["description"], json!("kept description"));
    assert_eq!(
        body["tenant_id"],
        json!(tenant.to_string()),
        "an omitted tenant stays attached without a new Read"
    );
    assert_eq!(
        body["tags"],
        json!([tag.to_string()]),
        "the stored response carries the preserved real tag UUID"
    );
    assert_eq!(
        body["owner_id"],
        json!(owner.to_string()),
        "the stored response carries the preserved owner"
    );
    assert_eq!(
        body["external_id"],
        json!(5100),
        "the stored response carries the preserved import id"
    );

    let (stored_network, tags, stored_owner, custom_fields, external_id, stored_piping, comments): (
        String,
        Vec<String>,
        Option<Uuid>,
        Value,
        Option<i64>,
        Option<chrono::DateTime<chrono::Utc>>,
        String,
    ) = sqlx::query_as(
        "SELECT prefix::text, tags, owner_id, custom_field_data, external_id, piping_synced_at, \
         comments FROM ipam_aggregate WHERE id = $1",
    )
    .bind(aggregate)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored_network, renamed_network,
        "the cidr column holds exactly the canonical network the payload named"
    );
    assert_eq!(tags, vec![tag.to_string()], "tag UUID preserved");
    assert_eq!(stored_owner, Some(owner), "owner preserved");
    assert_eq!(external_id, Some(5100), "external metadata preserved");
    assert_eq!(
        stored_piping,
        Some(piping_synced_at),
        "piping watermark preserved"
    );
    assert_eq!(comments, "owned elsewhere", "comments preserved");
    assert_eq!(
        custom_fields,
        json!({"aggregate_note": "reserved"}),
        "a payload without custom fields must not rewrite the stored column"
    );

    // A changed RIR the caller may not read is refused, and the whole statement
    // rolls back, keeping the scalar change it carried as well.
    let refused = json!({"rir_id": other_rir, "description": "rolled back"}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{AGGREGATES}/{aggregate}"),
        Some(refused.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "changed-RIR reference denial status"
    );
    let (stored_rir, stored_description): (Uuid, String) =
        sqlx::query_as("SELECT rir_id, description FROM ipam_aggregate WHERE id = $1")
            .bind(aggregate)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_rir, rir, "a refused change keeps the stored RIR");
    assert_eq!(
        stored_description, "kept description",
        "a refused change keeps the stored scalar state"
    );

    // The same change with READ on the new RIR succeeds.
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            allowed_user,
            "pip368 agg changed rir read",
            "allow",
            "READ",
            other_rir,
        ),
    )
    .await?;
    let changed = json!({"rir_id": other_rir}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{AGGREGATES}/{aggregate}"),
        Some(changed.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "changed-RIR update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["rir_id"], json!(other_rir.to_string()));

    // Omitted fields retain their values; explicit null clears the association
    // and date without changing unrelated payload fields.
    let dated = json!({"date_added": "2026-03-04"}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{AGGREGATES}/{aggregate}"),
        Some(dated.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "date update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["date_added"],
        json!("2026-03-04"),
        "the supplied date is stored"
    );
    assert_eq!(
        body["tenant_id"],
        json!(tenant.to_string()),
        "omitting the tenant preserves its stored association"
    );

    let nulled = json!({"tenant_id": null, "date_added": null}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{AGGREGATES}/{aggregate}"),
        Some(nulled.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "explicit null update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["tenant_id"],
        Value::Null,
        "an explicit null tenant clears the stored association"
    );
    assert_eq!(
        body["date_added"],
        Value::Null,
        "an explicit null date clears the stored date"
    );
    let cleared: (Option<Uuid>, Option<chrono::NaiveDate>) =
        sqlx::query_as("SELECT tenant_id, date_added FROM ipam_aggregate WHERE id = $1")
            .bind(aggregate)
            .fetch_one(&pool)
            .await?;
    assert_eq!(cleared, (None, None), "the stored values are cleared");
    assert_eq!(
        body["description"],
        json!("kept description"),
        "an omitted description keeps the stored value"
    );

    let omitted = json!({"comments": "third"}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{AGGREGATES}/{aggregate}"),
        Some(omitted.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "omitted field update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["tenant_id"],
        Value::Null,
        "an omitted tenant keeps the cleared association"
    );
    assert_eq!(
        body["date_added"],
        Value::Null,
        "an omitted date stays cleared"
    );
    assert_eq!(
        body["comments"],
        json!("third"),
        "the supplied comment is applied"
    );

    // Mutation-only delete of a childless aggregate.
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{AGGREGATES}/{deletable}"),
        None,
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "allowed delete status");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_aggregate WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "allowed delete removes the row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Bulk create pre-authorizes every candidate and every supplied RIR and tenant
/// inside the batch transaction: an object-scoped CREATE deny or an unreadable
/// reference rolls the whole batch back before the first insert, while an SQL
/// conflict inside an authorized batch stays a per-item error with its sibling
/// intact, and an empty or unresolvable batch is a request error.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn aggregate_bulk_create_preauthorizes_the_batch() -> TestResult {
    let harness = isolated_app::harness("pip368_aggregate", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (rir, _) = seed_rir(&pool, "pip368-agg-bulk-rir").await?;
    let (tenant, _) = seed_tenant(&pool, "pip368-agg-bulk-tenant").await?;

    // Authorized batch: both candidates and both references are readable.
    let (allowed_user, allowed_username) = seed_restricted_user(&pool, "pip368-agg-bulk").await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 agg bulk create",
        "allow",
        "CREATE",
        AGGREGATE_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            allowed_user,
            "pip368 agg bulk rir read",
            "allow",
            "READ",
            rir,
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            allowed_user,
            "pip368 agg bulk tenant read",
            "allow",
            "READ",
            tenant,
        ),
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let first = aggregate_prefix();
    let second = aggregate_prefix();
    let batch = json!({"items": [
        {"prefix": first, "rir_id": rir, "tenant_id": tenant},
        {"prefix": second, "rir_id": rir}
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{AGGREGATES}/bulk"),
        Some(batch.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "authorized bulk status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(2),
        "both authorized rows are created"
    );
    assert!(body["errors"].as_array().is_some_and(Vec::is_empty));
    assert_eq!(
        body["created"][0]["prefix"],
        json!(first),
        "the created row carries the stored network"
    );
    assert_eq!(
        body["created"][0]["tenant_id"],
        json!(tenant.to_string()),
        "the created row carries the stored tenant"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_aggregate WHERE prefix = ANY($1::cidr[])")
            .bind(vec![first.clone(), second.clone()])
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 2, "both authorized rows are stored");

    // Object-scoped CREATE deny: the whole batch is refused before any insert.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-agg-bulk-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(denied_user, "pip368 agg bulk coarse", &["CREATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 agg bulk create deny",
        "deny",
        "CREATE",
        AGGREGATE_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused_a = aggregate_prefix();
    let refused_b = aggregate_prefix();
    let refused = json!({"items": [
        {"prefix": refused_a, "rir_id": rir},
        {"prefix": refused_b, "rir_id": rir}
    ]})
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{AGGREGATES}/bulk"),
        Some(refused.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "bulk auth deny status");
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_aggregate WHERE prefix = ANY($1::cidr[])")
            .bind(vec![refused_a, refused_b])
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        persisted, 0,
        "a denied bulk batch must insert nothing, not even its first item"
    );

    // An unreadable tenant in the second item rolls the first item back too:
    // reference decisions run before the first insert.
    let (ref_user, ref_username) = seed_restricted_user(&pool, "pip368-agg-bulk-ref").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(ref_user, "pip368 agg bulk reference", &["CREATE"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(ref_user, "pip368 agg bulk rir ok", "allow", "READ", rir),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            ref_user,
            "pip368 agg bulk tenant ok",
            "allow",
            "READ",
            tenant,
        ),
    )
    .await?;
    let (hidden_tenant, _) = seed_tenant(&pool, "pip368-agg-bulk-hidden").await?;
    let ref_cookie = login(&harness.app, &ref_username).await?;
    let ref_a = aggregate_prefix();
    let ref_b = aggregate_prefix();
    let ref_batch = json!({"items": [
        {"prefix": ref_a, "rir_id": rir, "tenant_id": tenant},
        {"prefix": ref_b, "rir_id": rir, "tenant_id": hidden_tenant}
    ]})
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{AGGREGATES}/bulk"),
        Some(ref_batch.as_str()),
        Some(&ref_cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "unreadable reference in a batch status"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_aggregate WHERE prefix = ANY($1::cidr[])")
            .bind(vec![ref_a, ref_b])
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        persisted, 0,
        "a reference refusal must insert nothing, not even an authorized item"
    );

    // An SQL conflict inside an authorized batch keeps the per-item contract:
    // the description column is `varchar(200)`, so the over-long candidate fails
    // alone while its sibling persists.
    let accepted = aggregate_prefix();
    let over_long = "x".repeat(201);
    let mixed = json!({"items": [
        {"prefix": aggregate_prefix(), "rir_id": rir, "description": over_long},
        {"prefix": accepted, "rir_id": rir}
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{AGGREGATES}/bulk"),
        Some(mixed.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "conflicting batch status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(1),
        "the non-conflicting row is created"
    );
    assert_eq!(
        body["created"][0]["prefix"],
        json!(accepted),
        "the created row is the one that satisfied every column bound"
    );
    let errors = body["errors"].as_array().cloned().unwrap_or_default();
    assert_eq!(errors.len(), 1, "the conflict keeps one per-item error");
    assert!(
        errors[0]
            .as_str()
            .is_some_and(|error| error.contains("Failed to insert aggregate")),
        "the per-item error names its own failure: {errors:?}"
    );

    // An empty batch is a request error before the batch transaction starts.
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{AGGREGATES}/bulk"),
        Some(&json!({"items": []}).to_string()),
        Some(&harness.cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "empty batch status");

    // A RIR that does not exist is a request-level validation failure, not a
    // per-item error and not a stored row.
    let unresolvable = aggregate_prefix();
    let missing =
        json!({"items": [{"prefix": unresolvable, "rir_id": Uuid::now_v7()}]}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{AGGREGATES}/bulk"),
        Some(missing.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a missing batch RIR is a request error"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_aggregate WHERE prefix = $1::cidr")
            .bind(&unresolvable)
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 0, "a refused batch persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The aggregate route has no inbound foreign key, so no child blocks its
/// deletion, and the original missing-id contract is kept: Delete authority is
/// decided on the requested identity first, so an authorized request for an
/// absent row answers 204 while an unauthorized one answers 403.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn aggregate_delete_keeps_the_missing_id_contract() -> TestResult {
    let harness = isolated_app::harness("pip368_aggregate", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (rir, _) = seed_rir(&pool, "pip368-agg-del-rir").await?;
    let (aggregate, _) = seed_aggregate(&pool, rir, None).await?;
    let missing = Uuid::now_v7();

    let (user, username) = seed_restricted_user(&pool, "pip368-agg-del").await?;
    typed_policy(
        &pool,
        user,
        "pip368 agg delete allow",
        "allow",
        "DELETE",
        AGGREGATE_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{AGGREGATES}/{missing}"),
        None,
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "an authorized delete of a missing row keeps its 204"
    );

    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{AGGREGATES}/{aggregate}"),
        None,
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete status");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_aggregate WHERE id = $1")
        .bind(aggregate)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "the row is gone");

    // No Delete authority is refused before the row lookup, so a missing id
    // cannot be probed either.
    let (reader_user, reader_username) = seed_restricted_user(&pool, "pip368-agg-del-none").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(reader_user, "pip368 agg delete none read"),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{AGGREGATES}/{missing}"),
        None,
        Some(&reader_cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unauthorized delete of a missing row is refused"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
