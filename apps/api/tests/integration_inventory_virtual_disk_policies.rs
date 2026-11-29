//! PIP-368: virtual disks (`virtualization.virtualdisk`) are read through the
//! caller's typed Inventory row predicate and written through the
//! transaction-bound mutation port.
//!
//! The class is a registered coarse public type: its closed projection is the
//! `object_type` discriminator plus the row identity, so no facet is invented.
//! `owner_id` is a foreign key to `users_owner`, not a user identity, so
//! `owner_name` is that owner's stored name, resolved by the shared projection
//! and rendered with the readable row — the accepted admin-owned-model decision
//! the L2VPN read/writer slice documents for the same label. A disk row with no
//! owner row reads a null label.
//!
//! Writers take the canonical `MutationAccess` decision on the writer's own
//! connection: candidate Create plus the newly attached VM Read, locked
//! Update/Delete, a post-replay stored echo, and the batch/savepoint bulk
//! contract.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::secrets::application::INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const VIRTUAL_DISKS: &str = "/api/v1/inventory/virtual-disks";
const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// The exact single-object payload: structural ids, the scoped owner label, the
/// stored row columns and the custom-field envelope.
const VIRTUAL_DISK_KEYS: [&str; 9] = [
    "collected_presence",
    "custom_fields",
    "description",
    "id",
    "name",
    "owner_id",
    "owner_name",
    "size",
    "virtual_machine_id",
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

fn item(body: &Value, id: Uuid) -> Value {
    body["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"] == json!(id.to_string()))
        })
        .cloned()
        .unwrap_or(Value::Null)
}

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

/// A real `virtualization_virtualmachine`; only the NOT NULL columns are set.
async fn seed_virtual_machine(pool: &PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-vm-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO virtualization_virtualmachine \
         (id, custom_field_data, name, status, comments, description, \
          interface_count, virtual_disk_count, serial, start_on_boot) \
         VALUES ($1, '{}'::jsonb, $2, 'active', '', '', 0, 0, '', '')",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok((id, name))
}

/// A real `users_owner` row: the actual target of `owner_id`.
async fn seed_owner(pool: &PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-owner-{}", unique_suffix());
    sqlx::query("INSERT INTO users_owner (id, name, description) VALUES ($1, $2, '')")
        .bind(id)
        .bind(&name)
        .execute(pool)
        .await?;
    Ok((id, name))
}

/// A real `virtualization_virtualdisk` row with the stored tags/document the
/// import path may have left behind.
async fn seed_virtual_disk(
    pool: &PgPool,
    virtual_machine: Uuid,
    name: &str,
    size: i32,
    description: &str,
    owner_id: Option<Uuid>,
    tags: &[&str],
    document: &Value,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let tags: Vec<String> = tags.iter().map(|tag| (*tag).to_string()).collect();
    sqlx::query(
        "INSERT INTO virtualization_virtualdisk \
         (id, custom_field_data, virtual_machine_id, name, size, description, owner_id, tags) \
         VALUES ($1, $2::jsonb, $3, $4, $5, $6, $7, $8)",
    )
    .bind(id)
    .bind(document.to_string())
    .bind(virtual_machine)
    .bind(name)
    .bind(size)
    .bind(description)
    .bind(owner_id)
    .bind(tags)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real `inventory_tag` row; stored tag arrays reference these identities.
async fn seed_inventory_tag(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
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

async fn disk_count_named(pool: &PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM virtualization_virtualdisk WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_disk_read_scope_owner_label_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_vdisk_r", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (vm_a, _) = seed_virtual_machine(&pool, &format!("p368vdr-{suffix}-a")).await?;
    let (vm_b, _) = seed_virtual_machine(&pool, &format!("p368vdr-{suffix}-b")).await?;
    let (owner_a, owner_a_name) = seed_owner(&pool, "p368vdr-visible").await?;
    let (owner_b, owner_b_name) = seed_owner(&pool, "p368vdr-hidden").await?;

    let disk_a = seed_virtual_disk(
        &pool,
        vm_a,
        &format!("pip368vd-{suffix}-a"),
        1024,
        "",
        Some(owner_a),
        &[],
        &json!({}),
    )
    .await?;
    let disk_b = seed_virtual_disk(
        &pool,
        vm_b,
        &format!("pip368vd-{suffix}-b"),
        2048,
        "",
        Some(owner_b),
        &[],
        &json!({}),
    )
    .await?;
    let disk_hidden = seed_virtual_disk(
        &pool,
        vm_a,
        &format!("pip368vd-{suffix}-h"),
        4096,
        "",
        Some(owner_a),
        &[],
        &json!({}),
    )
    .await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-vdr").await?;
    // The grant names only the two readable disks. The owner label needs no
    // separate grant: it is the admin-owned `users_owner` name of a readable row.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 vdr rows {reader}"),
            &[disk_a, disk_b],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    // Scoped page and total.
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VIRTUAL_DISKS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&page), 2, "only the granted rows count: {page}");
    let mut ids = item_ids(&page);
    ids.sort();
    let mut expected = vec![disk_a.to_string(), disk_b.to_string()];
    expected.sort();
    assert_eq!(ids, expected);
    assert!(
        !item_ids(&page)
            .iter()
            .any(|id| *id == disk_hidden.to_string()),
        "a row outside the predicate is absent"
    );

    // The owner label is the real `users_owner` name of the readable row: the
    // accepted admin-owned-model decision the L2VPN read slice documents, not a
    // second per-label policy scope.
    let a = item(&page, disk_a);
    assert_eq!(a["owner_id"], json!(owner_a.to_string()));
    assert_eq!(
        a["owner_name"],
        json!(owner_a_name.as_str()),
        "the label comes from users_owner, not from an identity row: {a}"
    );
    let b = item(&page, disk_b);
    assert_eq!(b["owner_id"], json!(owner_b.to_string()));
    assert_eq!(
        b["owner_name"],
        json!(owner_b_name.as_str()),
        "the label follows the readable row: {b}"
    );

    // Search runs over the disk columns only: the owner label is not a searchable
    // field and cannot filter rows.
    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VIRTUAL_DISKS}?limit=100&search=pip368vd-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&searched), 2, "a hidden row is not searchable");
    let (status, by_owner_name) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VIRTUAL_DISKS}?limit=100&search={owner_b_name}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&by_owner_name),
        0,
        "search never matches the owner label, so the label cannot filter rows: {by_owner_name}"
    );

    // Filtering and pagination stay inside the same visible set.
    let (status, filtered_vm) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VIRTUAL_DISKS}?limit=100&virtual_machine_id={vm_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&filtered_vm), 1);
    assert_eq!(item_ids(&filtered_vm), vec![disk_a.to_string()]);
    let (status, filtered_owner) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VIRTUAL_DISKS}?limit=100&owner_id={owner_b}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&filtered_owner), 1, "the owner filter is structural");
    assert_eq!(item_ids(&filtered_owner), vec![disk_b.to_string()]);
    let (status, first_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VIRTUAL_DISKS}?limit=1&offset=0&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&first_page), vec![disk_a.to_string()]);
    let (status, second_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VIRTUAL_DISKS}?limit=1&offset=1&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&second_page), vec![disk_b.to_string()]);
    assert_eq!(
        total(&second_page),
        2,
        "the offset page keeps the scoped total"
    );
    let (status, offset_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VIRTUAL_DISKS}?limit=2&offset=2&sort=name&order=asc"),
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

    // Detail: exact payload shape and the same owner decision as the list.
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VIRTUAL_DISKS}/{disk_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let mut expected_keys = VIRTUAL_DISK_KEYS.map(str::to_string).to_vec();
    expected_keys.sort();
    assert_eq!(response_keys(&detail), expected_keys);
    assert_eq!(detail["owner_name"], json!(owner_a_name.as_str()));
    assert_eq!(detail["size"], json!(1024));
    let (status, detail_owner_b) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VIRTUAL_DISKS}/{disk_b}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        detail_owner_b["owner_name"],
        json!(owner_b_name.as_str()),
        "the detail renders the same users_owner label as the list: {detail_owner_b}"
    );
    assert_eq!(detail_owner_b["owner_id"], json!(owner_b.to_string()));
    let (status, _hidden_detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VIRTUAL_DISKS}/{disk_hidden}"),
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
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-vdr-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{VIRTUAL_DISKS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{VIRTUAL_DISKS}/{disk_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-vdr-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 vdr empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_page) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{VIRTUAL_DISKS}?limit=10"),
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
        &format!("{VIRTUAL_DISKS}/{disk_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A personal token narrows the rows. The owner_name value follows each
    // readable row, so the visible row still renders its stored owner name.
    let (status, token_body) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 vdr token {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{disk_a}")},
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
        &format!("{VIRTUAL_DISKS}?limit=100"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let scoped: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(total(&scoped), 1, "the token ceiling selects one row");
    assert_eq!(item_ids(&scoped), vec![disk_a.to_string()]);
    assert_eq!(
        item(&scoped, disk_a)["owner_name"],
        json!(owner_a_name.as_str()),
        "the label follows the visible row: {scoped}"
    );
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{VIRTUAL_DISKS}/{disk_b}"),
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
async fn virtual_disk_writer_authority_owner_echo_and_bulk() -> TestResult {
    let harness = isolated_app::harness("pip368_vdisk_w", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (vm_a, _) = seed_virtual_machine(&pool, &format!("p368vdw-{suffix}-a")).await?;
    let (vm_hidden, _) = seed_virtual_machine(&pool, &format!("p368vdw-{suffix}-h")).await?;
    let (owner_visible, owner_visible_name) = seed_owner(&pool, "p368vdw-visible").await?;
    let (owner_masked, owner_masked_name) = seed_owner(&pool, "p368vdw-masked").await?;
    let imported_document = json!({"pip368_imported": "keep-me"});
    let keep_tag = seed_inventory_tag(&pool, "pip368-vdw").await?;
    let keep_tag_text = keep_tag.to_string();
    let disk_owned = seed_virtual_disk(
        &pool,
        vm_a,
        &format!("pip368vdw-{suffix}-a"),
        1024,
        "stored",
        Some(owner_visible),
        &[keep_tag_text.as_str()],
        &imported_document,
    )
    .await?;
    let disk_masked = seed_virtual_disk(
        &pool,
        vm_a,
        &format!("pip368vdw-{suffix}-m"),
        2048,
        "",
        Some(owner_masked),
        &[],
        &json!({}),
    )
    .await?;
    let disk_del = seed_virtual_disk(
        &pool,
        vm_a,
        &format!("pip368vdw-{suffix}-del"),
        512,
        "",
        None,
        &[],
        &json!({}),
    )
    .await?;
    // A stored secret consumer row the disk update must not touch. The binding FK
    // needs a real secrets_variable, not a random UUID.
    let secret_id = common::ensure_test_secret(&pool).await?;
    let secret_field = format!("pip368_disk_secret_{suffix}");
    sqlx::query(
        "INSERT INTO secret_usage_binding \
         (id, consumer_type, consumer_id, field_key, owner_scope_type, owner_scope_id, secret_id) \
         VALUES ($1,$2,$3,$4,$2,$3,$5)",
    )
    .bind(Uuid::now_v7())
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(disk_owned)
    .bind(&secret_field)
    .bind(secret_id)
    .execute(&pool)
    .await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-vdw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 vdw create {writer}"),
            &["CREATE"],
            &[],
        ),
    )
    .await?;
    // The `owner_visible` owner name follows the readable row and is not a
    // separate policy scope.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 vdw refs {writer}"),
            &[vm_a, owner_visible],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 vdw update {writer}"),
            &["UPDATE"],
            &[disk_owned, disk_masked],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 vdw delete {writer}"),
            &["DELETE"],
            &[disk_del],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    // Required VM: an unreadable VM refuses the create and stores nothing.
    let hidden_name = format!("pip368vdw-{suffix}-hidden");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        VIRTUAL_DISKS,
        Some(json!({
            "virtual_machine_id": vm_hidden.to_string(),
            "name": hidden_name,
            "size": 100,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable VM refuses the create"
    );
    assert_eq!(disk_count_named(&pool, &hidden_name).await?, 0);

    // Authorized create: exact echo, no owner (the public payload has none).
    let created_name = format!("pip368vdw-{suffix}-new");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        VIRTUAL_DISKS,
        Some(json!({
            "virtual_machine_id": vm_a.to_string(),
            "name": created_name,
            "size": 8192,
            "description": "created",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert_eq!(created["virtual_machine_id"], json!(vm_a.to_string()));
    assert_eq!(created["size"], json!(8192));
    assert_eq!(created["description"], json!("created"));
    assert!(
        created["owner_id"].is_null() && created["owner_name"].is_null(),
        "owner assignment is not writable: {created}"
    );
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored_size: i32 =
        sqlx::query_scalar("SELECT size FROM virtualization_virtualdisk WHERE id = $1")
            .bind(created_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_size, 8192, "exact integer megabytes");
    let stored_owner: Option<Uuid> =
        sqlx::query_scalar("SELECT owner_id FROM virtualization_virtualdisk WHERE id = $1")
            .bind(created_id)
            .fetch_one(&pool)
            .await?;
    assert!(stored_owner.is_none(), "the writer stores no owner");

    // Update needs its own action only (no standalone disk Read) and echoes the
    // CURRENT owner label of the stored row.
    let renamed = format!("pip368vdw-{suffix}-renamed");
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{VIRTUAL_DISKS}/{disk_owned}"),
        Some(json!({"name": renamed, "size": 4096})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update: {updated}");
    assert_eq!(updated["name"], json!(renamed.as_str()));
    assert_eq!(updated["size"], json!(4096));
    assert_eq!(
        updated["owner_name"],
        json!(owner_visible_name.as_str()),
        "the echo resolves the real users_owner label: {updated}"
    );
    let stored_vm: Uuid = sqlx::query_scalar(
        "SELECT virtual_machine_id FROM virtualization_virtualdisk WHERE id = $1",
    )
    .bind(disk_owned)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored_vm, vm_a, "an update cannot move the VM");
    let stored_tags: Vec<String> =
        sqlx::query_scalar("SELECT tags FROM virtualization_virtualdisk WHERE id = $1")
            .bind(disk_owned)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_tags, vec![keep_tag_text.clone()]);
    let stored_document: Value = sqlx::query_scalar(
        "SELECT custom_field_data FROM virtualization_virtualdisk WHERE id = $1",
    )
    .bind(disk_owned)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored_document, imported_document);
    let secret_bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding \
         WHERE consumer_type = $2 AND consumer_id = $1 AND field_key = $3",
    )
    .bind(disk_owned)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        secret_bindings, 1,
        "a disk patch never retires a stored secret binding"
    );

    // Omission and JSON null are the same request for the plain description
    // field: both keep the stored value.
    let (status, description_kept) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{VIRTUAL_DISKS}/{disk_owned}"),
        Some(json!({"name": renamed})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "omission: {description_kept}");
    assert_eq!(description_kept["description"], json!("stored"));
    let (status, null_kept) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{VIRTUAL_DISKS}/{disk_owned}"),
        Some(json!({"description": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "null description: {null_kept}");
    assert_eq!(
        null_kept["description"],
        json!("stored"),
        "a JSON null is indistinguishable from an omission"
    );
    assert_eq!(null_kept["size"], json!(4096), "the size stays exact");

    // A rejected negative size stores nothing.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{VIRTUAL_DISKS}/{disk_owned}"),
        Some(json!({"size": -1})),
    )
    .await?;
    assert!(!status.is_success(), "a negative size is rejected");
    let stored_size: i32 =
        sqlx::query_scalar("SELECT size FROM virtualization_virtualdisk WHERE id = $1")
            .bind(disk_owned)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_size, 4096, "a rejected size stores nothing");

    // A second stored owner: the echo resolves the real `users_owner` name on the
    // writer's own transaction, with no second per-label policy decision.
    let (status, other_owner_echo) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{VIRTUAL_DISKS}/{disk_masked}"),
        Some(json!({"description": format!("other-owner-{suffix}")})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "mutation-only echo: {other_owner_echo}"
    );
    assert_eq!(
        other_owner_echo["owner_id"],
        json!(owner_masked.to_string())
    );
    assert_eq!(
        other_owner_echo["owner_name"],
        json!(owner_masked_name.as_str()),
        "the echo renders the stored users_owner label: {other_owner_echo}"
    );

    // Delete is its own decision; a missing row keeps the idempotent 204 contract.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{VIRTUAL_DISKS}/{disk_del}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM virtualization_virtualdisk WHERE id = $1")
            .bind(disk_del)
            .fetch_one(&pool)
            .await?;
    assert_eq!(remaining, 0, "the stored row is removed");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{VIRTUAL_DISKS}/{disk_del}"),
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
        &format!("{VIRTUAL_DISKS}/{disk_owned}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");

    // Bulk create keeps the batch/savepoint contract: one refused item and one
    // real constraint failure roll back alone while the allowed items commit.
    let bulk_ok_1 = format!("pip368bulkvd-{suffix}-1");
    let bulk_denied = format!("pip368bulkvd-{suffix}-denied");
    let bulk_too_long = format!("pip368bulkvd-{suffix}-{}", "x".repeat(64));
    let bulk_ok_2 = format!("pip368bulkvd-{suffix}-2");
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{VIRTUAL_DISKS}/bulk"),
        Some(json!({
            "items": [
                {"virtual_machine_id": vm_a.to_string(), "name": bulk_ok_1, "size": 1},
                {"virtual_machine_id": vm_a.to_string(), "name": bulk_too_long, "size": 1},
                {"virtual_machine_id": vm_hidden.to_string(), "name": bulk_denied, "size": 1},
                {"virtual_machine_id": vm_a.to_string(), "name": bulk_ok_2, "size": 2},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(2));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(2));
    assert_eq!(disk_count_named(&pool, &bulk_ok_1).await?, 1);
    assert_eq!(disk_count_named(&pool, &bulk_ok_2).await?, 1);
    assert_eq!(
        disk_count_named(&pool, &bulk_denied).await?,
        0,
        "a refused item leaves no partial row"
    );
    let bulk_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM virtualization_virtualdisk WHERE name LIKE $1")
            .bind(format!("pip368bulkvd-{suffix}-%"))
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        bulk_rows, 2,
        "only the two allowed items persisted; the constraint failure and the refused item wrote nothing"
    );

    // A caller without Create writes no row; the chosen envelope is the existing
    // per-item bulk result (200 plus one error per item), not a 403.
    let (no_create, no_create_name) = seed_restricted_user(&pool, "pip368-vdw-nc").await?;
    let _ = no_create;
    let no_create_cookie = login(&harness.app, &no_create_name).await?;
    let no_create_item = format!("pip368vdw-{suffix}-no-create");
    let (status, no_create_bulk) = request(
        &harness.app,
        &no_create_cookie,
        "POST",
        &format!("{VIRTUAL_DISKS}/bulk"),
        Some(json!({
            "items": [
                {"virtual_machine_id": vm_a.to_string(), "name": no_create_item, "size": 1},
            ],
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
        disk_count_named(&pool, &no_create_item).await?,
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
            "name": format!("pip368 vdw wait token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{disk_owned}")},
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
    let name_before: String =
        sqlx::query_scalar("SELECT name FROM virtualization_virtualdisk WHERE id = $1")
            .bind(disk_owned)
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
        .uri(format!("{VIRTUAL_DISKS}/{disk_owned}"))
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
        sqlx::query_scalar("SELECT description FROM virtualization_virtualdisk WHERE id = $1")
            .bind(disk_owned)
            .fetch_one(&pool)
            .await?;
    assert!(
        !stored_description.starts_with("must-not-persist"),
        "the denied write stored nothing"
    );
    let name_after: String =
        sqlx::query_scalar("SELECT name FROM virtualization_virtualdisk WHERE id = $1")
            .bind(disk_owned)
            .fetch_one(&pool)
            .await?;
    assert_eq!(name_after, name_before, "the denied write stored nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A batch's earlier items complete their own replay before a later item waits on
/// its reference lock. The batch therefore has to re-decide the current authority
/// of the inserted prefix immediately before the owning commit: an authority
/// narrowed during that wait must roll the batch back, not persist and return the
/// stale rows.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_disk_bulk_replays_earlier_candidates_before_commit() -> TestResult {
    let harness = isolated_app::harness("pip368_vdisk_late", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (vm_a, _) = seed_virtual_machine(&pool, &format!("p368vdlate-{suffix}-a")).await?;
    let (vm_b, _) = seed_virtual_machine(&pool, &format!("p368vdlate-{suffix}-b")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-vdlate").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 vdlate create {writer}"),
            &["CREATE"],
            &[],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 vdlate refs {writer}"),
            &[vm_a, vm_b],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 vdlate token {suffix}"),
            "scopes": [
                {"action": "create", "resource_type": "inventory"},
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{vm_a}")},
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{vm_b}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "late token created");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let token_id = Uuid::parse_str(bearer.split('_').nth(1).ok_or("token id")?)?;

    let first = format!("pip368vdlate-{suffix}-1");
    let second = format!("pip368vdlate-{suffix}-2");

    // Hold VM B's row so the second item blocks in its reference decision after
    // the first item's insert already happened.
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT id FROM virtualization_virtualmachine WHERE id = $1 FOR UPDATE")
        .bind(vm_b)
        .fetch_one(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;

    let body = json!({"items": [
        {"virtual_machine_id": vm_a.to_string(), "name": first, "size": 1},
        {"virtual_machine_id": vm_b.to_string(), "name": second, "size": 1},
    ]})
    .to_string();
    let pending = axum::http::Request::builder()
        .method("POST")
        .uri(format!("{VIRTUAL_DISKS}/bulk"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(axum::body::Body::from(body))
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let app: Router = harness.app.clone();
    let waiting = tokio::spawn(async move { app.oneshot(pending).await });

    // Observe the writer blocked on VM B's row on the holder's own connection:
    // observation must not queue behind the writer. Confirm the same backend
    // already reached the first insert by holding the table write lock on
    // virtualization_virtualdisk.
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            sqlx::query("SELECT pg_stat_clear_snapshot()")
                .execute(&mut *holder)
                .await?;
            let pid: Option<i32> = sqlx::query_scalar(
                "SELECT a.pid FROM pg_stat_activity a \
                 WHERE a.state = 'active' AND a.wait_event_type = 'Lock' \
                   AND a.query LIKE '%virtualization_virtualmachine%FOR SHARE%' \
                   AND $1 = ANY(pg_blocking_pids(a.pid)) \
                 LIMIT 1",
            )
            .bind(holder_pid)
            .fetch_optional(&mut *holder)
            .await?;
            if let Some(pid) = pid {
                let inserted: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                     WHERE l.pid = $1 AND l.granted AND l.mode = 'RowExclusiveLock' \
                       AND l.relation = 'virtualization_virtualdisk'::regclass)",
                )
                .bind(pid)
                .fetch_one(&mut *holder)
                .await?;
                if inserted {
                    return Ok::<(), sqlx::Error>(());
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;

    // Remove only the active token's VM-A Inventory Read, so the second item's
    // VM-B reference still passes and the narrowing is visible exactly to the
    // already-inserted first item at the batch replay.
    let narrowed = sqlx::query(
        "DELETE FROM auth_user_api_token_scope \
         WHERE token_id = $1 AND action = 'READ' AND resource_pattern = $2",
    )
    .bind(token_id)
    .bind(format!("inventory:{vm_a}"))
    .execute(&mut *holder)
    .await?
    .rows_affected();
    assert_eq!(narrowed, 1, "only the VM-A read scope is removed");
    let retained: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_user_api_token_scope \
         WHERE token_id = $1 AND action = 'READ' AND resource_pattern = $2",
    )
    .bind(token_id)
    .bind(format!("inventory:{vm_b}"))
    .fetch_one(&mut *holder)
    .await?;
    assert_eq!(retained, 1, "the VM-B read scope survives the narrowing");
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
    // Read the persisted prefix before the status assertion, so a wrong 200 with a
    // committed row is distinguishable from an arbitrary response error.
    let committed_prefix: i64 = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        sqlx::query_scalar("SELECT count(*) FROM virtualization_virtualdisk WHERE name = $1")
            .bind(&first)
            .fetch_one(&pool),
    )
    .await
    .map_err(|_| "vdlate: prefix-count read exceeded 10 seconds")??;
    let committed: i64 = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        sqlx::query_scalar("SELECT count(*) FROM virtualization_virtualdisk WHERE name = ANY($1)")
            .bind(vec![first.clone(), second.clone()])
            .fetch_one(&pool),
    )
    .await
    .map_err(|_| "vdlate: batch-count read exceeded 10 seconds")??;
    let created = denial["created"].as_array().map(Vec::len);
    assert_eq!(
        committed_prefix, 0,
        "the abandoned batch must not commit its earlier inserted item: status={denial_status} committed={committed} created={created:?}"
    );
    assert_eq!(
        denial_status,
        StatusCode::FORBIDDEN,
        "the batch replay must refuse the narrowed first item"
    );
    assert_eq!(
        denial["code"],
        json!("TOKEN_SCOPE_DENIED"),
        "the canonical current-scope denial, not a generic refusal"
    );
    assert_eq!(
        committed, 0,
        "the abandoned batch commits neither the earlier inserted row nor its sibling"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
