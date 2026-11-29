//! PIP-368: RIR reads are filtered by the caller's typed Inventory row
//! predicate, and create/update/delete/bulk are decided on the stored preimage
//! and the effective candidate by the canonical authorizer inside the write
//! transaction — no coarse Inventory preflight and no standalone READ on any
//! mutation path.
//!
//! The route mount is `/api/v1/inventory/rirs`. RIR scoping is derived coarse in
//! the current policy matrix (`ipam.rir` declares no attribute keys and has no
//! explicit policy row), so the typed fixtures below are seeded directly and
//! labelled: this shape is not publicly authorable and the matrix is unchanged.
//!
//! `ipam_rir` carries `owner_id`, `tags`, `external_id`, `piping_synced_at`,
//! `comments` and `custom_field_data` outside the REST payload. The payload can
//! edit name/slug/is_private/description only, so those columns belong to other
//! owners and must survive every payload write.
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

const RIRS: &str = "/api/v1/inventory/rirs";
const RIR_TOKEN: &str = "ipam.rir";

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

/// A typed policy seeded directly. RIR scoping is derived coarse, so the public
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

/// A real Tag row; the stored UUID is what a RIR's `tags` column keeps.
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

/// A real Owner row; `ipam_rir.owner_id` is a foreign key to it.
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

/// A real ASN row referencing the RIR. Its FK is `NO ACTION` and deferred, so
/// the delete guard must block instead of detaching or cascading it.
async fn seed_asn(pool: &sqlx::PgPool, rir_id: Uuid) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let asn = (Uuid::now_v7().as_u128() % 4_000_000_000) as i64 + 1;
    sqlx::query(
        "INSERT INTO ipam_asn (id, custom_field_data, asn, description, rir_id, comments) \
         VALUES ($1, '{}'::jsonb, $2, '', $3, '')",
    )
    .bind(id)
    .bind(asn)
    .bind(rir_id)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn create_rir(app: &Router, admin: &str, name: &str) -> TestResult<Uuid> {
    let payload = json!({"name": name, "slug": name}).to_string();
    let (status, bytes) =
        common::request_with_auth(app, "POST", RIRS, Some(payload.as_str()), Some(admin), None)
            .await?;
    if status != StatusCode::CREATED {
        return Err(format!("rir create answered {status}").into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    Ok(Uuid::parse_str(value["id"].as_str().ok_or("rir id")?)?)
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

/// A resource-scoped deny hides that row from the page, its total, search, the
/// empty page past the end and the detail, while the public resource-scoped
/// READ allow keeps the rest; a typed READ allow admits the whole class, another
/// class's allow admits nothing, and no applicable grant is refused.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rir_read_scope_filters_page_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_rir", 8).await?;
    let pool = harness.state.db_pool.clone();
    let visible = create_rir(
        &harness.app,
        &harness.cookie,
        &format!("rir-visible-{}", unique_suffix()),
    )
    .await?;
    let denied = create_rir(
        &harness.app,
        &harness.cookie,
        &format!("rir-denied-{}", unique_suffix()),
    )
    .await?;
    let denied_slug: String = sqlx::query_scalar("SELECT slug FROM ipam_rir WHERE id = $1")
        .bind(denied)
        .fetch_one(&pool)
        .await?;

    let (resource_user, resource_username) = seed_restricted_user(&pool, "pip368-rir-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(resource_user, "pip368 rir read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(resource_user, "pip368 rir row deny", "READ", denied),
    )
    .await?;
    let cookie = login(&harness.app, &resource_username).await?;

    // The migrated database ships factory-default rows, so the visible total is
    // the stored row count minus this test's denied row.
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_rir")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{RIRS}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored RIR except the denied row is visible"
    );
    assert!(item_ids(&page).contains(&visible.to_string()));
    assert!(!item_ids(&page).contains(&denied.to_string()));
    let visible_item = page["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"] == json!(visible.to_string()))
        })
        .expect("visible RIR must be in the page");
    assert!(
        visible_item.get("custom_fields").is_none(),
        "the RIR response carries no custom-field projection"
    );
    assert!(
        visible_item.get("owner_id").is_some() && visible_item.get("tags").is_some(),
        "the RIR response carries owner and tags"
    );

    let searched = get_json(
        &harness.app,
        &cookie,
        &format!("{RIRS}?search={denied_slug}&limit=100"),
    )
    .await?;
    assert_eq!(total(&searched), 0, "a denied RIR must not match search");

    let empty_offset =
        get_json(&harness.app, &cookie, &format!("{RIRS}?limit=1&offset=100")).await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{RIRS}/{denied}")).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{RIRS}/{visible}")).await?,
        StatusCode::OK
    );

    // Class scope: a typed READ allow for this object_type, with no coarse
    // Inventory read, admits every RIR.
    let (class_user, class_username) = seed_restricted_user(&pool, "pip368-rir-class").await?;
    typed_policy(
        &pool,
        class_user,
        "pip368 rir class read",
        "allow",
        "READ",
        RIR_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = get_json(&harness.app, &class_cookie, &format!("{RIRS}?limit=100")).await?;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );

    // Class mismatch: a typed READ allow for another class admits no row here.
    let (other_user, other_username) = seed_restricted_user(&pool, "pip368-rir-other").await?;
    typed_policy(
        &pool,
        other_user,
        "pip368 rir other class read",
        "allow",
        "READ",
        "dcim.site",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = get_json(&harness.app, &other_cookie, &format!("{RIRS}?limit=100")).await?;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no RIR"
    );
    assert!(item_ids(&other_page).is_empty());

    // No applicable grant at all is refused, not rendered as an empty page.
    let (none_user, none_username) = seed_restricted_user(&pool, "pip368-rir-none").await?;
    let _ = none_user;
    let none_cookie = login(&harness.app, &none_username).await?;
    assert_eq!(
        get_status(&harness.app, &none_cookie, RIRS).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_status(&harness.app, &none_cookie, &format!("{RIRS}/{visible}")).await?,
        StatusCode::FORBIDDEN
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is decided on the candidate row: a typed CREATE allowance is enough
/// without a coarse collection Create (labelled, not publicly authorable), the
/// public coarse Create alone also permits the write, and either a typed deny or
/// a missing grant refuses it and persists nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rir_create_is_conditional_on_typed_create() -> TestResult {
    let harness = isolated_app::harness("pip368_rir", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (user, username) = seed_restricted_user(&pool, "pip368-rir-create").await?;
    typed_policy(
        &pool,
        user,
        "pip368 rir conditional create",
        "allow",
        "CREATE",
        RIR_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let name = format!("rir-conditional-{}", unique_suffix());
    let payload = json!({"name": name, "slug": name, "is_private": true}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        RIRS,
        Some(payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");
    let created: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(created["name"], json!(name));
    assert_eq!(created["is_private"], json!(true));
    assert_eq!(
        created["owner_id"],
        Value::Null,
        "the route pins the owner to None"
    );
    assert!(
        created.get("custom_fields").is_none(),
        "the create response carries no custom-field projection"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_rir WHERE slug = $1")
        .bind(&name)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 1, "conditional create persists the row");

    // The public resource-level Create grant is sufficient on its own.
    let (coarse_user, coarse_username) = seed_restricted_user(&pool, "pip368-rir-coarse").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(coarse_user, "pip368 rir coarse create", &["CREATE"]),
    )
    .await?;
    let coarse_cookie = login(&harness.app, &coarse_username).await?;
    let coarse_name = format!("rir-coarse-{}", unique_suffix());
    let coarse_payload = json!({"name": coarse_name, "slug": coarse_name}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        RIRS,
        Some(coarse_payload.as_str()),
        Some(&coarse_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "public coarse create status");

    // The same public coarse Create with an object-scoped CREATE deny refuses.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-rir-create-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(denied_user, "pip368 rir coarse create deny", &["CREATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 rir create deny",
        "deny",
        "CREATE",
        RIR_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused = format!("rir-create-denied-{}", unique_suffix());
    let refused_payload = json!({"name": refused, "slug": refused}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        RIRS,
        Some(refused_payload.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed create deny status");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_rir WHERE slug = $1")
        .bind(&refused)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused create persists nothing");

    // No Create grant at all: a read-only caller is refused and stores nothing.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-rir-create-none").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(reader_user, "pip368 rir create none read"),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let unprivileged = format!("rir-create-none-{}", unique_suffix());
    let unprivileged_payload = json!({"name": unprivileged, "slug": unprivileged}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        RIRS,
        Some(unprivileged_payload.as_str()),
        Some(&reader_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no-create status");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_rir WHERE slug = $1")
        .bind(&unprivileged)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "no-create persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the stored/candidate row: object-scoped
/// UPDATE and DELETE denies leave the row untouched, while a mutation-only
/// update (no standalone READ) returns the stored row with its real tag UUID,
/// owner, import metadata, comments and stored custom fields intact.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rir_update_and_delete_authority_keeps_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_rir", 8).await?;
    let pool = harness.state.db_pool.clone();
    let rir_id = create_rir(
        &harness.app,
        &harness.cookie,
        &format!("rir-mutate-{}", unique_suffix()),
    )
    .await?;
    let deletable = create_rir(
        &harness.app,
        &harness.cookie,
        &format!("rir-deletable-{}", unique_suffix()),
    )
    .await?;
    let tag = seed_tag(&pool, "pip368-rir-tag").await?;
    let owner = seed_owner(&pool, "pip368-rir-owner").await?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    let stored_fields = json!({"rir_note": "kept", "retired_import_key": {"keep": true}});
    sqlx::query(
        "UPDATE ipam_rir \
         SET tags = $2, owner_id = $3, external_id = $4, piping_synced_at = $5, \
             comments = 'imported comment', custom_field_data = $6 \
         WHERE id = $1",
    )
    .bind(rir_id)
    .bind(vec![tag.to_string()])
    .bind(owner)
    .bind(4242_i64)
    .bind(piping_synced_at)
    .bind(&stored_fields)
    .execute(&pool)
    .await?;
    let original_slug: String = sqlx::query_scalar("SELECT slug FROM ipam_rir WHERE id = $1")
        .bind(rir_id)
        .fetch_one(&pool)
        .await?;

    // The denied caller holds a broad Inventory UPDATE/DELETE allow; every
    // refusal below is the object-scoped deny.
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-rir-denied").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            "pip368 rir denied broad",
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 rir update deny",
        "deny",
        "UPDATE",
        RIR_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_deny(denied_user, "pip368 rir delete deny", "DELETE", deletable),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;

    let update = json!({"name": "rir-renamed-denied", "slug": "rir-renamed-denied"}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RIRS}/{rir_id}"),
        Some(update.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let stored_slug: String = sqlx::query_scalar("SELECT slug FROM ipam_rir WHERE id = $1")
        .bind(rir_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        stored_slug, original_slug,
        "a denied update must not change the row"
    );

    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{RIRS}/{deletable}"),
        None,
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let still_there: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_rir WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(still_there, 1, "a denied delete must keep the row");

    // Mutation-only authority: typed UPDATE and DELETE allows, no standalone
    // READ grant for the caller.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-rir-allowed").await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 rir update allow",
        "allow",
        "UPDATE",
        RIR_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 rir delete allow",
        "allow",
        "DELETE",
        RIR_TOKEN,
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let new_slug = format!("rir-renamed-{}", unique_suffix());
    let allowed =
        json!({"name": "rir-renamed", "slug": new_slug, "description": "kept description"})
            .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RIRS}/{rir_id}"),
        Some(allowed.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["slug"], json!(new_slug));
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
        json!(4242),
        "the stored response carries the preserved import id"
    );

    let (tags, stored_owner, custom_fields, external_id, stored_piping, comments): (
        Vec<String>,
        Option<Uuid>,
        Value,
        Option<i64>,
        Option<chrono::DateTime<chrono::Utc>>,
        String,
    ) = sqlx::query_as(
        "SELECT tags, owner_id, custom_field_data, external_id, piping_synced_at, comments \
         FROM ipam_rir WHERE id = $1",
    )
    .bind(rir_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(tags, vec![tag.to_string()], "tag UUID preserved");
    assert_eq!(stored_owner, Some(owner), "owner preserved");
    assert_eq!(external_id, Some(4242), "external metadata preserved");
    assert_eq!(
        stored_piping,
        Some(piping_synced_at),
        "piping watermark preserved"
    );
    assert_eq!(comments, "imported comment", "comments preserved");
    assert_eq!(
        custom_fields, stored_fields,
        "a payload without custom fields must not rewrite the stored column"
    );

    // An omitted slug keeps the stored slug instead of being regenerated, and an
    // explicit null description is an omission, not a reset.
    let omitted =
        json!({"name": "rir-renamed-again", "description": null, "is_private": true}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RIRS}/{rir_id}"),
        Some(omitted.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "omitted slug update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["slug"], json!(new_slug), "omitted slug is unchanged");
    assert_eq!(
        body["description"],
        json!("kept description"),
        "a null description keeps the stored value"
    );
    assert_eq!(body["is_private"], json!(true), "explicit flag is applied");

    // A payload that omits the flag keeps the stored value too.
    let third = json!({"name": "rir-renamed-third"}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{RIRS}/{rir_id}"),
        Some(third.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "omitted flag update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["is_private"],
        json!(true),
        "an omitted flag keeps the stored value"
    );

    // Mutation-only delete of a childless RIR.
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{RIRS}/{deletable}"),
        None,
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "allowed delete status");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_rir WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "allowed delete removes the row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Bulk create pre-authorizes every candidate inside the batch transaction: an
/// object-scoped CREATE deny rolls the whole batch back before the first insert,
/// while an SQL duplicate inside an authorized batch stays a per-item error and
/// an unparsable item is a request error.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rir_bulk_create_is_atomic_on_authorization() -> TestResult {
    let harness = isolated_app::harness("pip368_rir", 8).await?;
    let pool = harness.state.db_pool.clone();

    // Authorized batch: both candidates are created.
    let (allowed_user, allowed_username) = seed_restricted_user(&pool, "pip368-rir-bulk").await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 rir bulk create",
        "allow",
        "CREATE",
        RIR_TOKEN,
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let first = format!("rir-bulk-a-{}", unique_suffix());
    let second = format!("rir-bulk-b-{}", unique_suffix());
    let batch = json!({"items": [{"name": first}, {"name": second}]}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{RIRS}/bulk"),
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

    // Object-scoped CREATE deny: the whole batch is refused before any insert.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-rir-bulk-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(denied_user, "pip368 rir bulk coarse", &["CREATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 rir bulk create deny",
        "deny",
        "CREATE",
        RIR_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused_a = format!("rir-bulk-denied-a-{}", unique_suffix());
    let refused_b = format!("rir-bulk-denied-b-{}", unique_suffix());
    let refused = json!({"items": [{"name": refused_a}, {"name": refused_b}]}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{RIRS}/bulk"),
        Some(refused.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "bulk auth deny status");
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_rir WHERE slug = ANY($1::text[])")
            .bind(vec![refused_a.clone(), refused_b.clone()])
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        persisted, 0,
        "a denied bulk batch must insert nothing, not even its first item"
    );

    // An SQL duplicate inside an authorized batch keeps the per-item contract.
    let conflict_name = format!("rir-bulk-conflict-{}", unique_suffix());
    let fresh = format!("rir-bulk-fresh-{}", unique_suffix());
    let mixed = json!({"items": [{"name": conflict_name}, {"name": fresh}]}).to_string();
    let conflict_payload = json!({"name": conflict_name, "slug": conflict_name}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        RIRS,
        Some(conflict_payload.as_str()),
        Some(&harness.cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conflict control row status");
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{RIRS}/bulk"),
        Some(mixed.as_str()),
        Some(&harness.cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "duplicate batch status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(1),
        "the non-conflicting row is created"
    );
    let errors = body["errors"].as_array().cloned().unwrap_or_default();
    assert_eq!(errors.len(), 1, "the duplicate keeps one per-item error");
    assert!(
        errors[0]
            .as_str()
            .is_some_and(|error| error.contains(&conflict_name)),
        "the per-item error names its candidate: {errors:?}"
    );

    // A malformed item is a request error before the batch transaction starts.
    let malformed =
        json!({"items": [{"name": format!("rir-bulk-bad-{}", unique_suffix())}, {"name": ""}]})
            .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{RIRS}/bulk"),
        Some(malformed.as_str()),
        Some(&harness.cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "malformed item status");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Inbound ASN references block the delete instead of detaching or cascading
/// them: the blocker is withheld from a caller without READ on it, projected
/// with a readable control, and a childless RIR still deletes with 204.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rir_delete_reports_inbound_asn_blockers() -> TestResult {
    let harness = isolated_app::harness("pip368_rir", 8).await?;
    let pool = harness.state.db_pool.clone();
    let blocked = create_rir(
        &harness.app,
        &harness.cookie,
        &format!("rir-blocked-{}", unique_suffix()),
    )
    .await?;
    let asn = seed_asn(&pool, blocked).await?;

    // Delete authority without any READ grant: the blocker identity stays
    // private and the row and its child are untouched.
    let (user, username) = seed_restricted_user(&pool, "pip368-rir-blocker").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(user, "pip368 rir delete", &["DELETE"]),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{RIRS}/{blocked}"),
        None,
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "private blocker status");
    let hidden: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(hidden["code"], json!("CONFLICT"));
    assert_eq!(hidden["reason_code"], json!("DELETE_BLOCKED"));
    assert!(
        hidden.get("details").is_none(),
        "unreadable blockers must not be projected"
    );
    assert!(
        !hidden.to_string().contains(&asn.to_string()),
        "the private blocker body must not name the ASN"
    );

    let rir_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_rir WHERE id = $1")
        .bind(blocked)
        .fetch_one(&pool)
        .await?;
    let asn_reference: Option<Uuid> =
        sqlx::query_scalar("SELECT rir_id FROM ipam_asn WHERE id = $1")
            .bind(asn)
            .fetch_one(&pool)
            .await?;
    assert_eq!(rir_rows, 1, "a blocked delete keeps the RIR row");
    assert_eq!(
        asn_reference,
        Some(blocked),
        "a blocked delete keeps the inbound reference"
    );

    // The same caller with a READ ceiling on the blocker gets the detail.
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 rir blocker read"),
    )
    .await?;
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{RIRS}/{blocked}"),
        None,
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "readable blocker status");
    let readable: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(readable["code"], json!("DELETE_BLOCKED"));
    let blockers = readable["details"]["blockers"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        blockers
            .iter()
            .any(|group| group["table"] == json!("ipam_asn")),
        "the readable blocker names the ASN table: {readable}"
    );

    // A childless RIR deletes with 204.
    let empty = create_rir(
        &harness.app,
        &harness.cookie,
        &format!("rir-empty-{}", unique_suffix()),
    )
    .await?;
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{RIRS}/{empty}"),
        None,
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "childless delete status");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_rir WHERE id = $1")
        .bind(empty)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "childless delete removes the row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
