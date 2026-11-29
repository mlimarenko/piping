//! PIP-368: contacts (`tenancy.contact`) are read through the caller's typed
//! Inventory row predicate and written through the transaction-bound mutation
//! port.
//!
//! The class is a registered coarse public type: its closed projection is the
//! `object_type` discriminator plus the row identity, so no typed facet is
//! invented. The response has no label field — `group_id` is the stored
//! structural membership — so no value is rendered under a second scope.
//!
//! Writers take the canonical `MutationAccess` decision on the writer's own
//! connection: candidate Create, locked Update/Delete, the group `Read` only for
//! a membership the payload actually attaches, and a post-replay stored echo.
//! Bulk create keeps one batch transaction, one graph lock and one SAVEPOINT per
//! item, so a refused or failed item rolls back alone.
//!
//! The scalar text columns are NOT NULL and are stored as an empty string when
//! the payload omits them, so a create reply reports `""` — the same value the
//! following detail read returns.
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

const CONTACTS: &str = "/api/v1/inventory/contacts";
const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// The exact single-object payload: the stored row columns and the structural
/// group id.
const CONTACT_KEYS: [&str; 9] = [
    "address",
    "description",
    "email",
    "group_id",
    "id",
    "link",
    "name",
    "phone",
    "title",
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

/// A real `tenancy_contactgroup`: the stored membership target a writer must be
/// allowed to read before attaching it.
async fn seed_contact_group(pool: &PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-group-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO tenancy_contactgroup \
         (id, custom_field_data, name, slug, description, lft, rght, tree_id, level, \
          parent_id, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', 0, 0, 0, 0, NULL, '')",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok((id, name))
}

/// A real `tenancy_contact` with its optional stored group membership.
async fn seed_contact(
    pool: &PgPool,
    group_id: Option<Uuid>,
    name: &str,
    title: &str,
    description: &str,
    email: &str,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_contact \
         (id, custom_field_data, name, title, phone, email, address, comments, link, \
          description, tags) \
         VALUES ($1, '{}'::jsonb, $2, $3, '', $4, '', '', '', $5, '{}')",
    )
    .bind(id)
    .bind(name)
    .bind(title)
    .bind(email)
    .bind(description)
    .execute(pool)
    .await?;
    if let Some(group_id) = group_id {
        sqlx::query(
            "INSERT INTO tenancy_contact_groups (contact_id, contactgroup_id) VALUES ($1, $2)",
        )
        .bind(id)
        .bind(group_id)
        .execute(pool)
        .await?;
    }
    Ok(id)
}

async fn contact_count_named(pool: &PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM tenancy_contact WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

async fn stored_group(pool: &PgPool, contact_id: Uuid) -> TestResult<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT contactgroup_id FROM tenancy_contact_groups WHERE contact_id = $1",
    )
    .bind(contact_id)
    .fetch_optional(pool)
    .await?)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn contact_read_scope_pages_totals_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_contact_r", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (group_a, _) = seed_contact_group(&pool, &format!("p368ctr-{suffix}-a")).await?;
    let (group_b, _) = seed_contact_group(&pool, &format!("p368ctr-{suffix}-b")).await?;
    let contact_a = seed_contact(
        &pool,
        Some(group_a),
        &format!("pip368ctr-{suffix}-a"),
        "",
        "stored-description-a",
        &format!("alpha-{suffix}@example.test"),
    )
    .await?;
    let contact_b = seed_contact(
        &pool,
        Some(group_b),
        &format!("pip368ctr-{suffix}-b"),
        "stored-title-b",
        "",
        &format!("needle-{suffix}@example.test"),
    )
    .await?;
    // A stored row the caller may not read, in the same group as `contact_a`.
    let contact_hidden = seed_contact(
        &pool,
        Some(group_a),
        &format!("pip368ctr-{suffix}-hidden"),
        "",
        "",
        &format!("hidden-{suffix}@example.test"),
    )
    .await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-ctr").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 ctr rows {reader}"),
            &[contact_a, contact_b],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    // Scoped page and total.
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CONTACTS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&page), 2, "only the granted rows count: {page}");
    let mut ids = item_ids(&page);
    ids.sort();
    let mut expected = vec![contact_a.to_string(), contact_b.to_string()];
    expected.sort();
    assert_eq!(ids, expected);
    assert!(
        !item_ids(&page)
            .iter()
            .any(|id| *id == contact_hidden.to_string()),
        "a row outside the predicate is absent"
    );

    // Search runs over the visible name/email columns; a hidden row is not a
    // searchable row.
    let (status, searched_name) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CONTACTS}?limit=100&search=pip368ctr-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&searched_name),
        2,
        "a hidden row is not searchable: {searched_name}"
    );
    let (status, searched_email) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CONTACTS}?limit=100&search=needle-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&searched_email), 1);
    assert_eq!(item_ids(&searched_email), vec![contact_b.to_string()]);

    // The structural group filter matches the stored membership.
    let (status, filtered_group_a) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CONTACTS}?limit=100&group_id={group_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&filtered_group_a),
        1,
        "the hidden member of the same group does not inflate the total"
    );
    assert_eq!(item_ids(&filtered_group_a), vec![contact_a.to_string()]);
    let (status, filtered_group_b) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CONTACTS}?limit=100&group_id={group_b}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&filtered_group_b), vec![contact_b.to_string()]);

    // Ordering and paging, including the empty-page total fallback.
    let (status, first_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CONTACTS}?limit=1&offset=0&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&first_page), vec![contact_a.to_string()]);
    let (status, second_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CONTACTS}?limit=1&offset=1&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&second_page), vec![contact_b.to_string()]);
    assert_eq!(
        total(&second_page),
        2,
        "the offset page keeps the scoped total"
    );
    let (status, offset_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CONTACTS}?limit=2&offset=2&sort=name&order=asc"),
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

    // Detail: exact payload shape and the stored values.
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CONTACTS}/{contact_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let mut expected_keys = CONTACT_KEYS.map(str::to_string).to_vec();
    expected_keys.sort();
    assert_eq!(response_keys(&detail), expected_keys);
    assert_eq!(detail["group_id"], json!(group_a.to_string()));
    assert_eq!(detail["title"], json!(""), "the NOT NULL empty title");
    assert_eq!(detail["description"], json!("stored-description-a"));
    let (status, _hidden_detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CONTACTS}/{contact_hidden}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a row outside the predicate is indistinguishable from a missing one"
    );

    // No applicable read grant is a refusal; a granted-but-empty scope is an
    // empty page, not a 403.
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-ctr-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{CONTACTS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{CONTACTS}/{contact_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-ctr-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 ctr empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_page) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{CONTACTS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&empty_page), 0);
    assert_eq!(item_ids(&empty_page), Vec::<String>::new());
    let (status, _) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{CONTACTS}/{contact_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A personal token narrows the rows to its own read ceiling.
    let (status, token_body) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 ctr token {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{contact_a}")},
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
        &format!("{CONTACTS}?limit=100"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let scoped: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(total(&scoped), 1, "the token ceiling selects one row");
    assert_eq!(item_ids(&scoped), vec![contact_a.to_string()]);
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{CONTACTS}/{contact_b}"),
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
    let (status, _) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{CONTACTS}/{contact_a}"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a row inside the token scope stays readable"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn contact_writer_authority_group_reference_echo_and_bulk() -> TestResult {
    let harness = isolated_app::harness("pip368_contact_w", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (group_stored, _) = seed_contact_group(&pool, &format!("p368ctw-{suffix}-s")).await?;
    let (group_new, _) = seed_contact_group(&pool, &format!("p368ctw-{suffix}-n")).await?;
    let (group_unreadable, _) = seed_contact_group(&pool, &format!("p368ctw-{suffix}-u")).await?;
    let same_name = format!("pip368ctw-{suffix}-same");
    let contact_same = seed_contact(
        &pool,
        Some(group_stored),
        &same_name,
        "",
        "stored",
        &format!("same-{suffix}@example.test"),
    )
    .await?;
    let contact_del =
        seed_contact(&pool, None, &format!("pip368ctw-{suffix}-del"), "", "", "").await?;
    // A contact whose stored group membership still references it: the shared
    // delete guard reports the inbound reference instead of silently orphaning it.
    let contact_blocked = seed_contact(
        &pool,
        Some(group_stored),
        &format!("pip368ctw-{suffix}-blocked"),
        "",
        "",
        "",
    )
    .await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-ctw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 ctw create {writer}"),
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
            &format!("pip368 ctw update {writer}"),
            &["UPDATE"],
            &[contact_same],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 ctw delete {writer}"),
            &["DELETE"],
            &[contact_del, contact_blocked],
        ),
    )
    .await?;
    // Only the group a create or an update may newly attach is readable; the
    // stored group of `contact_same` and the unreadable group are not.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(writer, &format!("pip368 ctw refs {writer}"), &[group_new]),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    // A create that would attach an unreadable group is refused and stores no
    // row.
    let hidden_name = format!("pip368ctw-{suffix}-hidden");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        CONTACTS,
        Some(json!({
            "name": hidden_name,
            "group_id": group_unreadable.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable group refuses the create"
    );
    assert_eq!(contact_count_named(&pool, &hidden_name).await?, 0);

    // Authorized create without a group: the stored echo reports the NOT NULL
    // empty strings, and the following detail read returns exactly that payload.
    let created_name = format!("pip368ctw-{suffix}-new");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        CONTACTS,
        Some(json!({"name": created_name})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert!(
        created["group_id"].is_null(),
        "no group is attached: {created}"
    );
    for field in ["title", "phone", "email", "address", "link", "description"] {
        assert_eq!(
            created[field],
            json!(""),
            "the stored echo reports the persisted empty string for {field}: {created}"
        );
    }
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored_title: String =
        sqlx::query_scalar("SELECT title FROM tenancy_contact WHERE id = $1")
            .bind(created_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_title, "", "the column is stored as an empty string");
    assert_eq!(stored_group(&pool, created_id).await?, None);
    let (status, fetched) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{CONTACTS}/{created_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        fetched, created,
        "the create reply equals the following detail read"
    );

    // A create that attaches a readable group succeeds.
    let grouped_name = format!("pip368ctw-{suffix}-grouped");
    let (status, grouped) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        CONTACTS,
        Some(json!({
            "name": grouped_name,
            "group_id": group_new.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "grouped create: {grouped}");
    assert_eq!(grouped["group_id"], json!(group_new.to_string()));
    let grouped_id = Uuid::parse_str(grouped["id"].as_str().ok_or("grouped id")?)?;
    assert_eq!(stored_group(&pool, grouped_id).await?, Some(group_new));

    // Re-sending the stored group is an unchanged membership: it needs no group
    // read and the mutation-only update succeeds.
    let (status, same_group_echo) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{CONTACTS}/{contact_same}"),
        Some(json!({
            "group_id": group_stored.to_string(),
            "description": "same-group-update",
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a same-group update needs no group read: {same_group_echo}"
    );
    assert_eq!(same_group_echo["group_id"], json!(group_stored.to_string()));
    assert_eq!(same_group_echo["description"], json!("same-group-update"));
    assert_eq!(stored_group(&pool, contact_same).await?, Some(group_stored));

    // A new unreadable group is refused and the stored row stays unchanged.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{CONTACTS}/{contact_same}"),
        Some(json!({
            "name": format!("pip368ctw-{suffix}-must-not-apply"),
            "group_id": group_unreadable.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a newly attached unreadable group is refused"
    );
    assert_eq!(
        stored_group(&pool, contact_same).await?,
        Some(group_stored),
        "the refused update left the membership unchanged"
    );

    // A newly attached readable group is accepted.
    let renamed = format!("pip368ctw-{suffix}-renamed");
    let (status, moved) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{CONTACTS}/{contact_same}"),
        Some(json!({
            "name": renamed,
            "group_id": group_new.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the move is accepted: {moved}");
    assert_eq!(moved["group_id"], json!(group_new.to_string()));
    assert_eq!(moved["name"], json!(renamed.as_str()));
    assert_eq!(stored_group(&pool, contact_same).await?, Some(group_new));

    // An omitted group keeps the stored membership.
    let (status, kept) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{CONTACTS}/{contact_same}"),
        Some(json!({"title": "kept-title"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "omission keeps the group: {kept}");
    assert_eq!(kept["group_id"], json!(group_new.to_string()));
    assert_eq!(kept["title"], json!("kept-title"));
    assert_eq!(stored_group(&pool, contact_same).await?, Some(group_new));

    // Delete is its own decision; a missing row keeps the idempotent 204 contract.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{CONTACTS}/{contact_del}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    assert_eq!(
        contact_count_named(&pool, &format!("pip368ctw-{suffix}-del")).await?,
        0,
        "the stored row is removed"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{CONTACTS}/{contact_del}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "a missing row stays idempotent"
    );
    // An inbound membership reference blocks the delete instead of orphaning it,
    // exactly as the shared guard reports every other referenced Inventory row.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{CONTACTS}/{contact_blocked}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a stored group membership blocks the delete"
    );
    assert_eq!(
        contact_count_named(&pool, &format!("pip368ctw-{suffix}-blocked")).await?,
        1,
        "the blocked row stays stored"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{CONTACTS}/{contact_same}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");

    // Bulk create keeps the batch/savepoint contract: one refused item and one
    // real constraint failure roll back alone while the allowed items commit.
    let bulk_ok_1 = format!("pip368bulkct-{suffix}-1");
    let bulk_denied = format!("pip368bulkct-{suffix}-denied");
    let bulk_too_long = format!("pip368bulkct-{suffix}-{}", "x".repeat(120));
    let bulk_ok_2 = format!("pip368bulkct-{suffix}-2");
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{CONTACTS}/bulk"),
        Some(json!({
            "items": [
                {"name": bulk_ok_1},
                {"name": bulk_too_long},
                {"name": bulk_denied, "group_id": group_unreadable.to_string()},
                {"name": bulk_ok_2, "group_id": group_new.to_string()},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(2));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(2));
    assert_eq!(contact_count_named(&pool, &bulk_ok_1).await?, 1);
    assert_eq!(contact_count_named(&pool, &bulk_ok_2).await?, 1);
    assert_eq!(
        contact_count_named(&pool, &bulk_denied).await?,
        0,
        "a refused item leaves no partial row"
    );
    assert_eq!(
        bulk["created"][0]["title"],
        json!(""),
        "the bulk echo reports the stored empty string: {bulk}"
    );
    let bulk_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tenancy_contact WHERE name LIKE $1")
            .bind(format!("pip368bulkct-{suffix}-%"))
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        bulk_rows, 2,
        "only the two allowed items persisted; the constraint failure and the refused item wrote nothing"
    );

    // A caller without Create writes no row; the chosen envelope is the existing
    // per-item bulk result (200 plus one error per item), not a 403.
    let (no_create, no_create_name) = seed_restricted_user(&pool, "pip368-ctw-nc").await?;
    let _ = no_create;
    let no_create_cookie = login(&harness.app, &no_create_name).await?;
    let no_create_item = format!("pip368ctw-{suffix}-no-create");
    let (status, no_create_bulk) = request(
        &harness.app,
        &no_create_cookie,
        "POST",
        &format!("{CONTACTS}/bulk"),
        Some(json!({
            "items": [{"name": no_create_item}],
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
        contact_count_named(&pool, &no_create_item).await?,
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
            "name": format!("pip368 ctw wait token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{contact_same}")},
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
    let name_before: String = sqlx::query_scalar("SELECT name FROM tenancy_contact WHERE id = $1")
        .bind(contact_same)
        .fetch_one(&pool)
        .await?;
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
        .uri(format!("{CONTACTS}/{contact_same}"))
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
        sqlx::query_scalar("SELECT description FROM tenancy_contact WHERE id = $1")
            .bind(contact_same)
            .fetch_one(&pool)
            .await?;
    assert!(
        !stored_description.starts_with("must-not-persist"),
        "the denied write stored nothing"
    );
    let name_after: String = sqlx::query_scalar("SELECT name FROM tenancy_contact WHERE id = $1")
        .bind(contact_same)
        .fetch_one(&pool)
        .await?;
    assert_eq!(name_after, name_before, "the denied write stored nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
