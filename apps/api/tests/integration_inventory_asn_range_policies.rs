//! PIP-368: ASN range reads are filtered by the caller's typed Inventory row
//! predicate, and create/update/delete/bulk are decided on the stored preimage,
//! the effective candidate and every newly attached reference by the canonical
//! authorizer inside the write transaction — no coarse Inventory preflight and no
//! standalone READ on any mutation path.
//!
//! The route mount is `/api/v1/inventory/asn-ranges`. ASN range scoping is
//! derived coarse in the current policy matrix (`ipam.asnrange` declares no
//! attribute keys and has no explicit policy row), so the typed fixtures below
//! are seeded directly and labelled: this shape is not publicly authorable and
//! the matrix is unchanged.
//!
//! `ipam_asnrange.owner_id` is a foreign key to `users_owner`, not to
//! `identity_user`. The owner label therefore comes from the canonical owner
//! table, and an identity row that happens to share the UUID must never supply
//! the label. `ipam_asnrange` also carries `tags`, `custom_field_data`,
//! `external_id` and `piping_synced_at` outside the REST payload, so those
//! columns belong to other owners and must survive every payload write.
//!
//! `start` and `end` are stored `bigint` boundaries: the fixtures never invent a
//! containment or membership rule, they only order and compare stored values.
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

const ASN_RANGES: &str = "/api/v1/inventory/asn-ranges";
const ASN_RANGE_TOKEN: &str = "ipam.asnrange";

/// A unique ASN interval. The values are plain stored numbers: nothing in this
/// slice derives membership, containment or counts from them.
fn asn_interval() -> (i64, i64) {
    let value = Uuid::now_v7().as_u128();
    let start = 65_536 + (value % 30_000) as i64;
    (start, start + 99)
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

/// An identity row whose UUID deliberately collides with an owner UUID. It must
/// never become the owner label: `ipam_asnrange.owner_id` references
/// `users_owner`.
async fn seed_colliding_identity(
    pool: &sqlx::PgPool,
    id: Uuid,
    prefix: &str,
) -> TestResult<(String, String)> {
    let username = format!("{prefix}-identity-{}", unique_suffix());
    let email = format!("{username}@test.local");
    sqlx::query(
        "INSERT INTO identity_user (id,username,email,status,auth_source) \
         VALUES ($1,$2,$3,'active','local')",
    )
    .bind(id)
    .bind(&username)
    .bind(&email)
    .execute(pool)
    .await?;
    Ok((username, email))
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

/// A typed policy seeded directly. ASN range scoping is derived coarse, so the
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

/// A real RIR row; `ipam_asnrange.rir_id` is a required foreign key to it.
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

/// A real Tenant row; `ipam_asnrange.tenant_id` is an optional foreign key.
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

/// A real Tag row; the stored UUID string is what an ASN range's `tags` column
/// keeps.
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

/// A real Owner row; `ipam_asnrange.owner_id` is a foreign key to it.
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

/// Seed one `ipam_asnrange` row directly and return its identity, name and
/// stored numeric boundaries.
async fn seed_asn_range(
    pool: &sqlx::PgPool,
    prefix: &str,
    rir: Uuid,
    tenant: Option<Uuid>,
) -> TestResult<(Uuid, String, i64, i64)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    let (start, end) = asn_interval();
    sqlx::query(
        "INSERT INTO ipam_asnrange \
         (id, custom_field_data, name, slug, rir_id, \"start\", \"end\", tenant_id, \
          description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, $3, $4, $5, $6, '', '')",
    )
    .bind(id)
    .bind(&name)
    .bind(rir)
    .bind(start)
    .bind(end)
    .bind(tenant)
    .execute(pool)
    .await?;
    Ok((id, name, start, end))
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
        "UPDATE ipam_asnrange SET owner_id = $2, tags = ARRAY[$3]::text[], \
         custom_field_data = '{\"asn_range_note\":\"reserved\"}'::jsonb, \
         comments = 'owned elsewhere', external_id = 5200, piping_synced_at = $4 \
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

/// A public resource-scoped READ allow, a resource-scoped row deny, the class
/// scope, the page/search/empty-offset set and the detail: the page, its total,
/// search, the structural filters and the detail all describe the same visible
/// set. The owner label is the canonical `users_owner` name, so an identity row
/// sharing the owner UUID cannot leak its username or e-mail.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn asn_range_read_scope_filters_page_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_asnrange", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (visible_rir, _) = seed_rir(&pool, "pip368-asnr-rir").await?;
    let (other_rir, other_rir_name) = seed_rir(&pool, "pip368-asnr-rir-other").await?;
    let (tenant, _) = seed_tenant(&pool, "pip368-asnr-tenant").await?;
    let (owner, owner_name) = seed_owner(&pool, "pip368-asnr-owner").await?;
    let (identity_username, identity_email) =
        seed_colliding_identity(&pool, owner, "pip368-asnr-collision").await?;

    let (readable, readable_name, readable_start, readable_end) =
        seed_asn_range(&pool, "pip368-asnr-read", visible_rir, Some(tenant)).await?;
    seed_metadata(
        &pool,
        readable,
        owner,
        seed_tag(&pool, "pip368-asnr-tag").await?,
        chrono::Utc::now().trunc_subsecs(6),
    )
    .await?;
    let (second, second_name, _, _) =
        seed_asn_range(&pool, "pip368-asnr-second", visible_rir, None).await?;
    let (row_denied, denied_name, _, _) =
        seed_asn_range(&pool, "pip368-asnr-hidden", other_rir, None).await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-asnr-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 asn range read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            "pip368 asn range row deny",
            "deny",
            "READ",
            row_denied,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asnrange")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{ASN_RANGES}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored ASN range except the denied row is visible"
    );
    assert!(item_ids(&page).contains(&readable.to_string()));
    assert!(item_ids(&page).contains(&second.to_string()));
    assert_eq!(
        item(&page, second).expect("the second visible row is in the page")["name"],
        json!(second_name)
    );
    assert!(!item_ids(&page).contains(&row_denied.to_string()));

    let readable_item = item(&page, readable).expect("a readable ASN range must be in the page");
    assert_eq!(readable_item["name"], json!(readable_name));
    assert_eq!(readable_item["start"], json!(readable_start));
    assert_eq!(readable_item["end"], json!(readable_end));
    assert_eq!(
        readable_item["tenant_id"],
        json!(tenant.to_string()),
        "the structural tenant id stays visible"
    );
    assert_eq!(
        readable_item["owner_id"],
        json!(owner.to_string()),
        "the structural owner id stays visible"
    );
    assert_eq!(
        readable_item["owner_name"],
        json!(owner_name),
        "the owner label is the users_owner name"
    );
    assert_ne!(
        readable_item["owner_name"],
        json!(identity_username),
        "an identity row sharing the owner UUID is not the owner label"
    );
    assert!(
        !page.to_string().contains(&identity_username)
            && !page.to_string().contains(&identity_email),
        "the collection must not disclose the colliding identity's username or e-mail"
    );
    assert!(
        readable_item.get("custom_fields").is_none() && readable_item.get("tags").is_none(),
        "the ASN range response carries no custom-field and no tag projection"
    );

    // Search runs over the projected row aliases: a hidden row, a joined
    // identity value and a foreign-key display value are all unreachable.
    let searched_name = get_json(
        &harness.app,
        &cookie,
        &format!("{ASN_RANGES}?search={readable_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        item_ids(&searched_name),
        vec![readable.to_string()],
        "the stored name matches the visible row"
    );
    for absent in [other_rir_name.as_str(), identity_username.as_str()] {
        let searched = get_json(
            &harness.app,
            &cookie,
            &format!("{ASN_RANGES}?search={absent}&limit=100"),
        )
        .await?;
        assert_eq!(
            total(&searched),
            0,
            "search must not match a value outside the row projection: {absent}"
        );
    }
    let searched_denied = get_json(
        &harness.app,
        &cookie,
        &format!("{ASN_RANGES}?search={denied_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&searched_denied),
        0,
        "a hidden row must not match search"
    );

    // The structural filters still name the stored columns of the visible set.
    let by_owner = get_json(
        &harness.app,
        &cookie,
        &format!("{ASN_RANGES}?owner_id={owner}&limit=100"),
    )
    .await?;
    assert_eq!(total(&by_owner), 1, "the owner filter selects its row");
    assert_eq!(item_ids(&by_owner), vec![readable.to_string()]);
    let by_tenant = get_json(
        &harness.app,
        &cookie,
        &format!("{ASN_RANGES}?tenant_id={tenant}&limit=100"),
    )
    .await?;
    assert_eq!(total(&by_tenant), 1, "the tenant filter selects its row");

    // Stored numeric ordering, ascending and descending, compared against the
    // order the database itself reports for the same stored boundaries.
    let ascending = get_json(
        &harness.app,
        &cookie,
        &format!("{ASN_RANGES}?sort=start&order=asc&limit=100"),
    )
    .await?;
    let expected_ids: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM ipam_asnrange WHERE id <> $1 ORDER BY \"start\" ASC",
    )
    .bind(row_denied)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        item_ids(&ascending),
        expected_ids,
        "ascending start keeps the stored numeric order"
    );
    let descending = get_json(
        &harness.app,
        &cookie,
        &format!("{ASN_RANGES}?sort=start&order=desc&limit=100"),
    )
    .await?;
    let expected_descending: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM ipam_asnrange WHERE id <> $1 ORDER BY \"start\" DESC",
    )
    .bind(row_denied)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        item_ids(&descending),
        expected_descending,
        "descending start reverses the stored numeric order"
    );
    let sorted_name = get_json(
        &harness.app,
        &cookie,
        &format!("{ASN_RANGES}?sort=name&order=asc&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&sorted_name),
        expected_visible,
        "sorting keeps the total"
    );

    let empty_offset = get_json(
        &harness.app,
        &cookie,
        &format!("{ASN_RANGES}?limit=1&offset=100"),
    )
    .await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{ASN_RANGES}/{row_denied}")).await?,
        StatusCode::NOT_FOUND,
        "a hidden row reads as missing"
    );
    let detail = get_json(&harness.app, &cookie, &format!("{ASN_RANGES}/{readable}")).await?;
    assert_eq!(detail["id"], json!(readable.to_string()));
    assert_eq!(
        detail["owner_name"],
        json!(owner_name),
        "the detail renders the same canonical owner label as the list"
    );
    assert_eq!(
        detail["owner_id"],
        json!(owner.to_string()),
        "the detail keeps the structural owner id"
    );
    assert_eq!(detail["start"], json!(readable_start));
    assert_eq!(detail["end"], json!(readable_end));

    // Class scope: a typed READ allow for this object_type, with no coarse
    // Inventory read, admits every ASN range.
    let (class_user, class_username) = seed_restricted_user(&pool, "pip368-asnr-class").await?;
    typed_policy(
        &pool,
        class_user,
        "pip368 asn range class read",
        "allow",
        "READ",
        ASN_RANGE_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = get_json(
        &harness.app,
        &class_cookie,
        &format!("{ASN_RANGES}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );
    assert_eq!(
        item(&class_page, row_denied).expect("the class page holds every row")["owner_name"],
        Value::Null,
        "a row without an owner renders no label"
    );

    // Class mismatch: a typed READ allow for another class admits no row here.
    let (other_user, other_username) = seed_restricted_user(&pool, "pip368-asnr-other").await?;
    typed_policy(
        &pool,
        other_user,
        "pip368 asn range other class read",
        "allow",
        "READ",
        "dcim.site",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = get_json(
        &harness.app,
        &other_cookie,
        &format!("{ASN_RANGES}?limit=100"),
    )
    .await?;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no ASN range"
    );
    assert!(item_ids(&other_page).is_empty());

    // No applicable grant at all is refused, not rendered as an empty page.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-asnr-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    assert_eq!(
        get_status(&harness.app, &none_cookie, ASN_RANGES).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_status(
            &harness.app,
            &none_cookie,
            &format!("{ASN_RANGES}/{readable}")
        )
        .await?,
        StatusCode::FORBIDDEN
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create is decided on the candidate row and on the RIR and tenant it attaches:
/// a typed CREATE allowance is enough without a coarse collection Create
/// (labelled, not publicly authorable), the public coarse Create alone also
/// permits the write, and a missing Create grant, a typed deny, an unreadable
/// reference or a missing reference refuses it and persists nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn asn_range_create_is_decided_on_the_candidate_and_its_references() -> TestResult {
    let harness = isolated_app::harness("pip368_asnrange", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (rir, _) = seed_rir(&pool, "pip368-asnr-create-rir").await?;
    let (tenant, _) = seed_tenant(&pool, "pip368-asnr-create-tenant").await?;

    // The object decision and the two reference decisions are separate grants:
    // the typed CREATE allow authorizes the candidate, the row-scoped READ
    // allows authorize exactly the RIR and tenant it attaches.
    let (user, username) = seed_restricted_user(&pool, "pip368-asnr-create").await?;
    typed_policy(
        &pool,
        user,
        "pip368 asn range conditional create",
        "allow",
        "CREATE",
        ASN_RANGE_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            "pip368 asn range create rir read",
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
            "pip368 asn range create tenant read",
            "allow",
            "READ",
            tenant,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let (start, end) = asn_interval();
    let name = format!("pip368 asnr create {}", unique_suffix());
    let payload = json!({
        "name": name,
        "rir_id": rir,
        "start": start,
        "end": end,
        "tenant_id": tenant,
        "description": "conditional create",
        "comments": "conditional create comment"
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        ASN_RANGES,
        Some(payload.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");
    let created: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(created["name"], json!(name));
    assert_eq!(
        created["slug"],
        json!(name.to_lowercase().replace(' ', "-")),
        "an omitted slug is derived from the stored name"
    );
    assert_eq!(created["rir_id"], json!(rir.to_string()));
    assert_eq!(created["tenant_id"], json!(tenant.to_string()));
    assert_eq!(created["start"], json!(start));
    assert_eq!(created["end"], json!(end));
    assert_eq!(created["description"], json!("conditional create"));
    assert_eq!(created["comments"], json!("conditional create comment"));
    assert_eq!(
        created["owner_id"],
        Value::Null,
        "the route pins the owner to None"
    );
    assert_eq!(
        created["owner_name"],
        Value::Null,
        "an unowned row renders no owner label"
    );
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored: (String, String, i64, i64, Option<Uuid>, String, String) = sqlx::query_as(
        "SELECT name, slug, \"start\", \"end\", tenant_id, description, comments \
         FROM ipam_asnrange WHERE id = $1",
    )
    .bind(created_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored.0, name);
    assert_eq!(stored.1, created["slug"].as_str().ok_or("slug")?);
    assert_eq!(stored.2, start);
    assert_eq!(stored.3, end);
    assert_eq!(stored.4, Some(tenant));
    assert_eq!(stored.5, "conditional create");
    assert_eq!(stored.6, "conditional create comment");

    // The public resource-level Create grant is sufficient on its own, given a
    // readable RIR; an omitted tenant and omitted text stay absent.
    let (coarse_user, coarse_username) = seed_restricted_user(&pool, "pip368-asnr-coarse").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(coarse_user, "pip368 asn range coarse create", &["CREATE"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            coarse_user,
            "pip368 asn range coarse rir read",
            "allow",
            "READ",
            rir,
        ),
    )
    .await?;
    let coarse_cookie = login(&harness.app, &coarse_username).await?;
    let (coarse_start, coarse_end) = asn_interval();
    let coarse_name = format!("pip368 asnr coarse {}", unique_suffix());
    let coarse_payload = json!({
        "name": coarse_name,
        "rir_id": rir,
        "start": coarse_start,
        "end": coarse_end
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        ASN_RANGES,
        Some(coarse_payload.as_str()),
        Some(&coarse_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "public coarse create status");
    let coarse_body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(coarse_body["tenant_id"], Value::Null);
    assert_eq!(coarse_body["description"], json!(""));
    assert_eq!(coarse_body["comments"], json!(""));

    // The same public coarse Create with an object-scoped CREATE deny refuses.
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-asnr-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            "pip368 asn range coarse create deny",
            &["CREATE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 asn range create deny",
        "deny",
        "CREATE",
        ASN_RANGE_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let (denied_start, denied_end) = asn_interval();
    let denied_name = format!("pip368 asnr denied {}", unique_suffix());
    let denied_payload = json!({
        "name": denied_name,
        "rir_id": rir,
        "start": denied_start,
        "end": denied_end
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        ASN_RANGES,
        Some(denied_payload.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed create deny status");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asnrange WHERE name = $1")
        .bind(&denied_name)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused create persists nothing");

    // A Create grant with no READ on the supplied RIR is a reference denial.
    let (ref_user, ref_username) = seed_restricted_user(&pool, "pip368-asnr-ref").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(ref_user, "pip368 asn range reference create", &["CREATE"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            ref_user,
            "pip368 asn range refused rir read",
            "deny",
            "READ",
            rir,
        ),
    )
    .await?;
    let ref_cookie = login(&harness.app, &ref_username).await?;
    let (refused_start, refused_end) = asn_interval();
    let refused_name = format!("pip368 asnr refused {}", unique_suffix());
    let refused_payload = json!({
        "name": refused_name,
        "rir_id": rir,
        "start": refused_start,
        "end": refused_end
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        ASN_RANGES,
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
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asnrange WHERE name = $1")
        .bind(&refused_name)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused reference persists nothing");

    // A tenant the caller cannot read refuses the create the same way.
    let (tenant_user, tenant_username) =
        seed_restricted_user(&pool, "pip368-asnr-ref-tenant").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(tenant_user, "pip368 asn range tenant create", &["CREATE"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            tenant_user,
            "pip368 asn range rir read ok",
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
            "pip368 asn range tenant refused",
            "deny",
            "READ",
            tenant,
        ),
    )
    .await?;
    let tenant_cookie = login(&harness.app, &tenant_username).await?;
    let (tenant_start, tenant_end) = asn_interval();
    let refused_tenant_name = format!("pip368 asnr tenant refused {}", unique_suffix());
    let refused_tenant_payload = json!({
        "name": refused_tenant_name,
        "rir_id": rir,
        "start": tenant_start,
        "end": tenant_end,
        "tenant_id": tenant
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        ASN_RANGES,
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
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asnrange WHERE name = $1")
        .bind(&refused_tenant_name)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused tenant reference persists nothing");

    // A RIR that does not exist is a refused payload, not a database error and
    // not a silently stored NULL.
    let (missing_start, missing_end) = asn_interval();
    let missing_name = format!("pip368 asnr missing rir {}", unique_suffix());
    let missing_payload = json!({
        "name": missing_name,
        "rir_id": Uuid::now_v7(),
        "start": missing_start,
        "end": missing_end
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        ASN_RANGES,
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
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asnrange WHERE name = $1")
        .bind(&missing_name)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused payload persists nothing");

    // An empty name is refused before any write.
    let (blank_start, blank_end) = asn_interval();
    let blank_payload = json!({
        "name": "   ",
        "rir_id": rir,
        "start": blank_start,
        "end": blank_end
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        ASN_RANGES,
        Some(blank_payload.as_str()),
        Some(&coarse_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "blank name status");

    // A caller with no Create grant persists nothing.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-asnr-create-none").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(reader_user, "pip368 asn range create none read"),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (unprivileged_start, unprivileged_end) = asn_interval();
    let unprivileged_name = format!("pip368 asnr unprivileged {}", unique_suffix());
    let unprivileged_payload = json!({
        "name": unprivileged_name,
        "rir_id": rir,
        "start": unprivileged_start,
        "end": unprivileged_end
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        ASN_RANGES,
        Some(unprivileged_payload.as_str()),
        Some(&reader_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no-create status");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asnrange WHERE name = $1")
        .bind(&unprivileged_name)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "no-create persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are decided on the stored/candidate row: an object-scoped
/// UPDATE or DELETE deny leaves both scalar and reference state untouched, a
/// changed RIR or tenant needs its own READ and rolls the whole statement back
/// when refused, an unchanged reference needs no new READ, and a mutation-only
/// update (no standalone READ) returns the stored row with its real owner label,
/// tag, import metadata and stored custom fields intact.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn asn_range_update_and_delete_authority_keeps_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_asnrange", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (rir, _) = seed_rir(&pool, "pip368-asnr-mut-rir").await?;
    let (other_rir, _) = seed_rir(&pool, "pip368-asnr-mut-rir-b").await?;
    let (tenant, _) = seed_tenant(&pool, "pip368-asnr-mut-tenant").await?;
    let (hidden_tenant, _) = seed_tenant(&pool, "pip368-asnr-mut-tenant-b").await?;
    let (asn_range, original_name, original_start, original_end) =
        seed_asn_range(&pool, "pip368-asnr-mut", rir, Some(tenant)).await?;
    let (deletable, _, _, _) = seed_asn_range(&pool, "pip368-asnr-del", rir, None).await?;
    let tag = seed_tag(&pool, "pip368-asnr-tag").await?;
    let (owner, owner_name) = seed_owner(&pool, "pip368-asnr-owner").await?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    seed_metadata(&pool, asn_range, owner, tag, piping_synced_at).await?;

    // The denied caller holds a broad Inventory UPDATE/DELETE allow; every
    // refusal below is the object-scoped deny.
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-asnr-denied").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            "pip368 asnr denied broad",
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 asnr update deny",
        "deny",
        "UPDATE",
        ASN_RANGE_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            denied_user,
            "pip368 asnr delete deny",
            "deny",
            "DELETE",
            deletable,
        ),
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;

    let (denied_start, denied_end) = asn_interval();
    let update = json!({
        "start": denied_start,
        "end": denied_end,
        "description": "denied rewrite"
    })
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{ASN_RANGES}/{asn_range}"),
        Some(update.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let (stored_name, stored_start, stored_end, stored_rir, stored_tenant, stored_description): (
        String,
        i64,
        i64,
        Uuid,
        Option<Uuid>,
        String,
    ) = sqlx::query_as(
        "SELECT name, \"start\", \"end\", rir_id, tenant_id, description \
         FROM ipam_asnrange WHERE id = $1",
    )
    .bind(asn_range)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored_name, original_name,
        "a denied update must not change the name"
    );
    assert_eq!(
        stored_start, original_start,
        "a denied update must not change start"
    );
    assert_eq!(
        stored_end, original_end,
        "a denied update must not change end"
    );
    assert_eq!(stored_rir, rir, "a denied update must not change the RIR");
    assert_eq!(
        stored_tenant,
        Some(tenant),
        "a denied update must not drop the tenant"
    );
    assert_eq!(
        stored_description, "",
        "a denied update must not change the description"
    );

    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{ASN_RANGES}/{deletable}"),
        None,
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let still_there: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asnrange WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(still_there, 1, "a denied delete must keep the row");

    // Mutation-only authority: typed UPDATE and DELETE allows, no standalone
    // READ grant for the caller and no READ on the unchanged tenant.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-asnr-allowed").await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 asnr update allow",
        "allow",
        "UPDATE",
        ASN_RANGE_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 asnr delete allow",
        "allow",
        "DELETE",
        ASN_RANGE_TOKEN,
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let (renamed_start, renamed_end) = asn_interval();
    let renamed_name = format!("pip368 asnr renamed {}", unique_suffix());
    let allowed = json!({
        "name": renamed_name,
        "start": renamed_start,
        "end": renamed_end,
        "description": "kept description"
    })
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{ASN_RANGES}/{asn_range}"),
        Some(allowed.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["name"], json!(renamed_name));
    assert_eq!(body["start"], json!(renamed_start));
    assert_eq!(body["end"], json!(renamed_end));
    assert_eq!(body["description"], json!("kept description"));
    assert_eq!(
        body["tenant_id"],
        json!(tenant.to_string()),
        "an omitted tenant stays attached without a new Read"
    );
    assert_eq!(
        body["owner_id"],
        json!(owner.to_string()),
        "the stored response carries the preserved owner"
    );
    assert_eq!(
        body["owner_name"],
        json!(owner_name),
        "the stored response carries the canonical owner label"
    );

    let (stored_owner, custom_fields, external_id, stored_piping, comments, tags): (
        Option<Uuid>,
        Value,
        Option<i64>,
        Option<chrono::DateTime<chrono::Utc>>,
        String,
        Vec<String>,
    ) = sqlx::query_as(
        "SELECT owner_id, custom_field_data, external_id, piping_synced_at, comments, tags \
         FROM ipam_asnrange WHERE id = $1",
    )
    .bind(asn_range)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored_owner, Some(owner), "owner preserved");
    assert_eq!(external_id, Some(5200), "external metadata preserved");
    assert_eq!(
        stored_piping,
        Some(piping_synced_at),
        "piping watermark preserved"
    );
    assert_eq!(comments, "owned elsewhere", "comments preserved");
    assert_eq!(tags, vec![tag.to_string()], "tag UUID preserved");
    assert_eq!(
        custom_fields,
        json!({"asn_range_note": "reserved"}),
        "a payload without custom fields must not rewrite the stored column"
    );

    // An unchanged reference needs no new Read: the tenant is not readable by
    // this caller, yet a description-only update keeps it attached.
    let only_description = json!({"description": "second description"}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{ASN_RANGES}/{asn_range}"),
        Some(only_description.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "unchanged-reference update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["tenant_id"],
        json!(tenant.to_string()),
        "the unchanged tenant stays attached without a new Read"
    );
    assert_eq!(body["description"], json!("second description"));

    // A changed RIR the caller may not read is refused, and the whole statement
    // rolls back, keeping the scalar change it carried as well.
    let refused = json!({"rir_id": other_rir, "description": "rolled back"}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{ASN_RANGES}/{asn_range}"),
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
    let (stored_rir, stored_description, stored_tenant): (Uuid, String, Option<Uuid>) =
        sqlx::query_as("SELECT rir_id, description, tenant_id FROM ipam_asnrange WHERE id = $1")
            .bind(asn_range)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_rir, rir, "a refused change keeps the stored RIR");
    assert_eq!(
        stored_description, "second description",
        "a refused change keeps the stored scalar state"
    );
    assert_eq!(
        stored_tenant,
        Some(tenant),
        "a refused change keeps the stored tenant"
    );

    // The same change with READ on the new RIR succeeds.
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            allowed_user,
            "pip368 asnr changed rir read",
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
        &format!("{ASN_RANGES}/{asn_range}"),
        Some(changed.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "changed-RIR update status");
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["rir_id"], json!(other_rir.to_string()));

    // A changed tenant the caller may not read is refused the same way.
    let refused_tenant = json!({"tenant_id": hidden_tenant}).to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{ASN_RANGES}/{asn_range}"),
        Some(refused_tenant.as_str()),
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "changed-tenant reference denial status"
    );
    let stored_tenant: Option<Uuid> =
        sqlx::query_scalar("SELECT tenant_id FROM ipam_asnrange WHERE id = $1")
            .bind(asn_range)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_tenant,
        Some(tenant),
        "a refused tenant change keeps the stored tenant"
    );

    // Omitted fields retain their values; an explicit null clears the tenant
    // association and leaves the unrelated payload fields alone.
    let nulled = json!({"tenant_id": null}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{ASN_RANGES}/{asn_range}"),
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
        body["description"],
        json!("second description"),
        "an omitted description keeps the stored value"
    );
    let cleared: Option<Uuid> =
        sqlx::query_scalar("SELECT tenant_id FROM ipam_asnrange WHERE id = $1")
            .bind(asn_range)
            .fetch_one(&pool)
            .await?;
    assert_eq!(cleared, None, "the stored tenant is cleared");

    let omitted = json!({"comments": "third", "description": null}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "PUT",
        &format!("{ASN_RANGES}/{asn_range}"),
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
        body["description"],
        json!("second description"),
        "a null description is an omission, not a clear"
    );
    assert_eq!(
        body["comments"],
        json!("third"),
        "the supplied comment is applied"
    );

    // Mutation-only delete of a childless ASN range.
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{ASN_RANGES}/{deletable}"),
        None,
        Some(&allowed_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "allowed delete status");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asnrange WHERE id = $1")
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
async fn asn_range_bulk_create_preauthorizes_the_batch() -> TestResult {
    let harness = isolated_app::harness("pip368_asnrange", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (rir, _) = seed_rir(&pool, "pip368-asnr-bulk-rir").await?;
    let (tenant, _) = seed_tenant(&pool, "pip368-asnr-bulk-tenant").await?;
    let (existing, existing_name, _, _) =
        seed_asn_range(&pool, "pip368-asnr-bulk-existing", rir, None).await?;

    // Authorized batch: both candidates and both references are readable.
    let (allowed_user, allowed_username) = seed_restricted_user(&pool, "pip368-asnr-bulk").await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 asnr bulk create",
        "allow",
        "CREATE",
        ASN_RANGE_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            allowed_user,
            "pip368 asnr bulk rir read",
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
            "pip368 asnr bulk tenant read",
            "allow",
            "READ",
            tenant,
        ),
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let first_name = format!("pip368 asnr bulk a {}", unique_suffix());
    let second_name = format!("pip368 asnr bulk b {}", unique_suffix());
    let (first_start, first_end) = asn_interval();
    let (second_start, second_end) = asn_interval();
    let batch = json!({"items": [
        {
            "name": first_name,
            "rir_id": rir,
            "start": first_start,
            "end": first_end,
            "tenant_id": tenant
        },
        {
            "name": second_name,
            "rir_id": rir,
            "start": second_start,
            "end": second_end
        }
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{ASN_RANGES}/bulk"),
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
    assert_eq!(body["created"][0]["name"], json!(first_name));
    assert_eq!(body["created"][0]["start"], json!(first_start));
    assert_eq!(
        body["created"][0]["tenant_id"],
        json!(tenant.to_string()),
        "the created row carries the stored tenant"
    );
    assert_eq!(
        body["created"][0]["owner_id"],
        Value::Null,
        "the route pins the owner to None"
    );
    assert_eq!(
        body["created"][0]["owner_name"],
        Value::Null,
        "an unowned row renders no owner label"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_asnrange WHERE name = ANY($1::text[])")
            .bind(vec![first_name.clone(), second_name.clone()])
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 2, "both authorized rows are stored");

    // Object-scoped CREATE deny: the whole batch is refused before any insert.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-asnr-bulk-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(denied_user, "pip368 asnr bulk coarse", &["CREATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 asnr bulk create deny",
        "deny",
        "CREATE",
        ASN_RANGE_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused_a = format!("pip368 asnr bulk deny a {}", unique_suffix());
    let refused_b = format!("pip368 asnr bulk deny b {}", unique_suffix());
    let (refused_a_start, refused_a_end) = asn_interval();
    let (refused_b_start, refused_b_end) = asn_interval();
    let refused = json!({"items": [
        {
            "name": refused_a,
            "rir_id": rir,
            "start": refused_a_start,
            "end": refused_a_end
        },
        {
            "name": refused_b,
            "rir_id": rir,
            "start": refused_b_start,
            "end": refused_b_end
        }
    ]})
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{ASN_RANGES}/bulk"),
        Some(refused.as_str()),
        Some(&denied_cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "bulk auth deny status");
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_asnrange WHERE name = ANY($1::text[])")
            .bind(vec![refused_a, refused_b])
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        persisted, 0,
        "a denied bulk batch must insert nothing, not even its first item"
    );

    // An unreadable tenant in the second item rolls the first item back too:
    // reference decisions run before the first insert.
    let (ref_user, ref_username) = seed_restricted_user(&pool, "pip368-asnr-bulk-ref").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(ref_user, "pip368 asnr bulk reference", &["CREATE"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(ref_user, "pip368 asnr bulk rir ok", "allow", "READ", rir),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            ref_user,
            "pip368 asnr bulk tenant ok",
            "allow",
            "READ",
            tenant,
        ),
    )
    .await?;
    let (hidden_tenant, _) = seed_tenant(&pool, "pip368-asnr-bulk-hidden").await?;
    let ref_cookie = login(&harness.app, &ref_username).await?;
    let ref_a = format!("pip368 asnr bulk ref a {}", unique_suffix());
    let ref_b = format!("pip368 asnr bulk ref b {}", unique_suffix());
    let (ref_a_start, ref_a_end) = asn_interval();
    let (ref_b_start, ref_b_end) = asn_interval();
    let ref_batch = json!({"items": [
        {
            "name": ref_a,
            "rir_id": rir,
            "start": ref_a_start,
            "end": ref_a_end,
            "tenant_id": tenant
        },
        {
            "name": ref_b,
            "rir_id": rir,
            "start": ref_b_start,
            "end": ref_b_end,
            "tenant_id": hidden_tenant
        }
    ]})
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{ASN_RANGES}/bulk"),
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
        sqlx::query_scalar("SELECT count(*) FROM ipam_asnrange WHERE name = ANY($1::text[])")
            .bind(vec![ref_a, ref_b])
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        persisted, 0,
        "a reference refusal must insert nothing, not even an authorized item"
    );

    // An SQL conflict inside an authorized batch keeps the per-item contract: the
    // second item reuses a stored unique name, so it fails alone while its
    // sibling persists.
    let accepted_name = format!("pip368 asnr bulk accepted {}", unique_suffix());
    let (accepted_start, accepted_end) = asn_interval();
    let (conflict_start, conflict_end) = asn_interval();
    let mixed = json!({"items": [
        {
            "name": existing_name,
            "rir_id": rir,
            "start": conflict_start,
            "end": conflict_end
        },
        {
            "name": accepted_name,
            "rir_id": rir,
            "start": accepted_start,
            "end": accepted_end
        }
    ]})
    .to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{ASN_RANGES}/bulk"),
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
        body["created"][0]["name"],
        json!(accepted_name),
        "the created row is the one that satisfied every column bound"
    );
    let errors = body["errors"].as_array().cloned().unwrap_or_default();
    assert_eq!(errors.len(), 1, "the conflict keeps one per-item error");
    assert!(
        errors[0]
            .as_str()
            .is_some_and(|error| error.contains("Failed to insert asn_range")),
        "the per-item error names its own failure: {errors:?}"
    );
    let conflict_persisted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ipam_asnrange WHERE id <> $1 AND name = ANY($2::text[])",
    )
    .bind(existing)
    .bind(vec![existing_name.clone()])
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        conflict_persisted, 0,
        "the conflicting item stores no second row"
    );

    // An empty batch is a request error before the batch transaction starts.
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{ASN_RANGES}/bulk"),
        Some(&json!({"items": []}).to_string()),
        Some(&harness.cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "empty batch status");

    // A RIR that does not exist is a request-level validation failure, not a
    // per-item error and not a stored row.
    let unresolvable = format!("pip368 asnr bulk missing {}", unique_suffix());
    let (unresolvable_start, unresolvable_end) = asn_interval();
    let missing = json!({"items": [{
        "name": unresolvable,
        "rir_id": Uuid::now_v7(),
        "start": unresolvable_start,
        "end": unresolvable_end
    }]})
    .to_string();
    let (status, _) = common::request_with_auth(
        &harness.app,
        "POST",
        &format!("{ASN_RANGES}/bulk"),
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
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asnrange WHERE name = $1")
        .bind(&unresolvable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused batch persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The ASN range route has no inbound foreign key, so no child blocks its
/// deletion, and the original missing-id contract is kept: Delete authority is
/// decided on the requested identity first, so an authorized request for an
/// absent row answers 204 while an unauthorized one answers 403.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn asn_range_delete_keeps_the_missing_id_contract() -> TestResult {
    let harness = isolated_app::harness("pip368_asnrange", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (rir, _) = seed_rir(&pool, "pip368-asnr-del-rir").await?;
    let (asn_range, _, _, _) = seed_asn_range(&pool, "pip368-asnr-del", rir, None).await?;
    let missing = Uuid::now_v7();

    let (user, username) = seed_restricted_user(&pool, "pip368-asnr-del").await?;
    typed_policy(
        &pool,
        user,
        "pip368 asnr delete allow",
        "allow",
        "DELETE",
        ASN_RANGE_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{ASN_RANGES}/{missing}"),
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
        &format!("{ASN_RANGES}/{asn_range}"),
        None,
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete status");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asnrange WHERE id = $1")
        .bind(asn_range)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "the row is gone");

    // No Delete authority is refused before the row lookup, so a missing id
    // cannot be probed either.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-asnr-del-none").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(reader_user, "pip368 asnr delete none read"),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, _) = common::request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{ASN_RANGES}/{missing}"),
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
