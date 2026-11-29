//! PIP-368: VM interfaces (`virtualization.vminterface`) are read through the
//! caller's typed Inventory row predicate and written through the
//! transaction-bound mutation port.
//!
//! The class is a registered coarse public type: its closed projection is the
//! `object_type` discriminator plus the row identity, so no host or networking
//! facet is invented. The parent VM label is decided separately by the VM
//! `Read × Inventory` predicate ANDed with the `Read × CONNECTION_TARGET`
//! ceiling the host lists apply — a hidden VM withholds only the label and
//! leaves the interface row and its structural `virtual_machine_id`.
//!
//! Writers take the canonical `MutationAccess` decision on the writer's own
//! connection: candidate Create, locked Update/Delete, only-newly-attached
//! reference Reads, and a post-replay stored echo whose VM label is a CURRENT
//! read. Bulk create keeps one batch transaction, one graph lock and one
//! SAVEPOINT per item, so a refused or failed item rolls back alone.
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

const VM_INTERFACES: &str = "/api/v1/inventory/vm-interfaces";
const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// The exact single-object payload: structural ids, the scoped VM label, the
/// stored row columns and the custom-field envelope.
const VM_INTERFACE_KEYS: [&str; 11] = [
    "collected_presence",
    "custom_fields",
    "description",
    "enabled",
    "id",
    "mode",
    "mtu",
    "name",
    "vlan_translation_policy_id",
    "virtual_machine_id",
    "virtual_machine_name",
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

fn connection_read(user: Uuid, name: &str, id: Uuid) -> Value {
    read_policy(
        user,
        name,
        &["connection_target"],
        vec![format!("connection_target:{id}")],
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

/// A real `virtualization_vminterface` with the stored tags/document the import
/// path may have left behind.
async fn seed_vm_interface(
    pool: &PgPool,
    virtual_machine: Uuid,
    name: &str,
    tags: &[&str],
    document: &Value,
    vlan_translation_policy_id: Option<Uuid>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let tags: Vec<String> = tags.iter().map(|tag| (*tag).to_string()).collect();
    sqlx::query(
        "INSERT INTO virtualization_vminterface \
         (id, custom_field_data, virtual_machine_id, name, _name, enabled, mtu, mode, \
          description, tags, vlan_translation_policy_id) \
         VALUES ($1, $2::jsonb, $3, $4, $4, true, NULL, NULL, '', $5, $6)",
    )
    .bind(id)
    .bind(document.to_string())
    .bind(virtual_machine)
    .bind(name)
    .bind(tags)
    .bind(vlan_translation_policy_id)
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

async fn seed_vlan_translation_policy(pool: &PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_vlantranslationpolicy (id, custom_field_data, comments, name, description) \
         VALUES ($1,'{}'::jsonb,'',$2,'')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn vm_interface_count_named(pool: &PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM virtualization_vminterface WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vm_interface_read_scope_labels_counts_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_vmifr", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (vm_a, vm_a_name) = seed_virtual_machine(&pool, &format!("p368vmhost-{suffix}-a")).await?;
    let (vm_b, _) = seed_virtual_machine(&pool, &format!("p368vmhost-{suffix}-b")).await?;
    let (vm_c, _) = seed_virtual_machine(&pool, &format!("p368vmhost-{suffix}-c")).await?;
    let document = json!({});
    let iface_a = seed_vm_interface(
        &pool,
        vm_a,
        &format!("pip368vmif-{suffix}-a"),
        &[],
        &document,
        None,
    )
    .await?;
    let iface_b = seed_vm_interface(
        &pool,
        vm_b,
        &format!("pip368vmif-{suffix}-b"),
        &[],
        &document,
        None,
    )
    .await?;
    // VM c is a connection target the caller may read, but its own Inventory row is
    // not granted: the label needs both legs.
    let iface_c = seed_vm_interface(
        &pool,
        vm_c,
        &format!("pip368vmif-{suffix}-c"),
        &[],
        &document,
        None,
    )
    .await?;
    let iface_hidden = seed_vm_interface(
        &pool,
        vm_a,
        &format!("pip368vmif-{suffix}-h"),
        &[],
        &document,
        None,
    )
    .await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-vmifr").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 vmifr rows {reader}"),
            &[iface_a, iface_b, iface_c, vm_a, vm_b],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(reader, &format!("pip368 vmifr ct a {reader}"), vm_a),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(reader, &format!("pip368 vmifr ct c {reader}"), vm_c),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    // Scoped page and total.
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VM_INTERFACES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&page), 3, "only the granted rows count: {page}");
    let mut ids = item_ids(&page);
    ids.sort();
    let mut expected = vec![
        iface_a.to_string(),
        iface_b.to_string(),
        iface_c.to_string(),
    ];
    expected.sort();
    assert_eq!(ids, expected);
    assert!(
        !item_ids(&page)
            .iter()
            .any(|id| *id == iface_hidden.to_string()),
        "a row outside the predicate is absent"
    );

    // Independent VM label legs: Inventory AND connection target.
    let a = item(&page, iface_a);
    assert_eq!(a["virtual_machine_id"], json!(vm_a.to_string()));
    assert_eq!(a["virtual_machine_name"], json!(vm_a_name.as_str()));
    let b = item(&page, iface_b);
    assert_eq!(b["virtual_machine_id"], json!(vm_b.to_string()));
    assert!(
        b["virtual_machine_name"].is_null(),
        "a VM without the connection-target read keeps its id but not its label: {b}"
    );
    let c = item(&page, iface_c);
    assert_eq!(c["virtual_machine_id"], json!(vm_c.to_string()));
    assert!(
        c["virtual_machine_name"].is_null(),
        "a VM without its own Inventory read keeps its id but not its label: {c}"
    );

    // Search runs over the visible interface fields only; a hidden label is not a
    // searchable column and cannot reveal the VM.
    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VM_INTERFACES}?limit=100&search=pip368vmif-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&searched), 3, "a hidden row is not searchable");
    let (status, by_vm_name) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VM_INTERFACES}?limit=100&search=p368vmhost-{suffix}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&by_vm_name),
        0,
        "search never matches the VM label, so a hidden label cannot filter rows: {by_vm_name}"
    );

    // Filtering and pagination are applied inside the same visible set.
    let (status, filtered) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VM_INTERFACES}?limit=100&virtual_machine_id={vm_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&filtered), 1);
    assert_eq!(item_ids(&filtered), vec![iface_a.to_string()]);
    let (status, first_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VM_INTERFACES}?limit=1&offset=0&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&first_page), vec![iface_a.to_string()]);
    let (status, second_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VM_INTERFACES}?limit=1&offset=1&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&second_page), vec![iface_b.to_string()]);
    assert_eq!(
        total(&second_page),
        3,
        "the offset page keeps the scoped total"
    );
    let (status, offset_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VM_INTERFACES}?limit=2&offset=2&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(offset_page["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        total(&offset_page),
        3,
        "the empty-offset fallback keeps the scoped total: {offset_page}"
    );
    // The label scope does not change the name order or leak VM names into it.
    let (status, descending) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VM_INTERFACES}?limit=100&sort=name&order=desc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        item_ids(&descending),
        vec![
            iface_c.to_string(),
            iface_b.to_string(),
            iface_a.to_string(),
        ],
        "sorting uses the interface name only"
    );

    // Detail: exact payload shape for an allowed row.
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VM_INTERFACES}/{iface_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let mut expected = VM_INTERFACE_KEYS.map(str::to_string).to_vec();
    expected.sort();
    assert_eq!(response_keys(&detail), expected);
    assert_eq!(detail["virtual_machine_name"], json!(vm_a_name.as_str()));
    let (status, _hidden_detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{VM_INTERFACES}/{iface_hidden}"),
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
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-vmifr-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{VM_INTERFACES}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{VM_INTERFACES}/{iface_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-vmifr-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 vmifr empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_page) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{VM_INTERFACES}?limit=10"),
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
        &format!("{VM_INTERFACES}/{iface_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A personal token narrows the same rows: its scope is the row ceiling.
    let (status, token_body) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 vmifr token {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{iface_b}")},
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
        &format!("{VM_INTERFACES}?limit=100"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let scoped: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(total(&scoped), 1, "the token ceiling selects one row");
    assert_eq!(item_ids(&scoped), vec![iface_b.to_string()]);
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{VM_INTERFACES}/{iface_a}"),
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
async fn vm_interface_writer_authority_references_current_echo_and_bulk() -> TestResult {
    let harness = isolated_app::harness("pip368_vmifw", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (vm_a, vm_a_name) = seed_virtual_machine(&pool, &format!("p368vmw-{suffix}-a")).await?;
    let (vm_hidden, _) = seed_virtual_machine(&pool, &format!("p368vmw-{suffix}-h")).await?;
    let (device, _) = common::seed_device(&pool, "pip368-vmifw").await?;
    let imported_document = json!({"pip368_imported": "keep-me"});
    let keep_tag = seed_inventory_tag(&pool, "pip368-vmifw").await?;
    let keep_tag_text = keep_tag.to_string();
    let iface_a = seed_vm_interface(
        &pool,
        vm_a,
        &format!("pip368vmifw-{suffix}-a"),
        &[keep_tag_text.as_str()],
        &imported_document,
        None,
    )
    .await?;
    let iface_del = seed_vm_interface(
        &pool,
        vm_a,
        &format!("pip368vmifw-{suffix}-del"),
        &[],
        &json!({}),
        None,
    )
    .await?;
    let policy_readable = seed_vlan_translation_policy(&pool, &format!("vmifw-r-{suffix}")).await?;
    let policy_hidden = seed_vlan_translation_policy(&pool, &format!("vmifw-h-{suffix}")).await?;
    // A stored secret consumer row the interface update must not touch. The
    // binding FK needs a real secrets_variable, not a random UUID.
    let secret_id = common::ensure_test_secret(&pool).await?;
    let secret_field = format!("pip368_secret_{suffix}");
    sqlx::query(
        "INSERT INTO secret_usage_binding \
         (id, consumer_type, consumer_id, field_key, owner_scope_type, owner_scope_id, secret_id) \
         VALUES ($1,$2,$3,$4,$2,$3,$5)",
    )
    .bind(Uuid::now_v7())
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(iface_a)
    .bind(&secret_field)
    .bind(secret_id)
    .execute(&pool)
    .await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-vmifw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 vmifw create {writer}"),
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
            &format!("pip368 vmifw refs {writer}"),
            &[vm_a, vm_hidden, policy_readable],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(writer, &format!("pip368 vmifw ct {writer}"), vm_a),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 vmifw update {writer}"),
            &["UPDATE"],
            &[iface_a],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 vmifw delete {writer}"),
            &["DELETE"],
            &[iface_del],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    // Required VM: an unreadable VM refuses the create and stores nothing.
    let hidden_name = format!("pip368vmifw-{suffix}-hidden");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        VM_INTERFACES,
        Some(json!({
            "virtual_machine_id": vm_hidden.to_string(),
            "name": hidden_name,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable VM refuses the create"
    );
    assert_eq!(vm_interface_count_named(&pool, &hidden_name).await?, 0);

    // A newly attached VLAN-translation policy needs its own Read.
    let policy_name = format!("pip368vmifw-{suffix}-p");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        VM_INTERFACES,
        Some(json!({
            "virtual_machine_id": vm_a.to_string(),
            "name": policy_name,
            "vlan_translation_policy_id": policy_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable reference refuses the create"
    );
    assert_eq!(vm_interface_count_named(&pool, &policy_name).await?, 0);

    // A VM with its Inventory row readable but only a Device connection-target
    // grant is refused: the typed host ceiling is decided for that VM, never
    // guessed from an id or satisfied by another host's grant.
    let (device_only, device_only_name) = seed_restricted_user(&pool, "pip368-vmifw-dev").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            device_only,
            &format!("pip368 vmifw dev create {device_only}"),
            &["CREATE"],
            &[],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            device_only,
            &format!("pip368 vmifw dev refs {device_only}"),
            &[vm_hidden],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(
            device_only,
            &format!("pip368 vmifw dev ct {device_only}"),
            device,
        ),
    )
    .await?;
    let device_only_cookie = login(&harness.app, &device_only_name).await?;
    let device_only_iface_name = format!("pip368vmifw-{suffix}-devct");
    let (status, _) = request(
        &harness.app,
        &device_only_cookie,
        "POST",
        VM_INTERFACES,
        Some(json!({
            "virtual_machine_id": vm_hidden.to_string(),
            "name": device_only_iface_name,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a Device connection-target grant does not authorize a VM host"
    );
    assert_eq!(
        vm_interface_count_named(&pool, &device_only_iface_name).await?,
        0
    );

    // Authorized create: required VM plus readable reference, exact echo.
    let created_name = format!("pip368vmifw-{suffix}-new");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        VM_INTERFACES,
        Some(json!({
            "virtual_machine_id": vm_a.to_string(),
            "name": created_name,
            "enabled": false,
            "mtu": 1500,
            "mode": "access",
            "description": "created",
            "vlan_translation_policy_id": policy_readable.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert_eq!(created["virtual_machine_id"], json!(vm_a.to_string()));
    assert_eq!(created["virtual_machine_name"], json!(vm_a_name.as_str()));
    assert_eq!(created["enabled"], json!(false));
    assert_eq!(created["mtu"], json!(1500));
    assert_eq!(created["mode"], json!("access"));
    assert_eq!(created["description"], json!("created"));
    assert_eq!(
        created["vlan_translation_policy_id"],
        json!(policy_readable.to_string())
    );
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    assert_eq!(vm_interface_count_named(&pool, &created_name).await?, 1);
    let stored_tags: Vec<String> =
        sqlx::query_scalar("SELECT tags FROM virtualization_vminterface WHERE id = $1")
            .bind(created_id)
            .fetch_one(&pool)
            .await?;
    assert!(
        stored_tags.is_empty(),
        "tags come from import/sync, not this payload: {stored_tags:?}"
    );
    let stored_document: Value = sqlx::query_scalar(
        "SELECT custom_field_data FROM virtualization_vminterface WHERE id = $1",
    )
    .bind(created_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored_document,
        json!({}),
        "the public create payload carries no custom-field write"
    );

    // Update needs its own action only (no standalone VMInterface Read), the
    // payload has no host field, and the stored tags/document/binding survive.
    let renamed = format!("pip368vmifw-{suffix}-renamed");
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{VM_INTERFACES}/{iface_a}"),
        Some(json!({"virtual_machine_id": Uuid::now_v7().to_string(), "name": renamed})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update: {updated}");
    assert_eq!(updated["name"], json!(renamed.as_str()));
    assert_eq!(updated["virtual_machine_id"], json!(vm_a.to_string()));
    let stored_vm: Uuid = sqlx::query_scalar(
        "SELECT virtual_machine_id FROM virtualization_vminterface WHERE id = $1",
    )
    .bind(iface_a)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored_vm, vm_a, "an update cannot move the host");
    let stored_tags: Vec<String> =
        sqlx::query_scalar("SELECT tags FROM virtualization_vminterface WHERE id = $1")
            .bind(iface_a)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_tags, vec![keep_tag_text.clone()]);
    let stored_document: Value = sqlx::query_scalar(
        "SELECT custom_field_data FROM virtualization_vminterface WHERE id = $1",
    )
    .bind(iface_a)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored_document, imported_document);
    let secret_bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding \
         WHERE consumer_type = $2 AND consumer_id = $1 AND field_key = $3",
    )
    .bind(iface_a)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        secret_bindings, 1,
        "an interface patch never retires a stored secret binding"
    );

    // A newly attached unreadable policy is refused; the stored one is unchanged.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{VM_INTERFACES}/{iface_a}"),
        Some(json!({"vlan_translation_policy_id": policy_hidden.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a newly attached unreadable policy is refused"
    );
    let stored_policy: Option<Uuid> = sqlx::query_scalar(
        "SELECT vlan_translation_policy_id FROM virtualization_vminterface WHERE id = $1",
    )
    .bind(iface_a)
    .fetch_one(&pool)
    .await?;
    assert!(stored_policy.is_none(), "a refused write stores nothing");

    // Exact scaling and omission: mtu/mode set, then preserved by a name-only
    // patch that does not name them.
    let (status, scaled) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{VM_INTERFACES}/{iface_a}"),
        Some(json!({"mtu": 9000, "mode": "trunk"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "exact scaling: {scaled}");
    assert_eq!(scaled["mtu"], json!(9000));
    assert_eq!(scaled["mode"], json!("trunk"));
    let (status, omitted) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{VM_INTERFACES}/{iface_a}"),
        Some(json!({"description": "omitted-preserves"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "omission: {omitted}");
    assert_eq!(
        omitted["mtu"],
        json!(9000),
        "omission preserves the stored scalar"
    );
    assert_eq!(omitted["mode"], json!("trunk"));

    // A second writer with Update only: the mutation is allowed, the VM label is a
    // CURRENT read and is withheld, an unchanged policy needs no new Read, and an
    // explicit clear needs none either.
    let (masker, masker_name) = seed_restricted_user(&pool, "pip368-vmifw-mask").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            masker,
            &format!("pip368 vmifw mask update {masker}"),
            &["UPDATE"],
            &[iface_a],
        ),
    )
    .await?;
    let masker_cookie = login(&harness.app, &masker_name).await?;
    // Attach a policy first, so the unchanged/cleared cases have a stored value.
    let (status, attached) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{VM_INTERFACES}/{iface_a}"),
        Some(json!({"vlan_translation_policy_id": policy_readable.to_string()})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "policy attach: {attached}");
    assert_eq!(
        attached["vlan_translation_policy_id"],
        json!(policy_readable.to_string())
    );
    let (status, masked) = request(
        &harness.app,
        &masker_cookie,
        "PUT",
        &format!("{VM_INTERFACES}/{iface_a}"),
        Some(json!({"description": format!("masked-{suffix}")})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only echo: {masked}");
    assert_eq!(
        masked["virtual_machine_id"],
        json!(vm_a.to_string()),
        "the structural host id survives a hidden label"
    );
    assert!(
        masked["virtual_machine_name"].is_null(),
        "an unreadable VM label is withheld on the current echo: {masked}"
    );
    let (status, same_policy) = request(
        &harness.app,
        &masker_cookie,
        "PUT",
        &format!("{VM_INTERFACES}/{iface_a}"),
        Some(json!({"vlan_translation_policy_id": policy_readable.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an explicit unchanged policy needs no new read: {same_policy}"
    );
    assert_eq!(
        same_policy["vlan_translation_policy_id"],
        json!(policy_readable.to_string())
    );
    let (status, cleared) = request(
        &harness.app,
        &masker_cookie,
        "PUT",
        &format!("{VM_INTERFACES}/{iface_a}"),
        Some(json!({"vlan_translation_policy_id": null})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an explicit clear needs no reference read: {cleared}"
    );
    assert!(
        cleared["vlan_translation_policy_id"].is_null(),
        "explicit null clears the policy"
    );
    let (status, _) = request(
        &harness.app,
        &masker_cookie,
        "PUT",
        &format!("{VM_INTERFACES}/{iface_a}"),
        Some(json!({"vlan_translation_policy_id": policy_readable.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a newly attached policy still needs its read"
    );

    // Delete is its own decision; a missing row keeps the idempotent 204 contract.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{VM_INTERFACES}/{iface_del}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM virtualization_vminterface WHERE id = $1")
            .bind(iface_del)
            .fetch_one(&pool)
            .await?;
    assert_eq!(remaining, 0, "the stored row is removed");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{VM_INTERFACES}/{iface_del}"),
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
        &format!("{VM_INTERFACES}/{iface_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");

    // Bulk create keeps the batch/savepoint contract: one refused item and one
    // real constraint failure roll back alone while the allowed items commit.
    let bulk_ok_1 = format!("pip368bulk-{suffix}-1");
    let bulk_denied = format!("pip368bulk-{suffix}-denied");
    let bulk_too_long = format!("pip368bulk-{suffix}-{}", "x".repeat(64));
    let bulk_ok_2 = format!("pip368bulk-{suffix}-2");
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{VM_INTERFACES}/bulk"),
        Some(json!({
            "items": [
                {"virtual_machine_id": vm_a.to_string(), "name": bulk_ok_1},
                {"virtual_machine_id": vm_a.to_string(), "name": bulk_too_long},
                {"virtual_machine_id": vm_hidden.to_string(), "name": bulk_denied},
                {"virtual_machine_id": vm_a.to_string(), "name": bulk_ok_2},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(2));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(2));
    assert_eq!(vm_interface_count_named(&pool, &bulk_ok_1).await?, 1);
    assert_eq!(vm_interface_count_named(&pool, &bulk_ok_2).await?, 1);
    assert_eq!(
        vm_interface_count_named(&pool, &bulk_denied).await?,
        0,
        "a refused item leaves no partial row"
    );
    let bulk_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM virtualization_vminterface WHERE name LIKE $1")
            .bind(format!("pip368bulk-{suffix}-%"))
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        bulk_rows, 2,
        "only the two allowed items persisted; the constraint failure and the refused item wrote nothing"
    );

    // A caller without Create has no rows written; the chosen envelope is the
    // existing per-item bulk result (200 plus one error per item), not a 403.
    let (no_create, no_create_name) = seed_restricted_user(&pool, "pip368-vmifw-nc").await?;
    let _ = no_create;
    let no_create_cookie = login(&harness.app, &no_create_name).await?;
    let no_create_item = format!("pip368vmifw-{suffix}-no-create");
    let (status, no_create_bulk) = request(
        &harness.app,
        &no_create_cookie,
        "POST",
        &format!("{VM_INTERFACES}/bulk"),
        Some(json!({
            "items": [
                {"virtual_machine_id": vm_a.to_string(), "name": no_create_item},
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
        vm_interface_count_named(&pool, &no_create_item).await?,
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
            "name": format!("pip368 vmifw wait token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{iface_a}")},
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
        sqlx::query_scalar("SELECT name FROM virtualization_vminterface WHERE id = $1")
            .bind(iface_a)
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
        .uri(format!("{VM_INTERFACES}/{iface_a}"))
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
        sqlx::query_scalar("SELECT description FROM virtualization_vminterface WHERE id = $1")
            .bind(iface_a)
            .fetch_one(&pool)
            .await?;
    assert!(
        !stored_description.starts_with("must-not-persist"),
        "the denied write stored nothing"
    );
    let name_after: String =
        sqlx::query_scalar("SELECT name FROM virtualization_vminterface WHERE id = $1")
            .bind(iface_a)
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
/// stale rows/labels.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vm_interface_bulk_replays_earlier_candidates_before_commit() -> TestResult {
    eprintln!("vmiflate: starting isolated fixture");
    let harness = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        isolated_app::harness("pip368_vmiflate", 8),
    )
    .await
    .map_err(|_| "vmiflate: fixture setup exceeded 60 seconds")??;
    eprintln!("vmiflate: fixture ready");
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (vm_a, vm_a_name) = seed_virtual_machine(&pool, &format!("p368late-{suffix}-a")).await?;
    let (vm_b, _) = seed_virtual_machine(&pool, &format!("p368late-{suffix}-b")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-vmiflate").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 late create {writer}"),
            &["CREATE"],
            &[],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(writer, &format!("pip368 late refs {writer}"), &[vm_a, vm_b]),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(writer, &format!("pip368 late ct a {writer}"), vm_a),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(writer, &format!("pip368 late ct b {writer}"), vm_b),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 late token {suffix}"),
            "scopes": [
                {"action": "create", "resource_type": "inventory"},
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{vm_a}")},
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{vm_b}")},
                {"action": "read", "resource_type": "connection_target"},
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

    eprintln!("vmiflate: principals and token ready");
    let first = format!("pip368late-{suffix}-1");
    let second = format!("pip368late-{suffix}-2");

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
        {"virtual_machine_id": vm_a.to_string(), "name": first},
        {"virtual_machine_id": vm_b.to_string(), "name": second},
    ]})
    .to_string();
    let pending = axum::http::Request::builder()
        .method("POST")
        .uri(format!("{VM_INTERFACES}/bulk"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(axum::body::Body::from(body))
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let app: Router = harness.app.clone();
    let waiting = tokio::spawn(async move { app.oneshot(pending).await });
    eprintln!("vmiflate: awaiting second-reference blocker");

    // Observe the writer blocked on VM B's row on the holder's own connection:
    // observation must not queue behind the writer. The blocked backend is the one
    // pg_blocking_pids reports against the holder while it runs the second item's
    // typed VM reference `FOR SHARE`. Confirm the same backend already reached the
    // first insert by holding the table write lock on virtualization_vminterface.
    let _blocked_pid: i32 = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            // The holder transaction caches activity snapshots; refresh it so the
            // probe can observe the writer entering its later row-lock wait.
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
                           AND l.relation = 'virtualization_vminterface'::regclass)",
                )
                .bind(pid)
                .fetch_one(&mut *holder)
                .await?;
                if inserted {
                    return Ok::<i32, sqlx::Error>(pid);
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;

    eprintln!("vmiflate: second-reference blocker and prefix insert observed");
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
    eprintln!("vmiflate: scope narrowed and holder released");

    let response = match tokio::time::timeout(std::time::Duration::from_secs(20), waiting).await?? {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let denial_status = response.status();
    eprintln!("vmiflate: bulk response received ({denial_status})");
    let denial_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let denial: Value = serde_json::from_slice(&denial_bytes)?;
    // Read the persisted prefix before the status assertion, so a wrong 200 with a
    // committed row is distinguishable from an arbitrary response error.
    let committed_first: i64 = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        sqlx::query_scalar("SELECT count(*) FROM virtualization_vminterface WHERE name = $1")
            .bind(&first)
            .fetch_one(&pool),
    )
    .await
    .map_err(|_| "vmiflate: prefix-count read exceeded 10 seconds")??;
    let committed: i64 = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        sqlx::query_scalar("SELECT count(*) FROM virtualization_vminterface WHERE name = ANY($1)")
            .bind(vec![first.clone(), second.clone()])
            .fetch_one(&pool),
    )
    .await
    .map_err(|_| "vmiflate: batch-count read exceeded 10 seconds")??;
    eprintln!("vmiflate: committed prefix={committed_first}, total={committed}");
    let created = denial["created"].as_array().map(Vec::len);
    assert_eq!(
        committed_first, 0,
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
    assert!(
        !denial.to_string().contains(&vm_a_name),
        "the refused batch leaks no label: {denial}"
    );
    assert_eq!(
        committed, 0,
        "the abandoned batch commits neither the earlier inserted row nor its sibling"
    );

    eprintln!("vmiflate: assertions passed; tearing down fixture");
    // Bound the fixture teardown, so a stuck pool/database drop cannot turn this
    // case into an unbounded hang after its assertions have already been read.
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        isolated_app::shutdown(harness),
    )
    .await??;
    Ok(())
}
