//! PIP-368: contact groups (`tenancy.contactgroup`) and contact roles
//! (`tenancy.contactrole`) are read through the caller's typed Inventory row
//! predicate and written through the transaction-bound mutation port.
//!
//! Both classes are registered coarse public types: the closed projection is the
//! `object_type` discriminator plus the row identity, so no typed facet is
//! invented. Neither response has a label field — `parent_id` is the stored
//! structural self-reference — so no value is rendered under a second scope.
//!
//! Writers take the canonical `MutationAccess` decision on the writer's own
//! connection: candidate Create, locked Update/Delete, the parent `Read` only for
//! a self-reference the payload actually attaches, and a post-replay stored echo.
//! Bulk create keeps one batch transaction, one graph lock and one SAVEPOINT per
//! item, so a refused or failed item rolls back alone.
//!
//! `description` is NOT NULL and is stored as an empty string when the payload
//! omits it, so a create reply reports `""` — the same value the following detail
//! read returns. A contact-role create that used to answer `null` now reports the
//! stored `""`, the intended consistency correction.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const GROUPS: &str = "/api/v1/inventory/contact-groups";
const ROLES: &str = "/api/v1/inventory/contact-roles";
const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// The exact single-object payloads: the stored row columns.
const GROUP_KEYS: [&str; 5] = ["description", "id", "name", "parent_id", "slug"];
const ROLE_KEYS: [&str; 4] = ["description", "id", "name", "slug"];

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

/// One Inventory allow for the given mutation actions on the given objects, or on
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

/// A real `tenancy_contactgroup` row, with the schema's required mptt values.
async fn seed_group(
    pool: &PgPool,
    name: &str,
    slug: &str,
    parent_id: Option<Uuid>,
    description: &str,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_contactgroup \
         (id, custom_field_data, name, slug, description, lft, rght, tree_id, level, \
          parent_id, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, $4, 0, 0, 0, 0, $5, '')",
    )
    .bind(id)
    .bind(name)
    .bind(slug)
    .bind(description)
    .bind(parent_id)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real `tenancy_contactrole` row.
async fn seed_role(pool: &PgPool, name: &str, slug: &str, description: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_contactrole \
         (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, $4, '')",
    )
    .bind(id)
    .bind(name)
    .bind(slug)
    .bind(description)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn group_count_named(pool: &PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM tenancy_contactgroup WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

async fn role_count_named(pool: &PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM tenancy_contactrole WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

async fn stored_group_row(pool: &PgPool, id: Uuid) -> TestResult<(String, Option<Uuid>, String)> {
    Ok(sqlx::query_as(
        "SELECT name, parent_id, description FROM tenancy_contactgroup WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?)
}

async fn stored_role_description(pool: &PgPool, id: Uuid) -> TestResult<String> {
    Ok(
        sqlx::query_scalar("SELECT description FROM tenancy_contactrole WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn contact_group_and_role_read_scope_pages_totals_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_cgr_read", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let parent = seed_group(
        &pool,
        &format!("p368cgr-{suffix}-parent"),
        &format!("p368cgr-{suffix}-parent"),
        None,
        "",
    )
    .await?;
    let group_a = seed_group(
        &pool,
        &format!("p368cgr-{suffix}-a"),
        &format!("p368cgr-{suffix}-a"),
        Some(parent),
        "stored-description-a",
    )
    .await?;
    let group_b = seed_group(
        &pool,
        &format!("p368cgr-{suffix}-b"),
        &format!("slug-needle-{suffix}"),
        None,
        "",
    )
    .await?;
    // A stored row the caller may not read, under the same readable parent.
    let group_hidden = seed_group(
        &pool,
        &format!("p368cgr-{suffix}-hidden"),
        &format!("p368cgr-{suffix}-hidden"),
        Some(parent),
        "",
    )
    .await?;

    let role_a = seed_role(
        &pool,
        &format!("p368crl-{suffix}-a"),
        &format!("p368crl-{suffix}-a"),
        "stored-role-description",
    )
    .await?;
    let role_b = seed_role(
        &pool,
        &format!("p368crl-{suffix}-b"),
        &format!("role-slug-needle-{suffix}"),
        "",
    )
    .await?;
    let role_hidden = seed_role(
        &pool,
        &format!("p368crl-{suffix}-hidden"),
        &format!("p368crl-{suffix}-hidden"),
        "",
    )
    .await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-cgr").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 cgr group rows {reader}"),
            &[group_a, group_b],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 cgr role rows {reader}"),
            &[role_a, role_b],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    // Scoped page and total.
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&page), 2, "only the granted rows count: {page}");
    let mut ids = item_ids(&page);
    ids.sort();
    let mut expected = vec![group_a.to_string(), group_b.to_string()];
    expected.sort();
    assert_eq!(ids, expected);
    assert!(
        !item_ids(&page)
            .iter()
            .any(|id| *id == group_hidden.to_string()),
        "a group outside the predicate is absent"
    );

    // Search covers the visible name/slug/description columns; a hidden row is not
    // a searchable row.
    let (status, searched_name) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}?limit=100&search=p368cgr-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&searched_name),
        2,
        "a hidden row is not searchable: {searched_name}"
    );
    let (status, searched_slug) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}?limit=100&search=slug-needle-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&searched_slug), 1);
    assert_eq!(item_ids(&searched_slug), vec![group_b.to_string()]);
    let (status, searched_description) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}?limit=100&search=stored-description-a"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&searched_description), vec![group_a.to_string()]);

    // The structural parent filter matches the stored self-reference without
    // granting a read of the parent itself.
    let (status, filtered_parent) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}?limit=100&parent_id={parent}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&filtered_parent),
        1,
        "the hidden child does not inflate the total"
    );
    assert_eq!(item_ids(&filtered_parent), vec![group_a.to_string()]);

    // Ordering and paging, including the empty-page total fallback.
    let (status, first_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}?limit=1&offset=0&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&first_page), vec![group_a.to_string()]);
    let (status, second_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}?limit=1&offset=1&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&second_page), vec![group_b.to_string()]);
    let (status, offset_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}?limit=2&offset=2&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(offset_page["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        total(&offset_page),
        2,
        "the empty-offset fallback keeps the scoped total: {offset_page}"
    );

    // Detail: exact payload shape and stored values.
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}/{group_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response_keys(&detail),
        GROUP_KEYS.map(str::to_string).to_vec()
    );
    assert_eq!(detail["parent_id"], json!(parent.to_string()));
    assert_eq!(detail["description"], json!("stored-description-a"));
    let (status, _hidden_detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{GROUPS}/{group_hidden}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Roles: the same scoped page, search, paging and detail contract.
    let (status, role_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ROLES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&role_page),
        2,
        "only the granted roles count: {role_page}"
    );
    let mut role_ids = item_ids(&role_page);
    role_ids.sort();
    let mut expected = vec![role_a.to_string(), role_b.to_string()];
    expected.sort();
    assert_eq!(role_ids, expected);
    let (status, searched_roles) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ROLES}?limit=100&search=p368crl-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&searched_roles),
        2,
        "a hidden role is not searchable: {searched_roles}"
    );
    let (status, searched_role_slug) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ROLES}?limit=100&search=role-slug-needle-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&searched_role_slug), vec![role_b.to_string()]);
    let (status, role_offset_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ROLES}?limit=2&offset=2&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(role_offset_page["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        total(&role_offset_page),
        2,
        "the role empty-offset fallback keeps the scoped total: {role_offset_page}"
    );
    let (status, role_detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ROLES}/{role_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response_keys(&role_detail),
        ROLE_KEYS.map(str::to_string).to_vec()
    );
    assert_eq!(role_detail["description"], json!("stored-role-description"));
    let (status, _hidden_role) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{ROLES}/{role_hidden}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // No applicable read grant is a refusal; a granted-but-empty scope is an
    // empty page, not a 403.
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-cgr-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    for path in [format!("{GROUPS}?limit=10"), format!("{ROLES}?limit=10")] {
        let (status, _) = request(&harness.app, &outsider_cookie, "GET", &path, None).await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "no Inventory read grant: {path}"
        );
    }
    for path in [format!("{GROUPS}/{group_a}"), format!("{ROLES}/{role_a}")] {
        let (status, _) = request(&harness.app, &outsider_cookie, "GET", &path, None).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-cgr-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 cgr empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    for path in [format!("{GROUPS}?limit=10"), format!("{ROLES}?limit=10")] {
        let (status, page) = request(&harness.app, &empty_cookie, "GET", &path, None).await?;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(total(&page), 0, "{path}");
        assert_eq!(item_ids(&page), Vec::<String>::new(), "{path}");
    }
    for path in [format!("{GROUPS}/{group_a}"), format!("{ROLES}/{role_a}")] {
        let (status, _) = request(&harness.app, &empty_cookie, "GET", &path, None).await?;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }

    // A personal token narrows the rows to its own read ceiling.
    let (status, token_body) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 cgr token {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{group_a}")},
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{role_a}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "token created");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    for (list_path, detail_kept, detail_hidden) in [
        (
            format!("{GROUPS}?limit=100"),
            format!("{GROUPS}/{group_a}"),
            format!("{GROUPS}/{group_b}"),
        ),
        (
            format!("{ROLES}?limit=100"),
            format!("{ROLES}/{role_a}"),
            format!("{ROLES}/{role_b}"),
        ),
    ] {
        let (status, bytes) = common::request_with_auth(
            &harness.app,
            "GET",
            &list_path,
            None,
            None,
            Some(bearer.as_str()),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{list_path}");
        let scoped: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(
            total(&scoped),
            1,
            "the token ceiling selects one row: {scoped}"
        );
        let kept = detail_kept
            .rsplit('/')
            .next()
            .ok_or("kept detail id")?
            .to_string();
        assert_eq!(item_ids(&scoped), vec![kept]);
        let (status, _) = common::request_with_auth(
            &harness.app,
            "GET",
            &detail_hidden,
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
    }

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn contact_group_and_role_writer_authority_references_echo_and_bulk() -> TestResult {
    let harness = isolated_app::harness("pip368_cgr_w", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let parent_stored = seed_group(
        &pool,
        &format!("p368cgw-{suffix}-pstored"),
        &format!("p368cgw-{suffix}-pstored"),
        None,
        "",
    )
    .await?;
    let parent_new = seed_group(
        &pool,
        &format!("p368cgw-{suffix}-pnew"),
        &format!("p368cgw-{suffix}-pnew"),
        None,
        "",
    )
    .await?;
    let parent_unreadable = seed_group(
        &pool,
        &format!("p368cgw-{suffix}-punread"),
        &format!("p368cgw-{suffix}-punread"),
        None,
        "",
    )
    .await?;
    let same_name = format!("p368cgw-{suffix}-same");
    let group_same =
        seed_group(&pool, &same_name, &same_name, Some(parent_stored), "stored").await?;
    let group_del = seed_group(
        &pool,
        &format!("p368cgw-{suffix}-gdel"),
        &format!("p368cgw-{suffix}-gdel"),
        None,
        "",
    )
    .await?;

    let role_update = seed_role(
        &pool,
        &format!("p368crw-{suffix}-rupd"),
        &format!("p368crw-{suffix}-rupd"),
        "stored",
    )
    .await?;
    let role_del = seed_role(
        &pool,
        &format!("p368crw-{suffix}-rdel"),
        &format!("p368crw-{suffix}-rdel"),
        "",
    )
    .await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-cgw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 cgw create {writer}"),
            &["CREATE"],
            &[],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 cgw update {writer}"),
            &["UPDATE"],
            &[group_same, role_update],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 cgw delete {writer}"),
            &["DELETE"],
            &[group_del, role_del],
        ),
    )
    .await?;
    // Only the parent a create or an update may newly attach is readable; the
    // stored parent of `group_same` and the unreadable parent are not.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(writer, &format!("pip368 cgw refs {writer}"), &[parent_new]),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    // A create that would attach an unreadable parent is refused and stores no
    // row.
    let hidden_name = format!("p368cgw-{suffix}-hidden-create");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        GROUPS,
        Some(json!({
            "name": hidden_name,
            "slug": hidden_name,
            "parent_id": parent_unreadable.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable parent refuses the create"
    );
    assert_eq!(group_count_named(&pool, &hidden_name).await?, 0);

    // Authorized create without a parent: the stored echo reports the NOT NULL
    // empty description, and the following detail read returns exactly it.
    let created_name = format!("p368cgw-{suffix}-new");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        GROUPS,
        Some(json!({"name": created_name, "slug": created_name})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert!(
        created["parent_id"].is_null(),
        "no parent is attached: {created}"
    );
    assert_eq!(
        created["description"],
        json!(""),
        "the stored echo reports the persisted empty description: {created}"
    );
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let (stored_name, stored_parent, stored_description) =
        stored_group_row(&pool, created_id).await?;
    assert_eq!(stored_name, created_name);
    assert_eq!(stored_parent, None);
    assert_eq!(stored_description, "");
    let (status, fetched) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{GROUPS}/{created_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        fetched, created,
        "the create reply equals the following detail read"
    );

    // A create that attaches a readable parent succeeds.
    let grouped_name = format!("p368cgw-{suffix}-grouped");
    let (status, grouped) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        GROUPS,
        Some(json!({
            "name": grouped_name,
            "slug": grouped_name,
            "parent_id": parent_new.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "grouped create: {grouped}");
    assert_eq!(grouped["parent_id"], json!(parent_new.to_string()));
    let grouped_id = Uuid::parse_str(grouped["id"].as_str().ok_or("grouped id")?)?;
    assert_eq!(
        stored_group_row(&pool, grouped_id).await?.1,
        Some(parent_new)
    );

    // Re-sending the stored parent is an unchanged reference: it needs no parent
    // read and the mutation-only update succeeds.
    let (status, same_parent_echo) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{GROUPS}/{group_same}"),
        Some(json!({
            "parent_id": parent_stored.to_string(),
            "description": "same-parent-update",
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a same-parent update needs no parent read: {same_parent_echo}"
    );
    assert_eq!(
        same_parent_echo["parent_id"],
        json!(parent_stored.to_string())
    );
    assert_eq!(same_parent_echo["description"], json!("same-parent-update"));
    assert_eq!(
        stored_group_row(&pool, group_same).await?.1,
        Some(parent_stored)
    );

    // A new unreadable parent is refused and the stored row stays unchanged.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{GROUPS}/{group_same}"),
        Some(json!({
            "name": format!("p368cgw-{suffix}-must-not-apply"),
            "parent_id": parent_unreadable.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a newly attached unreadable parent is refused"
    );
    let (name_after, parent_after, description_after) = stored_group_row(&pool, group_same).await?;
    assert_eq!(name_after, same_name, "the refused update changed no name");
    assert_eq!(parent_after, Some(parent_stored));
    assert_eq!(description_after, "same-parent-update");

    // A newly attached readable parent is accepted.
    let renamed = format!("p368cgw-{suffix}-renamed");
    let (status, moved) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{GROUPS}/{group_same}"),
        Some(json!({
            "name": renamed,
            "parent_id": parent_new.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the move is accepted: {moved}");
    assert_eq!(moved["parent_id"], json!(parent_new.to_string()));
    assert_eq!(moved["name"], json!(renamed.as_str()));
    assert_eq!(
        stored_group_row(&pool, group_same).await?.1,
        Some(parent_new)
    );

    // An omitted parent keeps the stored self-reference.
    let (status, kept) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{GROUPS}/{group_same}"),
        Some(json!({"description": "kept-description"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "omission keeps the parent: {kept}");
    assert_eq!(kept["parent_id"], json!(parent_new.to_string()));
    assert_eq!(kept["description"], json!("kept-description"));
    assert_eq!(
        stored_group_row(&pool, group_same).await?.1,
        Some(parent_new)
    );

    // Delete is its own decision; a missing row keeps the idempotent 204 contract.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{GROUPS}/{group_del}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    assert_eq!(
        group_count_named(&pool, &format!("p368cgw-{suffix}-gdel")).await?,
        0
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{GROUPS}/{group_del}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "a missing row stays idempotent"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{GROUPS}/{group_same}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");

    // Group bulk keeps the batch/savepoint contract: one refused item and one
    // real constraint failure roll back alone while the allowed items commit.
    let bulk_ok_1 = format!("p368bulkcg-{suffix}-1");
    let bulk_denied = format!("p368bulkcg-{suffix}-denied");
    let bulk_too_long = format!("p368bulkcg-{suffix}-{}", "x".repeat(120));
    let bulk_ok_2 = format!("p368bulkcg-{suffix}-2");
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{GROUPS}/bulk"),
        Some(json!({
            "items": [
                {"name": bulk_ok_1, "slug": bulk_ok_1},
                {"name": bulk_too_long, "slug": bulk_too_long},
                {"name": bulk_denied, "slug": bulk_denied,
                 "parent_id": parent_unreadable.to_string()},
                {"name": bulk_ok_2, "slug": bulk_ok_2,
                 "parent_id": parent_new.to_string()},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(2));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(2));
    assert_eq!(group_count_named(&pool, &bulk_ok_1).await?, 1);
    assert_eq!(group_count_named(&pool, &bulk_ok_2).await?, 1);
    assert_eq!(
        group_count_named(&pool, &bulk_denied).await?,
        0,
        "a refused item leaves no partial row"
    );
    assert_eq!(
        bulk["created"][0]["description"],
        json!(""),
        "the bulk echo reports the stored empty description: {bulk}"
    );
    let bulk_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tenancy_contactgroup WHERE name LIKE $1")
            .bind(format!("p368bulkcg-{suffix}-%"))
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        bulk_rows, 2,
        "only the two allowed items persisted; the constraint failure and the refused item wrote nothing"
    );

    // A caller without Create writes no group row; the chosen envelope is the
    // existing per-item bulk result (200 plus one error per item).
    let (no_create, no_create_name) = seed_restricted_user(&pool, "pip368-cgw-nc").await?;
    let _ = no_create;
    let no_create_cookie = login(&harness.app, &no_create_name).await?;
    let no_create_item = format!("p368cgw-{suffix}-no-create");
    let (status, no_create_bulk) = request(
        &harness.app,
        &no_create_cookie,
        "POST",
        &format!("{GROUPS}/bulk"),
        Some(json!({
            "items": [{"name": no_create_item, "slug": no_create_item}],
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the batch keeps its per-item envelope: {no_create_bulk}"
    );
    assert_eq!(no_create_bulk["created"].as_array().map(Vec::len), Some(0));
    assert_eq!(no_create_bulk["errors"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        group_count_named(&pool, &no_create_item).await?,
        0,
        "a no-Create bulk caller writes no row"
    );

    // Roles: create echoes the stored empty description and the following detail
    // read returns exactly that payload.
    let role_created_name = format!("p368crw-{suffix}-new");
    let (status, role_created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        ROLES,
        Some(json!({"name": role_created_name, "slug": role_created_name})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "role create: {role_created}");
    assert_eq!(
        role_created["description"],
        json!(""),
        "the role create echo reports the persisted empty description"
    );
    let role_created_id = Uuid::parse_str(role_created["id"].as_str().ok_or("role id")?)?;
    assert_eq!(stored_role_description(&pool, role_created_id).await?, "");
    let (status, role_fetched) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{ROLES}/{role_created_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        role_fetched, role_created,
        "the role create reply equals the following detail read"
    );

    let described_name = format!("p368crw-{suffix}-described");
    let (status, described) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        ROLES,
        Some(json!({
            "name": described_name,
            "slug": described_name,
            "description": "role-description",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(described["description"], json!("role-description"));

    // Update writes the payload's description and an omission keeps it.
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{ROLES}/{role_update}"),
        Some(json!({"description": "role-updated"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "role update: {updated}");
    assert_eq!(updated["description"], json!("role-updated"));
    let (status, kept) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{ROLES}/{role_update}"),
        Some(json!({"name": format!("p368crw-{suffix}-renamed")})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(kept["description"], json!("role-updated"));
    assert_eq!(
        stored_role_description(&pool, role_update).await?,
        "role-updated"
    );

    // The family-specific delete contract: 204 for a stored row, 404 for a
    // missing one, and a refusal without the Delete right.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{ROLES}/{role_del}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized role delete");
    assert_eq!(
        role_count_named(&pool, &format!("p368crw-{suffix}-rdel")).await?,
        0
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{ROLES}/{role_del}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "this family's missing-row delete answers 404"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{ROLES}/{role_update}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");

    // Role bulk keeps per-item errors: a duplicate name fails alone.
    let role_bulk_ok = format!("p368bulkcr-{suffix}-ok");
    let role_bulk_dupe = format!("p368crw-{suffix}-renamed");
    let (status, role_bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{ROLES}/bulk"),
        Some(json!({
            "items": [
                {"name": role_bulk_ok, "slug": role_bulk_ok},
                {"name": role_bulk_dupe, "slug": format!("{role_bulk_dupe}-dupe")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "role bulk: {role_bulk}");
    assert_eq!(role_bulk["created"].as_array().map(Vec::len), Some(1));
    assert_eq!(role_bulk["errors"].as_array().map(Vec::len), Some(1));
    assert_eq!(role_count_named(&pool, &role_bulk_ok).await?, 1);
    assert_eq!(
        role_count_named(&pool, &role_bulk_dupe).await?,
        1,
        "the duplicate item wrote no second row"
    );

    // An active personal token narrowed while it really waits on the owning graph
    // lock: the current decision refuses and nothing is stored.
    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 cgw wait token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{group_same}")},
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
    let (name_before, _, description_before) = stored_group_row(&pool, group_same).await?;
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let pending_body = json!({"description": format!("must-not-persist-{suffix}")}).to_string();
    let pending = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("{GROUPS}/{group_same}"))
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
    let (name_after, parent_after, description_after) = stored_group_row(&pool, group_same).await?;
    assert_eq!(name_after, name_before, "the denied write stored nothing");
    assert_eq!(parent_after, Some(parent_new));
    assert_eq!(
        description_after, description_before,
        "the denied write stored nothing"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
