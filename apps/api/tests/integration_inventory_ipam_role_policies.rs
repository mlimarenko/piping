//! PIP-368: IPAM-role reads are filtered by the caller's typed Inventory row
//! predicate, and every IPAM-role mutation is decided by the canonical
//! authorizer inside the repository's write transaction — no coarse Inventory
//! preflight stands in for a per-object decision.
//!
//! The route mount is `/api/v1/inventory/ipam_roles`. `ipam.role` scoping is
//! derived coarse in the current policy matrix (the registry declares no
//! attribute keys and there is no explicit policy row), so the typed fixtures
//! below are seeded directly and labelled: that shape is not publicly authorable
//! and the matrix is unchanged.
//!
//! The payload edits `name`, `slug`, `weight` and `description` only; the owner,
//! the tag catalogue value, the custom-field document, the comments and the
//! import watermark belong to other owners and are asserted unchanged. `weight`
//! is the NetBox sort metadata: the schema's `weight >= 0` check is its only
//! rule and the response renders the stored `smallint`.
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

const IPAM_ROLES: &str = "/api/v1/inventory/ipam_roles";
const IPAM_ROLE_TOKEN: &str = "ipam.role";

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

/// A typed policy seeded directly. IPAM-role scoping is derived coarse, so the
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
    .bind(json!({"attributes": {"object_type": IPAM_ROLE_TOKEN}}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await
}

async fn seed_role(pool: &sqlx::PgPool, prefix: &str, weight: i16) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO ipam_role \
         (id, custom_field_data, name, slug, weight, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, $3, '', '')",
    )
    .bind(id)
    .bind(&name)
    .bind(weight)
    .execute(pool)
    .await?;
    Ok((id, name))
}

/// Write the columns other owners own: the owner, the tag catalogue value, the
/// custom-field document, the comments and the import watermark.
async fn seed_role_owned_metadata(
    pool: &sqlx::PgPool,
    id: Uuid,
    owner: Uuid,
    tag: Uuid,
    description: &str,
    synced_at: chrono::DateTime<chrono::Utc>,
) -> TestResult {
    sqlx::query(
        "UPDATE ipam_role SET owner_id = $2, tags = ARRAY[$3]::text[], description = $4, \
         external_id = 8411, custom_field_data = '{\"role_note\":\"kept\"}'::jsonb, \
         comments = 'owned elsewhere', piping_synced_at = $5 WHERE id = $1",
    )
    .bind(id)
    .bind(owner)
    .bind(tag.to_string())
    .bind(description)
    .bind(synced_at)
    .execute(pool)
    .await?;
    Ok(())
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

async fn role_rows_named(pool: &sqlx::PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM ipam_role WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

/// A page, its total, an empty offset page, search and the detail read all
/// describe the same visible candidate set: the coarse resource grant decides
/// the request, an object-scoped deny hides one row, a labelled class-level deny
/// fixture empties the class, and no grant at all is refused instead of answered
/// with an empty collection.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ipam_role_read_scope_page_search_count_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_ipamrole", 8).await?;
    let pool = harness.state.db_pool.clone();

    let (alpha, alpha_name) = seed_role(&pool, "pip368-ipamrole-alpha", 1000).await?;
    let (beta, _) = seed_role(&pool, "pip368-ipamrole-beta", 250).await?;
    let (gamma, _) = seed_role(&pool, "pip368-ipamrole-gamma", 500).await?;
    let (denied, _) = seed_role(&pool, "pip368-ipamrole-denied", 700).await?;
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_role")
        .fetch_one(&pool)
        .await?;

    // The public writer refuses a typed `ipam.role` policy: the class is derived
    // coarse, so the typed fixture below is seeded directly and labelled.
    let (user, username) = seed_restricted_user(&pool, "pip368-ipamrole-read").await?;
    let refused = create_policy(
        &harness.app,
        &harness.cookie,
        &json!({
            "name": format!("pip368 ipamrole typed authoring {user}"),
            "effect": "deny",
            "actions": ["READ"],
            "resource_types": ["inventory"],
            "constraints": {"attributes": {"object_type": IPAM_ROLE_TOKEN}},
            "subjects": [format!("user:{user}")],
            "resources": [],
            "enabled": true
        }),
    )
    .await?;
    assert!(
        !refused.is_success(),
        "an object_type-discriminated ipam.role policy is not publicly authorable: {refused}"
    );
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(user, &format!("pip368 ipamrole read {user}"), &["READ"]),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 ipamrole row deny {user}"),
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
        &format!("{IPAM_ROLES}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored role except the denied row is visible"
    );
    assert!(!item_ids(&page).contains(&denied.to_string()));
    for visible in [alpha, beta, gamma] {
        assert!(
            item_ids(&page).contains(&visible.to_string()),
            "an authorized row stays visible"
        );
    }

    let alpha_item = item(&page, alpha).expect("the authorized row is in the page");
    assert_eq!(alpha_item["name"], json!(alpha_name.as_str()));
    assert_eq!(alpha_item["slug"], json!(alpha_name.as_str()));
    assert_eq!(
        alpha_item["weight"],
        json!(1000),
        "the stored smallint weight is numeric in the response"
    );
    assert_eq!(alpha_item["owner_id"], Value::Null);
    assert_eq!(alpha_item["tags"], json!([]));
    assert_eq!(alpha_item["external_id"], Value::Null);
    for absent in ["custom_fields", "labels", "count"] {
        assert!(
            alpha_item.get(absent).is_none(),
            "the response carries no {absent}: {alpha_item}"
        );
    }

    // Ordering is the stored numeric weight, compared against the database's own
    // order over the same visible set. A text ordering of the `smallint` would
    // place 1000 before 110, so the weight sequence discriminates them.
    let ordered = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{IPAM_ROLES}?limit=100&sort=weight&order=asc"),
        None,
    )
    .await?
    .1;
    let rendered_weights: Vec<i64> = ordered["items"]
        .as_array()
        .ok_or("ordered page items")?
        .iter()
        .filter_map(|row| row["weight"].as_i64())
        .collect();
    let stored_weights: Vec<i16> = sqlx::query_scalar(
        "SELECT weight FROM ipam_role WHERE id <> $1 ORDER BY weight ASC LIMIT 100",
    )
    .bind(denied)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        rendered_weights,
        stored_weights
            .into_iter()
            .map(i64::from)
            .collect::<Vec<i64>>(),
        "the numeric weight ordering matches the actual stored rows"
    );

    let searched = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{IPAM_ROLES}?search={alpha_name}"),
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
        &format!("{IPAM_ROLES}?limit=100&offset=500"),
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
        &format!("{IPAM_ROLES}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["id"], json!(alpha.to_string()));
    let (status, _) = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{IPAM_ROLES}/{denied}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a hidden row reads as missing on detail"
    );

    // The labelled class-level deny fixture hides every row of the class without
    // turning the collection into a 403.
    let (class_user, class_username) = seed_restricted_user(&pool, "pip368-ipamrole-class").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            class_user,
            &format!("pip368 ipamrole class read {class_user}"),
            &["READ"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        class_user,
        &format!("pip368 ipamrole class deny {class_user}"),
        "deny",
        "READ",
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = request(
        &harness.app,
        &class_cookie,
        "GET",
        &format!("{IPAM_ROLES}?limit=100"),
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
        &format!("{IPAM_ROLES}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // No Inventory read grant at all is refused, never an empty collection.
    let (_no_grant_user, no_grant_username) =
        seed_restricted_user(&pool, "pip368-ipamrole-nogrant").await?;
    let no_grant_cookie = login(&harness.app, &no_grant_username).await?;
    let (status, _) = request(&harness.app, &no_grant_cookie, "GET", IPAM_ROLES, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = request(
        &harness.app,
        &no_grant_cookie,
        "GET",
        &format!("{IPAM_ROLES}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is decided on the candidate row: the labelled typed conditional Create
/// and the public coarse Create both work, an omitted `weight` keeps the stored
/// default while an explicit value is stored as given, and a typed Create deny or
/// a missing Create grant persists nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ipam_role_typed_and_coarse_create_defaults() -> TestResult {
    let harness = isolated_app::harness("pip368_ipamrole", 8).await?;
    let pool = harness.state.db_pool.clone();

    let (user, username) = seed_restricted_user(&pool, "pip368-ipamrole-wcond").await?;
    typed_policy(
        &pool,
        user,
        &format!("pip368 ipamrole conditional create {user}"),
        "allow",
        "CREATE",
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;
    let name = format!("pip368-ipamrole-wcond-{}", unique_suffix());
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        IPAM_ROLES,
        Some(json!({"name": name, "weight": 250, "description": "conditional create"})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create: {body}");
    assert_eq!(body["name"], json!(name.as_str()));
    assert_eq!(body["slug"], json!(name.as_str()));
    assert_eq!(body["weight"], json!(250));
    assert_eq!(body["description"], json!("conditional create"));
    assert_eq!(body["owner_id"], Value::Null);
    assert_eq!(body["tags"], json!([]));
    let created = Uuid::parse_str(body["id"].as_str().ok_or("created id")?)?;
    let stored: (
        i16,
        String,
        Option<Uuid>,
        Value,
        String,
        Option<i64>,
        Vec<String>,
    ) = sqlx::query_as(
        "SELECT weight, description, owner_id, custom_field_data, comments, external_id, tags \
             FROM ipam_role WHERE id = $1",
    )
    .bind(created)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored.0, 250, "the explicit smallint weight is stored");
    assert_eq!(stored.1, "conditional create");
    assert_eq!(stored.2, None, "the payload sets no owner");
    assert_eq!(
        stored.3,
        json!({}),
        "the custom-field document keeps its default"
    );
    assert_eq!(stored.4, "", "comments keep their schema default");
    assert_eq!(stored.5, None, "no import identity is written");
    assert!(stored.6.is_empty(), "the created row starts untagged");
    assert!(body.get("piping_synced_at").is_none());

    // The public coarse resource-level Create grant is sufficient on its own:
    // the omitted weight and description come back as the stored values.
    let (coarse_user, coarse_username) =
        seed_restricted_user(&pool, "pip368-ipamrole-wcoarse").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            coarse_user,
            &format!("pip368 ipamrole coarse create {coarse_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    let coarse_cookie = login(&harness.app, &coarse_username).await?;
    let coarse_name = format!("pip368-ipamrole-wcoarse-{}", unique_suffix());
    let (status, coarse_body) = request(
        &harness.app,
        &coarse_cookie,
        "POST",
        IPAM_ROLES,
        Some(json!({"name": coarse_name})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "public coarse create: {coarse_body}"
    );
    assert_eq!(
        coarse_body["weight"],
        json!(1000),
        "an omitted weight keeps the NetBox default"
    );
    assert_eq!(
        coarse_body["description"],
        json!(""),
        "the response is the stored row: the NOT NULL description keeps its empty default"
    );
    assert_eq!(coarse_body["external_id"], Value::Null);

    // The schema's `weight >= 0` check accepts its boundary and no extra domain
    // rule is invented above it.
    let zero_name = format!("pip368-ipamrole-wzero-{}", unique_suffix());
    let (status, zero_body) = request(
        &harness.app,
        &coarse_cookie,
        "POST",
        IPAM_ROLES,
        Some(json!({"name": zero_name, "weight": 0})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "zero weight: {zero_body}");
    assert_eq!(zero_body["weight"], json!(0));

    // The same public coarse Create with a labelled typed CREATE deny refuses.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-ipamrole-wdeny").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            &format!("pip368 ipamrole coarse create deny {denied_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        &format!("pip368 ipamrole create deny {denied_user}"),
        "deny",
        "CREATE",
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let denied_name = format!("pip368-ipamrole-wdeny-{}", unique_suffix());
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        IPAM_ROLES,
        Some(json!({"name": denied_name})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed create deny status");
    assert_eq!(role_rows_named(&pool, &denied_name).await?, 0);

    // No Create grant at all persists nothing.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-ipamrole-wnocreate").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            reader_user,
            &format!("pip368 ipamrole no-create read {reader_user}"),
            &["READ"],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let unprivileged_name = format!("pip368-ipamrole-wnocreate-{}", unique_suffix());
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        IPAM_ROLES,
        Some(json!({"name": unprivileged_name})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no-create status");
    assert_eq!(role_rows_named(&pool, &unprivileged_name).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the object alone: mutation-only authority
/// suffices, an omitted column keeps its stored value and a `null` description
/// cannot clear it, the owner/tag/custom-field/comment/import columns keep their
/// own values, and an object deny still refuses the change.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ipam_role_update_delete_authority_and_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_ipamrole", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (role, role_name) = seed_role(&pool, "pip368-ipamrole-mut", 300).await?;
    let owner = seed_owner(&pool, "pip368-ipamrole-mut").await?;
    let tag = seed_tag(&pool, "pip368-ipamrole-mut").await?;
    let synced_at = chrono::Utc::now().trunc_subsecs(6);
    seed_role_owned_metadata(&pool, role, owner, tag, "stored description", synced_at).await?;
    let (spare, _) = seed_role(&pool, "pip368-ipamrole-spare", 400).await?;

    // A broad UPDATE/DELETE allow with a labelled typed UPDATE deny on the class.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-ipamrole-mutdeny").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            &format!("pip368 ipamrole update deny broad {denied_user}"),
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        &format!("pip368 ipamrole update deny {denied_user}"),
        "deny",
        "UPDATE",
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "PUT",
        &format!("{IPAM_ROLES}/{role}"),
        Some(json!({"name": "denied rewrite", "weight": 1})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let kept: (String, i16, String) =
        sqlx::query_as("SELECT name, weight, description FROM ipam_role WHERE id = $1")
            .bind(role)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        kept,
        (role_name.clone(), 300, "stored description".to_string()),
        "a denied update changes no payload column"
    );

    // Mutation-only authority: typed UPDATE and DELETE allows, no standalone
    // READ grant.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-ipamrole-mutallow").await?;
    typed_policy(
        &pool,
        allowed_user,
        &format!("pip368 ipamrole update allow {allowed_user}"),
        "allow",
        "UPDATE",
    )
    .await?;
    typed_policy(
        &pool,
        allowed_user,
        &format!("pip368 ipamrole delete allow {allowed_user}"),
        "allow",
        "DELETE",
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{IPAM_ROLES}/{role}"),
        Some(json!({"description": "first description"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update: {body}");
    assert_eq!(body["description"], json!("first description"));
    assert_eq!(body["name"], json!(role_name.as_str()));
    assert_eq!(body["weight"], json!(300));
    assert_eq!(body["owner_id"], json!(owner.to_string()));
    assert_eq!(body["tags"], json!([tag.to_string()]));

    let preserved: (
        Option<Uuid>,
        Vec<String>,
        Value,
        Option<i64>,
        String,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT owner_id, tags, custom_field_data, external_id, comments, piping_synced_at \
         FROM ipam_role WHERE id = $1",
    )
    .bind(role)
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
        json!({"role_note": "kept"}),
        "a payload without custom fields must not rewrite the stored column"
    );
    assert_eq!(preserved.3, Some(8411), "import metadata survives");
    assert_eq!(preserved.4, "owned elsewhere", "comments survive");
    assert_eq!(preserved.5, Some(synced_at), "the watermark survives");

    // An omitted column keeps its stored value; a `null` description is the same
    // omission, so the payload has no documented clear.
    let renamed = format!("pip368-ipamrole-renamed-{}", unique_suffix());
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{IPAM_ROLES}/{role}"),
        Some(json!({"name": renamed, "description": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "partial update: {body}");
    assert_eq!(body["name"], json!(renamed.as_str()));
    assert_eq!(
        body["description"],
        json!("first description"),
        "an absent or null description keeps the stored value"
    );
    assert_eq!(body["weight"], json!(300), "an omitted weight is kept");

    // An object-scoped deny still refuses the change.
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            allowed_user,
            &format!("pip368 ipamrole object update deny {allowed_user}"),
            "deny",
            "UPDATE",
            role,
        ),
    )
    .await?;
    let (status, _) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{IPAM_ROLES}/{role}"),
        Some(json!({"weight": 900})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "object update deny status");
    let unchanged: i16 = sqlx::query_scalar("SELECT weight FROM ipam_role WHERE id = $1")
        .bind(role)
        .fetch_one(&pool)
        .await?;
    assert_eq!(unchanged, 300);

    // Delete authority is decided on the requested identity: the authorized
    // caller deletes an existing row and keeps the existing zero-row 204 for an
    // absent one; a caller with no Delete grant is refused before the lookup.
    let (status, _) = request(
        &harness.app,
        &allowed_cookie,
        "DELETE",
        &format!("{IPAM_ROLES}/{spare}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_role WHERE id = $1")
        .bind(spare)
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 0);

    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-ipamrole-delnone").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            reader_user,
            &format!("pip368 ipamrole delete none read {reader_user}"),
            &["READ"],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let missing = Uuid::now_v7();
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{IPAM_ROLES}/{missing}"),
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
        &allowed_cookie,
        "DELETE",
        &format!("{IPAM_ROLES}/{missing}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized missing id");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Delete is decided on the requested identity and then through the shared FK
/// guard: a real inbound `ipam_vlan.role_id` blocks it without detaching or
/// cascading anything, the blocker identity is projected only to a caller that
/// may read the VLAN, and an unreferenced role is removed.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ipam_role_delete_blocked_by_inbound_vlan() -> TestResult {
    let harness = isolated_app::harness("pip368_ipamrole", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (role, role_name) = seed_role(&pool, "pip368-ipamrole-del", 600).await?;
    let vlan = Uuid::now_v7();
    let vlan_name = format!("pip368-ipamrole-del-vlan-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO ipam_vlan \
         (id, custom_field_data, vid, name, status, description, role_id, comments) \
         VALUES ($1, '{}'::jsonb, 4243, $2, 'active', '', $3, '')",
    )
    .bind(vlan)
    .bind(&vlan_name)
    .bind(role)
    .execute(&pool)
    .await?;

    // A caller with Delete authority and no READ: the guard's block is refused
    // privately, without naming the referencing VLAN.
    let (private_user, private_username) =
        seed_restricted_user(&pool, "pip368-ipamrole-del-private").await?;
    typed_policy(
        &pool,
        private_user,
        &format!("pip368 ipamrole delete private {private_user}"),
        "allow",
        "DELETE",
    )
    .await?;
    let private_cookie = login(&harness.app, &private_username).await?;
    let (status, body) = request(
        &harness.app,
        &private_cookie,
        "DELETE",
        &format!("{IPAM_ROLES}/{role}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "a referenced role is blocked");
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
        seed_restricted_user(&pool, "pip368-ipamrole-del-reader").await?;
    typed_policy(
        &pool,
        reader_user,
        &format!("pip368 ipamrole delete reader {reader_user}"),
        "allow",
        "DELETE",
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            reader_user,
            &format!("pip368 ipamrole blocker read {reader_user}"),
            &["READ"],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, body) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{IPAM_ROLES}/{role}"),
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
        "the readable blocker names the VLAN that holds the role: {body}"
    );

    // The database anchor: the role and the referencing VLAN keep their link.
    let retained: (i64, Option<Uuid>, String) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM ipam_role WHERE id = $1), \
                (SELECT role_id FROM ipam_vlan WHERE id = $2), \
                (SELECT name FROM ipam_role WHERE id = $1)",
    )
    .bind(role)
    .bind(vlan)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        retained,
        (1, Some(role), role_name.clone()),
        "a blocked delete keeps the role and an unchanged foreign key"
    );

    // Once the referencing VLAN is gone, the same delete succeeds.
    sqlx::query("DELETE FROM ipam_vlan WHERE id = $1")
        .bind(vlan)
        .execute(&pool)
        .await?;
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{IPAM_ROLES}/{role}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_role WHERE id = $1")
        .bind(role)
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 0, "an unreferenced role is removed");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Bulk create keeps the original atomic-authorization/per-item contract: every
/// item is decided before the first insert, a real unique conflict stays a
/// per-item error beside its surviving sibling, and a refused batch persists
/// nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ipam_role_bulk_authority_and_savepoints() -> TestResult {
    let harness = isolated_app::harness("pip368_ipamrole", 8).await?;
    let pool = harness.state.db_pool.clone();

    let (user, username) = seed_restricted_user(&pool, "pip368-ipamrole-bulk").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            user,
            &format!("pip368 ipamrole bulk create {user}"),
            &["CREATE"],
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let suffix = unique_suffix();
    let first = format!("pip368-ipamrole-bulk-a-{suffix}");
    let second = format!("pip368-ipamrole-bulk-b-{suffix}");
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{IPAM_ROLES}/bulk"),
        Some(json!({"items": [
            {"name": first.clone(), "weight": 11},
            {"name": second.clone()}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk create status: {body}");
    assert_eq!(body["created"].as_array().map(Vec::len), Some(2), "{body}");
    assert_eq!(body["errors"].as_array().map(Vec::len), Some(0), "{body}");
    let created = body["created"].as_array().ok_or("created missing")?;
    assert_eq!(created[0]["weight"], json!(11));
    assert_eq!(
        created[1]["weight"],
        json!(1000),
        "an omitted item weight keeps the stored default"
    );
    for row in created {
        assert_eq!(row["owner_id"], Value::Null);
        assert_eq!(row["description"], json!(""));
    }

    // The request boundary rejects a blank name before any item is inserted.
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{IPAM_ROLES}/bulk"),
        Some(json!({"items": [{"name": "   "}]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a blank name is a request error, not a per-item partial result: {body}"
    );

    // The real `ipam_role_name_key` unique constraint stays a per-item error
    // while its sibling persists.
    let conflict_name = format!("pip368-ipamrole-bulk-conflict-{suffix}");
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        &format!("{IPAM_ROLES}/bulk"),
        Some(json!({"items": [
            {"name": conflict_name.clone()},
            {"name": conflict_name.clone()}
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
        role_rows_named(&pool, &conflict_name).await?,
        1,
        "the savepoint keeps the successful sibling and rolls back only the conflict"
    );

    // A batch with no Create authority is refused as a request and persists
    // neither item.
    let (ref_user, ref_username) = seed_restricted_user(&pool, "pip368-ipamrole-bulkref").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            ref_user,
            &format!("pip368 ipamrole bulk ref read {ref_user}"),
            &["READ"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        ref_user,
        &format!("pip368 ipamrole bulk ref deny {ref_user}"),
        "deny",
        "CREATE",
    )
    .await?;
    let ref_cookie = login(&harness.app, &ref_username).await?;
    let refused_a = format!("pip368-ipamrole-bulkref-a-{suffix}");
    let refused_b = format!("pip368-ipamrole-bulkref-b-{suffix}");
    let (status, _) = request(
        &harness.app,
        &ref_cookie,
        "POST",
        &format!("{IPAM_ROLES}/bulk"),
        Some(json!({"items": [
            {"name": refused_a.clone()},
            {"name": refused_b.clone()}
        ]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a denied batch is refused as a request"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_role WHERE name = ANY($1)")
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
