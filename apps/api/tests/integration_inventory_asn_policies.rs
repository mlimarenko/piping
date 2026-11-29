//! PIP-368: ASN reads are filtered by the caller's typed Inventory row
//! predicate, the hydrated RIR and tenant names are gated by their own classes'
//! read scopes, and create/update/delete/bulk are decided on the stored
//! preimage, the effective candidate and every newly attached reference by the
//! canonical authorizer inside the write transaction — no coarse Inventory
//! preflight and no standalone READ on any mutation path.
//!
//! The route mount is `/api/v1/inventory/asns`. ASN scoping is derived coarse in
//! the current policy matrix (`ipam.asn` declares no attribute keys and has no
//! explicit policy row), so the typed fixtures below are seeded directly and
//! labelled: this shape is not publicly authorable and the matrix is unchanged.
//!
//! `ipam_asn.asn` is a stored `bigint` number whose only uniqueness rule is the
//! table's own `UNIQUE (asn)` constraint. No case below invents a range or
//! membership rule, and the bulk conflict case uses that real constraint.
//!
//! `ipam_asn` also carries `tags`, `custom_field_data`, `external_id` and
//! `piping_synced_at` outside the REST payload, so those columns belong to other
//! owners and must survive every payload write. `owner_id` references
//! `users_owner` (an admin-owned label model), and the payload cannot set it.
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

const ASNS: &str = "/api/v1/inventory/asns";
const ASN_TOKEN: &str = "ipam.asn";

/// A distinct stored ASN number. The table's `UNIQUE (asn)` constraint is the
/// only uniqueness rule this slice relies on.
fn unique_asn() -> i64 {
    let value = Uuid::now_v7().as_u128();
    1_000_000 + (value % 3_000_000_000) as i64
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

async fn bump_policy_cache() -> TestResult {
    let client = redis::Client::open(common::redis_url(Some(8))?)?;
    let mut connection = redis::aio::ConnectionManager::new(client).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut connection)
        .await?;
    Ok(())
}

/// A typed policy seeded directly. ASN scoping is derived coarse, so the public
/// writer rejects an `object_type`-discriminated policy for it; the fixture is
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

/// A real RIR row; `ipam_asn.rir_id` is a required foreign key to it.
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

/// A real Tenant row; `ipam_asn.tenant_id` is an optional foreign key.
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

/// A real Tag row; the stored UUID string is what an ASN's `tags` column keeps.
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

/// A real Owner row; `ipam_asn.owner_id` is a foreign key to it.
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

/// Seed one `ipam_asn` row directly and return its identity and stored number.
async fn seed_asn(pool: &sqlx::PgPool, rir: Uuid, tenant: Option<Uuid>) -> TestResult<(Uuid, i64)> {
    let id = Uuid::now_v7();
    let asn = unique_asn();
    sqlx::query(
        "INSERT INTO ipam_asn \
         (id, custom_field_data, asn, rir_id, tenant_id, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, $4, '', '')",
    )
    .bind(id)
    .bind(asn)
    .bind(rir)
    .bind(tenant)
    .execute(pool)
    .await?;
    Ok((id, asn))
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
        "UPDATE ipam_asn SET owner_id = $2, tags = ARRAY[$3]::text[], \
         custom_field_data = '{\"asn_note\":\"reserved\"}'::jsonb, \
         comments = 'owned elsewhere', external_id = 5310, piping_synced_at = $4 \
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
/// total, search, the structural filters, the stored numeric order, an empty
/// offset and the detail all describe the same visible set. The hydrated RIR and
/// tenant labels are decided by their own classes, so a scoped ASN grant renders
/// the structural ids and no label at all.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn asn_read_scope_filters_page_labels_search_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_asn", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (visible_rir, visible_rir_name) = seed_rir(&pool, "pip368-asn-rir").await?;
    let (other_rir, other_rir_name) = seed_rir(&pool, "pip368-asn-rir-other").await?;
    let (tenant, tenant_name) = seed_tenant(&pool, "pip368-asn-tenant").await?;

    let (readable, readable_asn) = seed_asn(&pool, visible_rir, Some(tenant)).await?;
    let (second, second_asn) = seed_asn(&pool, visible_rir, None).await?;
    let (row_denied, denied_asn) = seed_asn(&pool, other_rir, None).await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-asn-read").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(user, "pip368 asn read"),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(user, "pip368 asn row deny", "deny", "READ", row_denied),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asn")
        .fetch_one(&pool)
        .await?;
    let expected_visible = (db_total - 1) as u64;
    let page = get_json(&harness.app, &cookie, &format!("{ASNS}?limit=100")).await?;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored ASN except the denied row is visible"
    );
    assert!(item_ids(&page).contains(&readable.to_string()));
    assert!(item_ids(&page).contains(&second.to_string()));
    assert!(!item_ids(&page).contains(&row_denied.to_string()));

    let readable_item = item(&page, readable).expect("the readable row is in the page");
    assert_eq!(readable_item["asn"], json!(readable_asn));
    assert_eq!(
        readable_item["tenant_id"],
        json!(tenant.to_string()),
        "the structural tenant id stays visible"
    );
    assert_eq!(
        readable_item["rir_id"],
        json!(visible_rir.to_string()),
        "the structural RIR id stays visible"
    );
    assert_eq!(
        readable_item["rir_name"],
        json!(visible_rir_name),
        "an unrestricted caller reads the hydrated RIR label"
    );
    assert_eq!(
        readable_item["tenant_name"],
        json!(tenant_name),
        "an unrestricted caller reads the hydrated tenant label"
    );
    assert_eq!(readable_item["owner_id"], Value::Null);
    assert_eq!(
        readable_item["tags"],
        json!([]),
        "the ASN list keeps its tag array"
    );
    assert!(
        readable_item.get("custom_fields").is_none(),
        "the ASN response carries no custom-field projection"
    );
    let second_item = item(&page, second).expect("the second visible row is in the page");
    assert_eq!(second_item["asn"], json!(second_asn));
    assert_eq!(
        second_item["tenant_name"],
        Value::Null,
        "a row without a tenant renders no tenant label"
    );

    // Search runs over the projected row and label aliases.
    let searched_asn = get_json(
        &harness.app,
        &cookie,
        &format!("{ASNS}?search={readable_asn}&limit=100"),
    )
    .await?;
    assert!(
        item_ids(&searched_asn).contains(&readable.to_string()),
        "the stored number matches its visible row"
    );
    let searched_rir = get_json(
        &harness.app,
        &cookie,
        &format!("{ASNS}?search={visible_rir_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&searched_rir),
        2,
        "a readable RIR label matches its visible rows"
    );
    let searched_denied = get_json(
        &harness.app,
        &cookie,
        &format!("{ASNS}?search={other_rir_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&searched_denied),
        0,
        "a hidden row must not match search through its RIR label"
    );
    let searched_denied_number = get_json(
        &harness.app,
        &cookie,
        &format!("{ASNS}?search={denied_asn}&limit=100"),
    )
    .await?;
    assert!(
        !item_ids(&searched_denied_number).contains(&row_denied.to_string()),
        "a hidden row must not match search through its stored number"
    );

    // The structural filters still name the stored columns of the visible set.
    let by_rir = get_json(
        &harness.app,
        &cookie,
        &format!("{ASNS}?rir_id={visible_rir}&limit=100"),
    )
    .await?;
    assert_eq!(total(&by_rir), 2, "the RIR filter selects its two rows");
    let by_tenant = get_json(
        &harness.app,
        &cookie,
        &format!("{ASNS}?tenant_id={tenant}&limit=100"),
    )
    .await?;
    assert_eq!(total(&by_tenant), 1, "the tenant filter selects its row");
    assert_eq!(item_ids(&by_tenant), vec![readable.to_string()]);

    // Stored numeric ordering, ascending and descending, compared against the
    // order the database itself reports for the same stored numbers.
    let ascending = get_json(
        &harness.app,
        &cookie,
        &format!("{ASNS}?sort=asn&order=asc&limit=100"),
    )
    .await?;
    let expected_ids: Vec<String> =
        sqlx::query_scalar("SELECT id::text FROM ipam_asn WHERE id <> $1 ORDER BY asn ASC")
            .bind(row_denied)
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        item_ids(&ascending),
        expected_ids,
        "ascending order keeps the stored numeric ASN order"
    );
    let descending = get_json(
        &harness.app,
        &cookie,
        &format!("{ASNS}?sort=asn&order=desc&limit=100"),
    )
    .await?;
    let expected_descending: Vec<String> =
        sqlx::query_scalar("SELECT id::text FROM ipam_asn WHERE id <> $1 ORDER BY asn DESC")
            .bind(row_denied)
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        item_ids(&descending),
        expected_descending,
        "descending order reverses the stored numeric ASN order"
    );
    let sorted_rir = get_json(
        &harness.app,
        &cookie,
        &format!("{ASNS}?sort=rirName&order=asc&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&sorted_rir),
        expected_visible,
        "sorting by a label keeps the filtered total"
    );

    let empty_offset =
        get_json(&harness.app, &cookie, &format!("{ASNS}?limit=1&offset=100")).await?;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    assert_eq!(
        get_status(&harness.app, &cookie, &format!("{ASNS}/{row_denied}")).await?,
        StatusCode::NOT_FOUND,
        "a hidden row reads as missing"
    );
    let detail = get_json(&harness.app, &cookie, &format!("{ASNS}/{readable}")).await?;
    assert_eq!(detail["id"], json!(readable.to_string()));
    assert_eq!(detail["asn"], json!(readable_asn));
    assert_eq!(detail["rir_id"], json!(visible_rir.to_string()));
    assert_eq!(detail["tenant_id"], json!(tenant.to_string()));
    assert!(
        detail.get("custom_fields").is_none(),
        "the detail carries no custom-field projection"
    );

    // A single-resource READ allow admits exactly its row, with no label the
    // caller cannot read: the RIR and tenant classes are decided separately.
    let (scoped_user, scoped_username) = seed_restricted_user(&pool, "pip368-asn-scoped").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            scoped_user,
            "pip368 asn row read",
            "allow",
            "READ",
            readable,
        ),
    )
    .await?;
    let scoped_cookie = login(&harness.app, &scoped_username).await?;
    let scoped_page = get_json(&harness.app, &scoped_cookie, &format!("{ASNS}?limit=100")).await?;
    assert_eq!(
        item_ids(&scoped_page),
        vec![readable.to_string()],
        "a single-resource read grant admits only its row"
    );
    let scoped_item = item(&scoped_page, readable).expect("the allowed row is in the page");
    assert_eq!(
        scoped_item["rir_name"],
        Value::Null,
        "a RIR the caller cannot read renders no label"
    );
    assert_eq!(
        scoped_item["tenant_name"],
        Value::Null,
        "a tenant the caller cannot read renders no label"
    );
    assert_eq!(
        scoped_item["rir_id"],
        json!(visible_rir.to_string()),
        "the structural RIR id stays visible without its label"
    );
    let scoped_search = get_json(
        &harness.app,
        &scoped_cookie,
        &format!("{ASNS}?search={visible_rir_name}&limit=100"),
    )
    .await?;
    assert_eq!(
        total(&scoped_search),
        0,
        "a withheld label is not searchable"
    );

    // Class scope: a typed READ allow for this object_type, with no coarse
    // Inventory read, admits every ASN row and no unreadable label.
    let (class_user, class_username) = seed_restricted_user(&pool, "pip368-asn-class").await?;
    typed_policy(
        &pool,
        class_user,
        "pip368 asn class read",
        "allow",
        "READ",
        ASN_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = get_json(&harness.app, &class_cookie, &format!("{ASNS}?limit=100")).await?;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );
    assert_eq!(
        item(&class_page, row_denied).expect("the class page holds every row")["rir_name"],
        Value::Null,
        "the class grant does not carry an RIR read"
    );

    // Class mismatch: a typed READ allow for another class admits no row here.
    let (other_user, other_username) = seed_restricted_user(&pool, "pip368-asn-other").await?;
    typed_policy(
        &pool,
        other_user,
        "pip368 asn other class read",
        "allow",
        "READ",
        "dcim.site",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = get_json(&harness.app, &other_cookie, &format!("{ASNS}?limit=100")).await?;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no ASN"
    );
    assert!(item_ids(&other_page).is_empty());

    // No applicable grant at all is refused, not rendered as an empty page.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-asn-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    assert_eq!(
        get_status(&harness.app, &none_cookie, ASNS).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_status(&harness.app, &none_cookie, &format!("{ASNS}/{readable}")).await?,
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
async fn asn_create_is_decided_on_the_candidate_and_its_references() -> TestResult {
    let harness = isolated_app::harness("pip368_asn", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (rir, _) = seed_rir(&pool, "pip368-asn-create-rir").await?;
    let (tenant, _) = seed_tenant(&pool, "pip368-asn-create-tenant").await?;

    // The object decision and the two reference decisions are separate grants.
    let (user, username) = seed_restricted_user(&pool, "pip368-asn-create").await?;
    typed_policy(
        &pool,
        user,
        "pip368 asn conditional create",
        "allow",
        "CREATE",
        ASN_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(user, "pip368 asn create rir read", "allow", "READ", rir),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            "pip368 asn create tenant read",
            "allow",
            "READ",
            tenant,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let asn = unique_asn();
    let (status, created) = request(
        &harness.app,
        &cookie,
        "POST",
        ASNS,
        Some(json!({
            "asn": asn,
            "rir_id": rir,
            "tenant_id": tenant,
            "description": "conditional create",
            "comments": "conditional create comment"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "conditional create status");
    assert_eq!(created["asn"], json!(asn));
    assert_eq!(created["rir_id"], json!(rir.to_string()));
    assert_eq!(created["tenant_id"], json!(tenant.to_string()));
    assert_eq!(created["description"], json!("conditional create"));
    assert_eq!(created["comments"], json!("conditional create comment"));
    assert_eq!(
        created["owner_id"],
        Value::Null,
        "the route pins the owner to None"
    );
    assert_eq!(
        created["tags"],
        json!([]),
        "the created row starts untagged"
    );
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored: (
        i64,
        Uuid,
        Option<Uuid>,
        String,
        String,
        Option<Uuid>,
        Value,
        Option<i64>,
    ) = sqlx::query_as(
        "SELECT asn, rir_id, tenant_id, description, comments, owner_id, \
             custom_field_data, external_id FROM ipam_asn WHERE id = $1",
    )
    .bind(created_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored.0, asn);
    assert_eq!(stored.1, rir);
    assert_eq!(stored.2, Some(tenant));
    assert_eq!(stored.3, "conditional create");
    assert_eq!(stored.4, "conditional create comment");
    assert_eq!(stored.5, None, "the stored owner stays unset");
    assert_eq!(
        stored.6,
        json!({}),
        "the custom-field document keeps its default"
    );
    assert_eq!(stored.7, None, "no import identity is written");

    // The public resource-level Create grant is sufficient on its own, given a
    // readable RIR; an omitted tenant and omitted text stay absent.
    let (coarse_user, coarse_username) = seed_restricted_user(&pool, "pip368-asn-coarse").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(coarse_user, "pip368 asn coarse create", &["CREATE"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            coarse_user,
            "pip368 asn coarse rir read",
            "allow",
            "READ",
            rir,
        ),
    )
    .await?;
    let coarse_cookie = login(&harness.app, &coarse_username).await?;
    let coarse_asn = unique_asn();
    let (status, coarse_body) = request(
        &harness.app,
        &coarse_cookie,
        "POST",
        ASNS,
        Some(json!({"asn": coarse_asn, "rir_id": rir})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "public coarse create status");
    assert_eq!(coarse_body["tenant_id"], Value::Null);
    assert_eq!(coarse_body["description"], json!(""));
    assert_eq!(coarse_body["comments"], json!(""));

    // The same public coarse Create with an object-scoped CREATE deny refuses.
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-asn-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(denied_user, "pip368 asn coarse create deny", &["CREATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 asn create deny",
        "deny",
        "CREATE",
        ASN_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let denied_asn = unique_asn();
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        ASNS,
        Some(json!({"asn": denied_asn, "rir_id": rir})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed create deny status");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asn WHERE asn = $1")
        .bind(denied_asn)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused create persists nothing");

    // A Create grant with no READ on the supplied RIR is a reference denial.
    let (ref_user, ref_username) = seed_restricted_user(&pool, "pip368-asn-ref").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(ref_user, "pip368 asn reference create", &["CREATE"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(ref_user, "pip368 asn refused rir read", "deny", "READ", rir),
    )
    .await?;
    let ref_cookie = login(&harness.app, &ref_username).await?;
    let refused_asn = unique_asn();
    let (status, _) = request(
        &harness.app,
        &ref_cookie,
        "POST",
        ASNS,
        Some(json!({"asn": refused_asn, "rir_id": rir})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "unreadable RIR reference status"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asn WHERE asn = $1")
        .bind(refused_asn)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused reference persists nothing");

    // A tenant the caller cannot read refuses the create the same way.
    let (tenant_user, tenant_username) =
        seed_restricted_user(&pool, "pip368-asn-ref-tenant").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(tenant_user, "pip368 asn tenant create", &["CREATE"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(tenant_user, "pip368 asn rir read ok", "allow", "READ", rir),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            tenant_user,
            "pip368 asn tenant refused",
            "deny",
            "READ",
            tenant,
        ),
    )
    .await?;
    let tenant_cookie = login(&harness.app, &tenant_username).await?;
    let tenant_refused_asn = unique_asn();
    let (status, _) = request(
        &harness.app,
        &tenant_cookie,
        "POST",
        ASNS,
        Some(json!({"asn": tenant_refused_asn, "rir_id": rir, "tenant_id": tenant})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "unreadable tenant reference status"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asn WHERE asn = $1")
        .bind(tenant_refused_asn)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused tenant reference persists nothing");

    // A RIR that does not exist is a refused payload, not a database error and
    // not a silently stored NULL.
    let missing_asn = unique_asn();
    let (status, bytes) = request(
        &harness.app,
        &coarse_cookie,
        "POST",
        ASNS,
        Some(json!({"asn": missing_asn, "rir_id": Uuid::now_v7()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a missing RIR is a refused payload"
    );
    assert!(
        bytes.to_string().contains("rir_id does not exist"),
        "unexpected missing-RIR refusal: {bytes}"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asn WHERE asn = $1")
        .bind(missing_asn)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused payload persists nothing");

    // A caller with no Create grant persists nothing.
    let (reader_user, reader_username) =
        seed_restricted_user(&pool, "pip368-asn-create-none").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(reader_user, "pip368 asn create none read"),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let unprivileged_asn = unique_asn();
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        ASNS,
        Some(json!({"asn": unprivileged_asn, "rir_id": rir})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no-create status");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asn WHERE asn = $1")
        .bind(unprivileged_asn)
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
/// update (no standalone READ) returns the stored row with its real owner, tag,
/// import metadata and stored custom fields intact.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn asn_update_and_delete_authority_keeps_metadata() -> TestResult {
    let harness = isolated_app::harness("pip368_asn", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (rir, _) = seed_rir(&pool, "pip368-asn-mut-rir").await?;
    let (other_rir, _) = seed_rir(&pool, "pip368-asn-mut-rir-b").await?;
    let (tenant, _) = seed_tenant(&pool, "pip368-asn-mut-tenant").await?;
    let (hidden_tenant, _) = seed_tenant(&pool, "pip368-asn-mut-tenant-b").await?;
    let (asn, original_asn) = seed_asn(&pool, rir, Some(tenant)).await?;
    let (deletable, _) = seed_asn(&pool, rir, None).await?;
    let tag = seed_tag(&pool, "pip368-asn-tag").await?;
    let (owner, _) = seed_owner(&pool, "pip368-asn-owner").await?;
    let piping_synced_at = chrono::Utc::now().trunc_subsecs(6);
    seed_metadata(&pool, asn, owner, tag, piping_synced_at).await?;

    // The denied caller holds a broad Inventory UPDATE/DELETE allow; every
    // refusal below is the object-scoped deny.
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-asn-denied").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            denied_user,
            "pip368 asn denied broad",
            &["UPDATE", "DELETE"],
        ),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 asn update deny",
        "deny",
        "UPDATE",
        ASN_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            denied_user,
            "pip368 asn delete deny",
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
        &format!("{ASNS}/{asn}"),
        Some(json!({"asn": unique_asn(), "description": "denied rewrite"})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "typed update deny status");
    let stored: (i64, Uuid, Option<Uuid>, String, String) = sqlx::query_as(
        "SELECT asn, rir_id, tenant_id, description, comments FROM ipam_asn WHERE id = $1",
    )
    .bind(asn)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored.0, original_asn,
        "a denied update must not change asn"
    );
    assert_eq!(stored.1, rir, "a denied update must not change the RIR");
    assert_eq!(
        stored.2,
        Some(tenant),
        "a denied update must not drop the tenant"
    );
    assert_eq!(
        stored.3, "",
        "a denied update must not change the description"
    );
    assert_eq!(
        stored.4, "owned elsewhere",
        "a denied update must not change the comments"
    );

    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "DELETE",
        &format!("{ASNS}/{deletable}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete deny status");
    let still_there: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asn WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(still_there, 1, "a denied delete must keep the row");

    // Mutation-only authority: typed UPDATE and DELETE allows, no standalone
    // READ grant for the caller and no READ on the unchanged references.
    let (allowed_user, allowed_username) =
        seed_restricted_user(&pool, "pip368-asn-allowed").await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 asn update allow",
        "allow",
        "UPDATE",
        ASN_TOKEN,
    )
    .await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 asn delete allow",
        "allow",
        "DELETE",
        ASN_TOKEN,
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let renamed_asn = unique_asn();
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{ASNS}/{asn}"),
        Some(json!({"asn": renamed_asn, "description": "kept description"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update status");
    assert_eq!(body["asn"], json!(renamed_asn));
    assert_eq!(body["description"], json!("kept description"));
    assert_eq!(
        body["tenant_id"],
        json!(tenant.to_string()),
        "an omitted tenant stays attached without a new Read"
    );
    assert_eq!(
        body["rir_id"],
        json!(rir.to_string()),
        "an omitted RIR stays attached without a new Read"
    );
    assert_eq!(
        body["owner_id"],
        json!(owner.to_string()),
        "the stored response carries the preserved owner"
    );
    assert_eq!(
        body["tags"],
        json!([tag.to_string()]),
        "the stored response carries the preserved tag"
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
         FROM ipam_asn WHERE id = $1",
    )
    .bind(asn)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored_owner, Some(owner), "owner preserved");
    assert_eq!(external_id, Some(5310), "external metadata preserved");
    assert_eq!(
        stored_piping,
        Some(piping_synced_at),
        "piping watermark preserved"
    );
    assert_eq!(comments, "owned elsewhere", "comments preserved");
    assert_eq!(tags, vec![tag.to_string()], "tag UUID preserved");
    assert_eq!(
        custom_fields,
        json!({"asn_note": "reserved"}),
        "a payload without custom fields must not rewrite the stored column"
    );

    // An unchanged reference needs no new Read: the tenant is not readable by
    // this caller, yet a description-only update keeps it attached.
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{ASNS}/{asn}"),
        Some(json!({"description": "second description"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "unchanged-reference update status");
    assert_eq!(
        body["tenant_id"],
        json!(tenant.to_string()),
        "the unchanged tenant stays attached without a new Read"
    );
    assert_eq!(body["description"], json!("second description"));

    // A changed RIR the caller may not read is refused, and the whole statement
    // rolls back, keeping the scalar change it carried as well.
    let (status, _) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{ASNS}/{asn}"),
        Some(json!({"rir_id": other_rir, "description": "rolled back"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "changed-RIR reference denial status"
    );
    let (stored_rir, stored_description, stored_tenant): (Uuid, String, Option<Uuid>) =
        sqlx::query_as("SELECT rir_id, description, tenant_id FROM ipam_asn WHERE id = $1")
            .bind(asn)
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
            "pip368 asn changed rir read",
            "allow",
            "READ",
            other_rir,
        ),
    )
    .await?;
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{ASNS}/{asn}"),
        Some(json!({"rir_id": other_rir})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "changed-RIR update status");
    assert_eq!(body["rir_id"], json!(other_rir.to_string()));

    // A changed tenant the caller may not read is refused the same way.
    let (status, _) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{ASNS}/{asn}"),
        Some(json!({"tenant_id": hidden_tenant})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "changed-tenant reference denial status"
    );
    let stored_tenant: Option<Uuid> =
        sqlx::query_scalar("SELECT tenant_id FROM ipam_asn WHERE id = $1")
            .bind(asn)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_tenant,
        Some(tenant),
        "a refused tenant change keeps the stored tenant"
    );

    // Omitted fields retain their values; an explicit null clears the tenant
    // association and leaves the unrelated payload fields alone.
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{ASNS}/{asn}"),
        Some(json!({"tenant_id": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "explicit null update status");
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
    let cleared: Option<Uuid> = sqlx::query_scalar("SELECT tenant_id FROM ipam_asn WHERE id = $1")
        .bind(asn)
        .fetch_one(&pool)
        .await?;
    assert_eq!(cleared, None, "the stored tenant is cleared");

    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "PUT",
        &format!("{ASNS}/{asn}"),
        Some(json!({"comments": "third", "description": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "omitted field update status");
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

    // Mutation-only delete of a childless ASN.
    let (status, _) = request(
        &harness.app,
        &allowed_cookie,
        "DELETE",
        &format!("{ASNS}/{deletable}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "allowed delete status");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asn WHERE id = $1")
        .bind(deletable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "the deleted row is gone");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Bulk create keeps its actual contract: every candidate and every reference is
/// decided before the first insert (an authority refusal rolls the whole batch
/// back), while a row conflict stays a per-item error and its siblings persist.
/// The conflict case uses the table's real `UNIQUE (asn)` constraint.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn asn_bulk_create_preauthorizes_the_batch() -> TestResult {
    let harness = isolated_app::harness("pip368_asn", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (rir, _) = seed_rir(&pool, "pip368-asn-bulk-rir").await?;
    let (tenant, _) = seed_tenant(&pool, "pip368-asn-bulk-tenant").await?;
    let (_existing, existing_asn) = seed_asn(&pool, rir, None).await?;

    // Authorized batch: both candidates and both references are readable.
    let (allowed_user, allowed_username) = seed_restricted_user(&pool, "pip368-asn-bulk").await?;
    typed_policy(
        &pool,
        allowed_user,
        "pip368 asn bulk create",
        "allow",
        "CREATE",
        ASN_TOKEN,
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            allowed_user,
            "pip368 asn bulk rir read",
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
            "pip368 asn bulk tenant read",
            "allow",
            "READ",
            tenant,
        ),
    )
    .await?;
    let allowed_cookie = login(&harness.app, &allowed_username).await?;
    let first_asn = unique_asn();
    let second_asn = unique_asn();
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "POST",
        &format!("{ASNS}/bulk"),
        Some(json!({"items": [
            {"asn": first_asn, "rir_id": rir, "tenant_id": tenant},
            {"asn": second_asn, "rir_id": rir}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "authorized bulk status");
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(2),
        "both authorized rows are created"
    );
    assert!(body["errors"].as_array().is_some_and(Vec::is_empty));
    assert_eq!(body["created"][0]["asn"], json!(first_asn));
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
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_asn WHERE asn = ANY($1::bigint[])")
            .bind(vec![first_asn, second_asn])
            .fetch_one(&pool)
            .await?;
    assert_eq!(persisted, 2, "both authorized rows are stored");

    // Object-scoped CREATE deny: the whole batch is refused before any insert.
    let (denied_user, denied_username) =
        seed_restricted_user(&pool, "pip368-asn-bulk-deny").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(denied_user, "pip368 asn bulk coarse", &["CREATE"]),
    )
    .await?;
    typed_policy(
        &pool,
        denied_user,
        "pip368 asn bulk create deny",
        "deny",
        "CREATE",
        ASN_TOKEN,
    )
    .await?;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let refused_a = unique_asn();
    let refused_b = unique_asn();
    let (status, _) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        &format!("{ASNS}/bulk"),
        Some(json!({"items": [
            {"asn": refused_a, "rir_id": rir},
            {"asn": refused_b, "rir_id": rir}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "bulk auth deny status");
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_asn WHERE asn = ANY($1::bigint[])")
            .bind(vec![refused_a, refused_b])
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        persisted, 0,
        "a denied bulk batch must insert nothing, not even its first item"
    );

    // An unreadable tenant in the second item rolls the first item back too:
    // reference decisions run before the first insert.
    let (ref_user, ref_username) = seed_restricted_user(&pool, "pip368-asn-bulk-ref").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(ref_user, "pip368 asn bulk reference", &["CREATE"]),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(ref_user, "pip368 asn bulk rir ok", "allow", "READ", rir),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            ref_user,
            "pip368 asn bulk tenant ok",
            "allow",
            "READ",
            tenant,
        ),
    )
    .await?;
    let (hidden_tenant, _) = seed_tenant(&pool, "pip368-asn-bulk-hidden").await?;
    let ref_cookie = login(&harness.app, &ref_username).await?;
    let ref_a = unique_asn();
    let ref_b = unique_asn();
    let (status, _) = request(
        &harness.app,
        &ref_cookie,
        "POST",
        &format!("{ASNS}/bulk"),
        Some(json!({"items": [
            {"asn": ref_a, "rir_id": rir, "tenant_id": tenant},
            {"asn": ref_b, "rir_id": rir, "tenant_id": hidden_tenant}
        ]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "unreadable reference in a batch status"
    );
    let persisted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_asn WHERE asn = ANY($1::bigint[])")
            .bind(vec![ref_a, ref_b])
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        persisted, 0,
        "a reference refusal must insert nothing, not even an authorized item"
    );

    // A real per-item conflict: the first item reuses a stored ASN number, which
    // the table's own unique constraint refuses, while its sibling persists.
    let accepted_asn = unique_asn();
    let (status, body) = request(
        &harness.app,
        &allowed_cookie,
        "POST",
        &format!("{ASNS}/bulk"),
        Some(json!({"items": [
            {"asn": existing_asn, "rir_id": rir},
            {"asn": accepted_asn, "rir_id": rir}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "conflicting batch status");
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(1),
        "the non-conflicting row is created"
    );
    assert_eq!(
        body["created"][0]["asn"],
        json!(accepted_asn),
        "the created row is the one that satisfied the unique constraint"
    );
    let errors = body["errors"].as_array().cloned().unwrap_or_default();
    assert_eq!(errors.len(), 1, "the conflict keeps one per-item error");
    assert!(
        errors[0]
            .as_str()
            .is_some_and(|error| error.contains("Failed to insert asn")),
        "the per-item error names its own failure: {errors:?}"
    );
    let duplicated: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asn WHERE asn = $1")
        .bind(existing_asn)
        .fetch_one(&pool)
        .await?;
    assert_eq!(duplicated, 1, "the conflicting item stores no second row");

    // An empty batch is a request error before the batch transaction starts.
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{ASNS}/bulk"),
        Some(json!({"items": []})),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "empty batch status");

    // A RIR that does not exist is a request-level validation failure, not a
    // per-item error and not a stored row.
    let unresolvable = unique_asn();
    let (status, _) = request(
        &harness.app,
        &allowed_cookie,
        "POST",
        &format!("{ASNS}/bulk"),
        Some(json!({"items": [{"asn": unresolvable, "rir_id": Uuid::now_v7()}]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a missing batch RIR is a request error"
    );
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asn WHERE asn = $1")
        .bind(unresolvable)
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, 0, "a refused batch persists nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The provider and site membership junctions reference `ipam_asn` with a
/// blocking foreign key, so a real membership row keeps the ASN, the provider
/// and the site rows intact and the refusal projects no junction identity. The
/// original missing-id contract is kept: Delete authority is decided on the
/// requested identity, so an authorized absent id answers 204 and an
/// unauthorized one answers 403.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn asn_delete_is_blocked_by_provider_and_site_memberships() -> TestResult {
    let harness = isolated_app::harness("pip368_asn", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (rir, _) = seed_rir(&pool, "pip368-asn-del-rir").await?;
    let (referenced, _) = seed_asn(&pool, rir, None).await?;

    let provider = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_provider (id, custom_field_data, name, slug, comments, description) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '')",
    )
    .bind(provider)
    .bind(format!("pip368-asn-provider-{}", unique_suffix()))
    .execute(&pool)
    .await?;
    let provider_junction = Uuid::now_v7();
    sqlx::query("INSERT INTO circuits_provider_asns (id, provider_id, asn_id) VALUES ($1, $2, $3)")
        .bind(provider_junction)
        .bind(provider)
        .bind(referenced)
        .execute(&pool)
        .await?;

    let site = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_site \
         (id, custom_field_data, name, slug, status, facility, description, physical_address, \
          shipping_address, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, 'active', '', '', '', '', '')",
    )
    .bind(site)
    .bind(format!("pip368-asn-site-{}", unique_suffix()))
    .execute(&pool)
    .await?;
    let site_junction = Uuid::now_v7();
    sqlx::query("INSERT INTO dcim_site_asns (id, site_id, asn_id) VALUES ($1, $2, $3)")
        .bind(site_junction)
        .bind(site)
        .bind(referenced)
        .execute(&pool)
        .await?;

    // A caller with the canonical typed DELETE allow: the junction block is the
    // guard's decision, not an authority refusal.
    let (user, username) = seed_restricted_user(&pool, "pip368-asn-del").await?;
    typed_policy(
        &pool,
        user,
        "pip368 asn delete allow",
        "allow",
        "DELETE",
        ASN_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let (status, body) = request(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{ASNS}/{referenced}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "a referenced ASN is blocked");
    assert_eq!(
        body["code"],
        json!("CONFLICT"),
        "the unregistered junction stays a private blocker"
    );
    assert!(
        body.get("blockers").is_none() && body["details"].is_null(),
        "the private refusal carries no blocker projection: {body}"
    );
    let rendered = body.to_string();
    assert!(
        !rendered.contains(&provider_junction.to_string())
            && !rendered.contains(&site_junction.to_string()),
        "the refusal must not expose a junction identity: {rendered}"
    );

    // The database anchor: the ASN, both junction rows and their owner rows
    // survive the blocked delete. Those memberships are valid stored state and
    // nothing in this slice clears them.
    let asn_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asn WHERE id = $1")
        .bind(referenced)
        .fetch_one(&pool)
        .await?;
    assert_eq!(asn_rows, 1, "a blocked delete removes no ASN");
    let memberships: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM circuits_provider_asns WHERE asn_id = $1), \
                (SELECT count(*) FROM dcim_site_asns WHERE asn_id = $1), \
                (SELECT count(*) FROM circuits_provider WHERE id = $2), \
                (SELECT count(*) FROM dcim_site WHERE id = $3)",
    )
    .bind(referenced)
    .bind(provider)
    .bind(site)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        memberships,
        (1, 1, 1, 1),
        "a blocked delete keeps the provider and site memberships"
    );

    // An ASN with no membership row keeps its plain 204 and is removed.
    let (unused, _) = seed_asn(&pool, rir, None).await?;
    let (status, _) = request(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{ASNS}/{unused}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_asn WHERE id = $1")
        .bind(unused)
        .fetch_one(&pool)
        .await?;
    assert_eq!(rows, 0, "an unreferenced ASN is removed");

    // Delete authority is decided on the requested identity: a caller without a
    // Delete grant is refused even for an id that does not exist, while an
    // authorized caller keeps the existing zero-row 204.
    let missing = Uuid::now_v7();
    let (reader_user, reader_username) = seed_restricted_user(&pool, "pip368-asn-del-none").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        read_allow(reader_user, "pip368 asn delete none read"),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "DELETE",
        &format!("{ASNS}/{missing}"),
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
        &cookie,
        "DELETE",
        &format!("{ASNS}/{missing}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized missing id");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
