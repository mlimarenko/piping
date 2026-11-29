//! PIP-368: L2VPN terminations (`vpn.l2vpntermination`) are read through the
//! caller's typed Inventory row predicate, and the two hydrated labels — the
//! parent L2VPN's `name` and the assigned endpoint's label — are each decided by
//! their own class read. A Device-hosted `dcim.interface` additionally needs the
//! Device Inventory read ANDed with the `Read × CONNECTION_TARGET` ceiling; a
//! device-less interface needs only its own class read; a
//! `virtualization.vminterface` needs its own class read plus its
//! VirtualMachine's Inventory and connection-target ceiling; an `ipam.vlan` has no
//! host at all.
//!
//! The route mount is `/api/v1/inventory/l2vpn-terminations`. The class is a
//! registered coarse public type, so the fixtures below use ordinary resource-
//! and object-scoped policies; the matrix is unchanged.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::custom_fields::domain::{
    CustomFieldType, FilterLogic, NewCustomFieldDefinition, UiEditable, UiVisible,
};
use serde_json::{Map, Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const TERMINATIONS: &str = "/api/v1/inventory/l2vpn-terminations";
const L2VPNS: &str = "/api/v1/inventory/l2vpns";
const POLICIES: &str = "/api/v1/admin/access-control/policies";
const SECRET_VALUE: &str = "pip368-l2vpnterm-managed-secret";

/// The exact termination surface: the row id, the structural parent id, the two
/// scoped labels and the payload columns. `l2vpn_name` is nullable because its
/// parent read is its own decision.
const TERMINATION_KEYS: [&str; 8] = [
    "assigned_object",
    "created",
    "custom_fields",
    "id",
    "l2vpn_id",
    "l2vpn_name",
    "last_updated",
    "tags",
];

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

/// One `Read` policy for `user` over the given resource types and resource
/// patterns.
fn read_policy(
    user: Uuid,
    name: &str,
    effect: &str,
    resource_types: &[&str],
    resources: Vec<String>,
) -> Value {
    json!({
        "name": name,
        "effect": effect,
        "actions": ["READ"],
        "resource_types": resource_types,
        "resources": resources,
        "subjects": [format!("user:{user}")],
        "enabled": true,
    })
}

async fn publish_policy(app: &Router, admin: &str, body: &Value) -> TestResult<()> {
    let payload = body.to_string();
    let (status, response) = common::request_with_auth(
        app,
        "POST",
        POLICIES,
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if !status.is_success() {
        return Err(format!("policy create answered {status}: {response:?}").into());
    }
    Ok(())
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

/// An Inventory label read on one object, or on every object.
fn inventory_read(user: Uuid, name: &str, ids: &[Uuid]) -> Value {
    let resources = if ids.is_empty() {
        vec!["*".to_string()]
    } else {
        ids.iter().map(|id| format!("inventory:{id}")).collect()
    };
    read_policy(user, name, "allow", &["inventory"], resources)
}

/// The canonical `Read × CONNECTION_TARGET` grant on exactly one host, so the
/// ceiling controls are per-host rather than per-family.
fn connection_read(user: Uuid, name: &str, id: Uuid) -> Value {
    read_policy(
        user,
        name,
        "allow",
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

/// A withheld endpoint label must be a real 200 body with the structural
/// reference intact, never the shape of an error payload.
fn assert_withheld_endpoint(
    body: &Value,
    termination: Uuid,
    object_type: &str,
    object_id: Uuid,
    why: &str,
) {
    assert_eq!(
        body["id"],
        json!(termination.to_string()),
        "a withheld label is still a successful read ({why}): {body}"
    );
    assert!(
        body["code"].is_null(),
        "a withheld label is a row, never an error payload ({why}): {body}"
    );
    assert_eq!(
        body["assigned_object"]["object_type"],
        json!(object_type),
        "the endpoint type stays structural ({why}): {body}"
    );
    assert_eq!(
        body["assigned_object"]["object_id"],
        json!(object_id.to_string()),
        "the endpoint id stays structural ({why}): {body}"
    );
    assert!(
        body["assigned_object"]["label"].is_null(),
        "the label must stay withheld ({why}): {body}"
    );
}

async fn seed_device(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let (device, _) = common::seed_device(pool, prefix).await?;
    Ok((device, format!("{prefix}-device")))
}

/// A real `dcim_interface`; `device_id` is `NULL` for the device-less case.
async fn seed_interface(
    pool: &sqlx::PgPool,
    device: Option<Uuid>,
    prefix: &str,
) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-if-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_interface (id, custom_field_data, name, label, description, \
         mark_connected, enabled, _name, type, mgmt_only, device_id) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', false, true, $2, 'virtual', false, $3)",
    )
    .bind(id)
    .bind(&name)
    .bind(device)
    .execute(pool)
    .await?;
    Ok((id, name))
}

async fn seed_virtual_machine(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO virtualization_virtualmachine (id,name,custom_field_data,status,comments,\
         description,interface_count,virtual_disk_count,serial,start_on_boot) \
         VALUES ($1,$2,'{}','active','','',0,0,'','default')",
    )
    .bind(id)
    .bind(format!("{prefix}-vm-{}", unique_suffix()))
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_vm_interface(
    pool: &sqlx::PgPool,
    vm: Uuid,
    prefix: &str,
) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-vif-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO virtualization_vminterface (id, virtual_machine_id, name, _name, \
         description, enabled, custom_field_data) VALUES ($1,$2,$3,$3,'',true,'{}'::jsonb)",
    )
    .bind(id)
    .bind(vm)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok((id, name))
}

async fn seed_vlan(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let suffix = unique_suffix();
    let vid = i16::from_str_radix(&suffix[suffix.len() - 3..], 16).unwrap_or(0) % 3000 + 10;
    let name = format!("{prefix}-vlan-{suffix}");
    sqlx::query(
        "INSERT INTO ipam_vlan (id, custom_field_data, vid, name, status, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, 'active', '', '')",
    )
    .bind(id)
    .bind(vid)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok((id, name))
}

async fn create_parent(app: &Router, cookie: &str, suffix: &str) -> TestResult<(Uuid, String)> {
    let name = format!("l2t-parent-{suffix}");
    let (status, created) = request(
        app,
        cookie,
        "POST",
        L2VPNS,
        Some(json!({
            "name": name,
            "slug": format!("l2t-parent-{suffix}"),
            "type": "vpls",
            "status": "active",
        })),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("parent create answered {status}: {created}").into());
    }
    Ok((
        Uuid::parse_str(created["id"].as_str().ok_or("parent id")?)?,
        name,
    ))
}

async fn create_termination(
    app: &Router,
    cookie: &str,
    parent: Uuid,
    object_type: &str,
    object_id: Uuid,
) -> TestResult<Uuid> {
    let (status, created) = request(
        app,
        cookie,
        "POST",
        TERMINATIONS,
        Some(json!({
            "l2vpn_id": parent.to_string(),
            "assigned_object": {
                "object_type": object_type,
                "object_id": object_id.to_string(),
            },
        })),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("termination create answered {status}: {created}").into());
    }
    Ok(Uuid::parse_str(
        created["id"].as_str().ok_or("termination id")?,
    )?)
}

async fn seed_custom_field(
    state: &piping_backend::app::AppState,
    field: &str,
    is_secret: bool,
) -> TestResult {
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type \
         WHERE app_label = 'vpn' AND model = 'l2vpntermination'",
    )
    .fetch_one(&state.db_pool)
    .await?;
    state
        .services
        .custom_field_definitions
        .create(NewCustomFieldDefinition {
            name: field.to_owned(),
            label: field.to_owned(),
            field_type: CustomFieldType::Text,
            description: String::new(),
            group_name: String::new(),
            required: false,
            enforce_unique: false,
            is_secret,
            default_value: None,
            weight: 100,
            validation_minimum: None,
            validation_maximum: None,
            validation_regex: String::new(),
            validation_schema: None,
            choice_set_id: None,
            related_object_type_id: None,
            related_object_filter: None,
            ui_visible: UiVisible::Always,
            ui_editable: UiEditable::Yes,
            is_cloneable: false,
            search_weight: 1000,
            filter_logic: FilterLogic::Loose,
            object_types: vec![content_type_id],
            applicability: Default::default(),
        })
        .await?;
    Ok(())
}

/// Store both fields through the production value services: the public one in the
/// row document, the managed secret as intents against the secrets context.
async fn seed_values(
    state: &piping_backend::app::AppState,
    entity: Uuid,
    public_field: &str,
    secret_field: &str,
) -> TestResult {
    let mut set = Map::new();
    set.insert(public_field.to_owned(), json!("pip368-public-termination"));
    set.insert(secret_field.to_owned(), json!(SECRET_VALUE));
    let outcome = state
        .services
        .custom_field_values
        .write_for_entity_token("vpn.l2vpntermination", &set, Default::default())
        .await?;
    sqlx::query("UPDATE vpn_l2vpntermination SET custom_field_data = $2 WHERE id = $1")
        .bind(entity)
        .bind(&outcome.custom_field_data)
        .execute(&state.db_pool)
        .await?;
    state
        .services
        .custom_field_values
        .apply_secret_intents(entity, outcome.secret_intents)
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn l2vpn_termination_read_scope_labels_and_masked_custom_fields() -> TestResult {
    let harness = isolated_app::harness("pip368_l2t", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, _) = seed_device(&pool, "l2t-a").await?;
    let (device_b, _) = seed_device(&pool, "l2t-b").await?;
    let (interface_a, interface_a_name) = seed_interface(&pool, Some(device_a), "l2t-a").await?;
    let (interface_b, interface_b_name) = seed_interface(&pool, Some(device_b), "l2t-b").await?;
    let (interface_none, interface_none_name) = seed_interface(&pool, None, "l2t-n").await?;
    let virtual_machine = seed_virtual_machine(&pool, "l2t").await?;
    let (vm_interface, vm_interface_name) =
        seed_vm_interface(&pool, virtual_machine, "l2t").await?;
    let (vlan, vlan_name) = seed_vlan(&pool, "l2t").await?;

    let (parent, parent_name) = create_parent(&harness.app, &harness.cookie, &suffix).await?;
    let term_a = create_termination(
        &harness.app,
        &harness.cookie,
        parent,
        "dcim.interface",
        interface_a,
    )
    .await?;
    let term_b = create_termination(
        &harness.app,
        &harness.cookie,
        parent,
        "dcim.interface",
        interface_b,
    )
    .await?;
    let term_none = create_termination(
        &harness.app,
        &harness.cookie,
        parent,
        "dcim.interface",
        interface_none,
    )
    .await?;
    let term_vm = create_termination(
        &harness.app,
        &harness.cookie,
        parent,
        "virtualization.vminterface",
        vm_interface,
    )
    .await?;
    let term_vlan =
        create_termination(&harness.app, &harness.cookie, parent, "ipam.vlan", vlan).await?;
    let all_terminations = [term_a, term_b, term_none, term_vm, term_vlan];

    // The admin read is the full canonical projection: exact key set, structural
    // references and both resolved labels.
    let (status, admin_detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{TERMINATIONS}/{term_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "admin detail: {admin_detail}");
    assert_eq!(response_keys(&admin_detail), TERMINATION_KEYS.to_vec());
    assert_eq!(admin_detail["l2vpn_id"], json!(parent.to_string()));
    assert_eq!(admin_detail["l2vpn_name"], json!(parent_name.as_str()));
    assert_eq!(
        admin_detail["assigned_object"]["object_type"],
        json!("dcim.interface")
    );
    assert_eq!(
        admin_detail["assigned_object"]["object_id"],
        json!(interface_a.to_string())
    );
    assert_eq!(
        admin_detail["assigned_object"]["label"],
        json!(interface_a_name.as_str())
    );

    // The child rows alone: every termination is visible, each label is withheld,
    // and every structural reference survives.
    let (reader, reader_username) = seed_restricted_user(&pool, "pip368-l2t").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 l2t rows {reader}"),
            &all_terminations,
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let (status, child_only) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the child grants answer a page");
    assert_eq!(total(&child_only), 5, "the child grants see every row");
    let row = item(&child_only, term_a);
    assert!(
        row["l2vpn_name"].is_null(),
        "the parent label needs its own read"
    );
    assert_eq!(row["l2vpn_id"], json!(parent.to_string()));
    assert_eq!(
        row["assigned_object"]["object_id"],
        json!(interface_a.to_string())
    );
    assert!(
        row["assigned_object"]["label"].is_null(),
        "the endpoint label needs its own read: {row}"
    );

    // The parent label is independent of the child rows and of the endpoints.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(reader, &format!("pip368 l2t parent {reader}"), &[parent]),
    )
    .await?;
    let (status, with_parent) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&with_parent), 5);
    assert_eq!(
        item(&with_parent, term_a)["l2vpn_name"],
        json!(parent_name.as_str()),
        "the readable parent resolves its label"
    );
    assert!(
        item(&with_parent, term_a)["assigned_object"]["label"].is_null(),
        "the parent read does not imply an endpoint read"
    );

    // Interface class read only: the visible interface resolves, its siblings and
    // the device-less row stay masked.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 l2t interface a {reader}"),
            &[interface_a],
        ),
    )
    .await?;
    // The interface class read alone does not disclose a Device-hosted interface
    // label: the host leg is still missing.
    let (status, iface_only) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{term_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "withheld label stays a 200 read");
    assert_withheld_endpoint(
        &iface_only,
        term_a,
        "dcim.interface",
        interface_a,
        "a device-hosted interface also needs its Device host",
    );

    // Device Inventory read present, connection-target ceiling absent: still
    // withheld. Both legs are proved independently.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 l2t device a {reader}"),
            &[device_a],
        ),
    )
    .await?;
    let (status, host_inventory_only) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{term_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_withheld_endpoint(
        &host_inventory_only,
        term_a,
        "dcim.interface",
        interface_a,
        "without the connection-target ceiling the host does not admit the label",
    );

    // The exact ceiling for that one host admits it.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(reader, &format!("pip368 l2t device ct {reader}"), device_a),
    )
    .await?;
    let (status, host_allowed) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{term_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        host_allowed["assigned_object"]["label"],
        json!(interface_a_name.as_str()),
        "an allowed Device Inventory read plus its exact ceiling admits the label"
    );

    // Scoped-ceiling sibling control: both interfaces readable and the sibling
    // host carries only the connection-target grant, not its Inventory read. The
    // exact ceiling for device_a must not admit device_b.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 l2t interface b {reader}"),
            &[interface_b],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(
            reader,
            &format!("pip368 l2t device b ct {reader}"),
            device_b,
        ),
    )
    .await?;
    let (status, host_denied) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{term_b}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_withheld_endpoint(
        &host_denied,
        term_b,
        "dcim.interface",
        interface_b,
        "a sibling Device ceiling must not admit this host's label",
    );

    // A device-less interface needs no host gate at all.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 l2t interface none {reader}"),
            &[interface_none],
        ),
    )
    .await?;
    let (status, no_host) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{term_none}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        no_host["assigned_object"]["label"],
        json!(interface_none_name.as_str()),
        "a device-less interface needs only its own class read"
    );
    assert_eq!(
        no_host["assigned_object"]["object_type"],
        json!("dcim.interface")
    );

    // VM-hosted virtual interface: own class read, then the VirtualMachine's
    // Inventory read, then its exact connection-target ceiling.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 l2t vminterface {reader}"),
            &[vm_interface],
        ),
    )
    .await?;
    let (status, vm_iface_only) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{term_vm}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_withheld_endpoint(
        &vm_iface_only,
        term_vm,
        "virtualization.vminterface",
        vm_interface,
        "the VirtualMachine read is required for a VM-hosted interface",
    );

    // The Device's ceiling grant must not authorize the VM hop; the VM Inventory
    // read alone is not enough either.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 l2t vm {reader}"),
            &[virtual_machine],
        ),
    )
    .await?;
    let (status, vm_inventory_only) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{term_vm}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_withheld_endpoint(
        &vm_inventory_only,
        term_vm,
        "virtualization.vminterface",
        vm_interface,
        "without the VirtualMachine ceiling the label stays withheld",
    );

    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(
            reader,
            &format!("pip368 l2t vm ct {reader}"),
            virtual_machine,
        ),
    )
    .await?;
    let (status, vm_allowed) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{term_vm}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        vm_allowed["assigned_object"]["label"],
        json!(vm_interface_name.as_str()),
        "the VM-hosted endpoint resolves with its own host authority"
    );

    // VLAN: own Inventory read only, no host and no ceiling.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(reader, &format!("pip368 l2t vlan {reader}"), &[vlan]),
    )
    .await?;
    let (status, vlan_row) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{term_vlan}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        vlan_row["assigned_object"]["label"],
        json!(vlan_name.as_str()),
        "a VLAN label needs only its own class read"
    );
    assert_eq!(
        vlan_row["assigned_object"]["object_type"],
        json!("ipam.vlan")
    );

    // Search and paging share the visible candidates and the label-aware search
    // set: a hidden label can neither be matched nor counted.
    let hidden_search = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?search={}&limit=100", interface_b_name),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&hidden_search),
        0,
        "an unreadable endpoint name must not be searchable"
    );
    let visible_search = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?search={}&limit=100", interface_a_name),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&visible_search),
        1,
        "the readable label is searchable"
    );
    assert_eq!(item_ids(&visible_search), vec![term_a.to_string()]);
    let empty_offset = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?limit=1&offset=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&empty_offset),
        5,
        "an empty page keeps the visible total"
    );
    assert!(item_ids(&empty_offset).is_empty());
    let filtered = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?l2vpn_id={parent}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&filtered), 5);
    let type_filtered = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?assigned_object_type=ipam.vlan&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&type_filtered), 1);
    assert_eq!(item_ids(&type_filtered), vec![term_vlan.to_string()]);

    // Completing the sibling pair: once the second Device's Inventory read joins
    // its existing ceiling grant, that interface label resolves too — the earlier
    // withholding was authority, not a broken projection.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 l2t device b {reader}"),
            &[device_b],
        ),
    )
    .await?;
    let (status, sibling_allowed) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{term_b}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        sibling_allowed["assigned_object"]["label"],
        json!(interface_b_name.as_str()),
        "the second host's own Inventory and ceiling admit its label"
    );

    // The exact child object grant: one row, its own detail, masked labels, and a
    // sibling that reads as missing. A body with no grant at all is refused.
    let (object_user, object_username) = seed_restricted_user(&pool, "pip368-l2t-obj").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            object_user,
            &format!("pip368 l2t object {object_user}"),
            &[term_a],
        ),
    )
    .await?;
    let object_cookie = login(&harness.app, &object_username).await?;
    let single_page = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{TERMINATIONS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&single_page), 1);
    assert_eq!(item_ids(&single_page), vec![term_a.to_string()]);
    let (status, single) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{TERMINATIONS}/{term_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the granted object reads: {single}");
    assert_eq!(response_keys(&single), TERMINATION_KEYS.to_vec());
    assert_eq!(single["id"], json!(term_a.to_string()));
    assert!(single["l2vpn_name"].is_null());
    assert_eq!(
        single["assigned_object"]["object_type"],
        json!("dcim.interface")
    );
    assert_eq!(
        single["assigned_object"]["object_id"],
        json!(interface_a.to_string())
    );
    assert!(single["assigned_object"]["label"].is_null());
    let (status, _) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{TERMINATIONS}/{term_b}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an object outside the grant reads as missing"
    );

    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-l2t-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(&harness.app, &none_cookie, "GET", TERMINATIONS, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no read grant is refused");
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{TERMINATIONS}/{term_a}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the detail read is refused by the same decision"
    );

    // A read-scoped personal token narrows the same candidate set.
    let (status, token_body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 l2t read token {suffix}"),
            "scopes": [{
                "action": "read",
                "resource_type": "inventory",
                "resource_pattern": format!("inventory:{term_vlan}"),
            }],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "read-scoped token creation");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{TERMINATIONS}?limit=100"),
        None,
        None,
        Some(&bearer),
    )
    .await?;
    let pat_page: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the PAT collection read: {pat_page}"
    );
    assert_eq!(total(&pat_page), 1);
    assert_eq!(item_ids(&pat_page), vec![term_vlan.to_string()]);
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{TERMINATIONS}/{term_a}"),
        None,
        None,
        Some(&bearer),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an object outside the token ceiling reads as missing: {}",
        String::from_utf8_lossy(&bytes)
    );

    // The canonical masked custom-field projection on list and detail, with the
    // stored document and the managed secret untouched by the reads.
    let public_field = format!("pip368_tpublic_{suffix}");
    let secret_field = format!("pip368_tsecret_{suffix}");
    seed_custom_field(&harness.state, &public_field, false).await?;
    seed_custom_field(&harness.state, &secret_field, true).await?;
    seed_values(&harness.state, term_a, &public_field, &secret_field).await?;
    let document: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM vpn_l2vpntermination WHERE id = $1")
            .bind(term_a)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        document[secret_field.as_str()],
        Value::Null,
        "the row document stores no managed secret"
    );
    let ciphertext: String = sqlx::query_scalar(
        "SELECT ss.encrypted_value FROM secrets_store ss \
         JOIN secret_usage_binding b ON b.secret_id = ss.secret_id \
         WHERE b.consumer_type = 'inventory_custom_field' AND b.consumer_id = $1 \
           AND b.field_key = $2",
    )
    .bind(term_a)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    let binding_before: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        "SELECT max(b.updated_at) FROM secret_usage_binding b \
         WHERE b.consumer_type = 'inventory_custom_field' AND b.consumer_id = $1",
    )
    .bind(term_a)
    .fetch_one(&pool)
    .await?;

    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{term_a}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "detail with custom fields: {detail}"
    );
    assert_eq!(
        detail["custom_fields"][public_field.as_str()],
        json!("pip368-public-termination")
    );
    assert_eq!(
        detail["custom_fields"][secret_field.as_str()],
        json!("****"),
        "the managed secret stays masked: {detail}"
    );
    let page = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        item(&page, term_a)["custom_fields"],
        detail["custom_fields"],
        "the list and detail project the same masked map"
    );
    let ciphertext_after: String = sqlx::query_scalar(
        "SELECT ss.encrypted_value FROM secrets_store ss \
         JOIN secret_usage_binding b ON b.secret_id = ss.secret_id \
         WHERE b.consumer_type = 'inventory_custom_field' AND b.consumer_id = $1 \
           AND b.field_key = $2",
    )
    .bind(term_a)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        ciphertext_after, ciphertext,
        "a read rewrites no ciphertext"
    );
    let binding_after: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        "SELECT max(b.updated_at) FROM secret_usage_binding b \
         WHERE b.consumer_type = 'inventory_custom_field' AND b.consumer_id = $1",
    )
    .bind(term_a)
    .fetch_one(&pool)
    .await?;
    assert_eq!(binding_after, binding_before);
    let document_after: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM vpn_l2vpntermination WHERE id = $1")
            .bind(term_a)
            .fetch_one(&pool)
            .await?;
    assert_eq!(document_after, document);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Park a writer on the owning hardware-graph lock and return the holder's pid.
async fn hold_hardware_graph(
    holder: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> TestResult<i32> {
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut **holder)
        .await?;
    Ok(sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut **holder)
        .await?)
}

async fn await_waiting_on(pool: &sqlx::PgPool, holder_pid: i32) -> TestResult {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                 WHERE l.locktype = 'advisory' AND NOT l.granted \
                   AND $1 = ANY(pg_blocking_pids(l.pid)))",
            )
            .bind(holder_pid)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    Ok(())
}

async fn termination_count(pool: &sqlx::PgPool, parent: Uuid) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM vpn_l2vpntermination WHERE l2vpn_id = $1")
            .bind(parent)
            .fetch_one(pool)
            .await?,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn l2vpn_termination_writer_authority_references_current_echo_and_cascades() -> TestResult {
    let harness = isolated_app::harness("pip368_l2tw", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, _) = seed_device(&pool, "l2tw-a").await?;
    let (device_b, _) = seed_device(&pool, "l2tw-b").await?;
    let (interface_a, interface_a_name) = seed_interface(&pool, Some(device_a), "l2tw-a").await?;
    let (interface_b, _) = seed_interface(&pool, Some(device_b), "l2tw-b").await?;
    let (interface_none, interface_none_name) = seed_interface(&pool, None, "l2tw-n").await?;
    let (interface_extra, _) = seed_interface(&pool, None, "l2tw-x").await?;
    let (interface_p2p1, _) = seed_interface(&pool, None, "l2tw-p1").await?;
    let (interface_p2p2, _) = seed_interface(&pool, None, "l2tw-p2").await?;
    let (interface_p2p3, _) = seed_interface(&pool, None, "l2tw-p3").await?;
    let virtual_machine = seed_virtual_machine(&pool, "l2tw").await?;
    let (vm_interface, _) = seed_vm_interface(&pool, virtual_machine, "l2tw").await?;
    let (vlan, vlan_name) = seed_vlan(&pool, "l2tw").await?;

    let (parent, parent_name) = create_parent(&harness.app, &harness.cookie, &suffix).await?;
    let (p2p_name,) = (format!("l2tw-p2p-{suffix}"),);
    let (status, p2p) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        L2VPNS,
        Some(json!({
            "name": p2p_name,
            "slug": p2p_name,
            "type": "vpws",
            "status": "active",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "p2p parent: {p2p}");
    let p2p = Uuid::parse_str(p2p["id"].as_str().ok_or("p2p id")?)?;

    // Admin-owned fixtures for the mutation-only, CF, cascade and lock-wait stages.
    let admin_term = create_termination(
        &harness.app,
        &harness.cookie,
        parent,
        "dcim.interface",
        interface_a,
    )
    .await?;
    let plain_term = create_termination(
        &harness.app,
        &harness.cookie,
        parent,
        "dcim.interface",
        interface_extra,
    )
    .await?;

    let tag_a = Uuid::now_v7();
    let tag_b = Uuid::now_v7();
    for tag in [tag_a, tag_b] {
        sqlx::query("INSERT INTO inventory_tag (id,name,slug) VALUES ($1,$2,$2)")
            .bind(tag)
            .bind(tag.to_string())
            .execute(&pool)
            .await?;
    }

    let (writer, writer_username) = seed_restricted_user(&pool, "pip368-l2tw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 l2tw create {writer}"),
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
            &format!("pip368 l2tw refs {writer}"),
            &[
                parent,
                interface_a,
                interface_b,
                interface_none,
                vlan,
                device_a,
            ],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &connection_read(writer, &format!("pip368 l2tw ct {writer}"), device_a),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 l2tw update {writer}"),
            &["UPDATE"],
            &[admin_term, plain_term],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 l2tw delete {writer}"),
            &["DELETE"],
            &[plain_term],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_username).await?;

    // Authorized create: the parent, the interface and its real Device host are
    // all readable, so the current echo resolves both labels.
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        TERMINATIONS,
        Some(json!({
            "l2vpn_id": parent.to_string(),
            "assigned_object": {
                "object_type": "dcim.interface",
                "object_id": interface_a.to_string(),
            },
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "the endpoint is already used: {created}"
    );
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        TERMINATIONS,
        Some(json!({
            "l2vpn_id": parent.to_string(),
            "assigned_object": {
                "object_type": "dcim.interface",
                "object_id": interface_none.to_string(),
            },
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert_eq!(created["l2vpn_name"], json!(parent_name.as_str()));
    assert_eq!(
        created["assigned_object"]["label"],
        json!(interface_none_name.as_str())
    );
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;

    // Candidate denial: the interface is readable but its real Device host is not.
    let before = termination_count(&pool, parent).await?;
    let (status, body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        TERMINATIONS,
        Some(json!({
            "l2vpn_id": parent.to_string(),
            "assigned_object": {
                "object_type": "dcim.interface",
                "object_id": interface_b.to_string(),
            },
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Device host refuses the create: {body}"
    );
    assert_eq!(termination_count(&pool, parent).await?, before);

    // A VMInterface requires its real VirtualMachine and ceiling.
    let (status, body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        TERMINATIONS,
        Some(json!({
            "l2vpn_id": parent.to_string(),
            "assigned_object": {
                "object_type": "virtualization.vminterface",
                "object_id": vm_interface.to_string(),
            },
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a VMInterface needs its VirtualMachine read: {body}"
    );

    // VLAN: its own class read is the whole decision.
    let (status, vlan_created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        TERMINATIONS,
        Some(json!({
            "l2vpn_id": parent.to_string(),
            "assigned_object": {"object_type": "ipam.vlan", "object_id": vlan.to_string()},
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "vlan termination: {vlan_created}"
    );
    assert_eq!(
        vlan_created["assigned_object"]["label"],
        json!(vlan_name.as_str())
    );

    // An unreadable parent refuses the create and writes nothing.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        TERMINATIONS,
        Some(json!({
            "l2vpn_id": p2p.to_string(),
            "assigned_object": {
                "object_type": "dcim.interface",
                "object_id": interface_extra.to_string(),
            },
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable parent is refused"
    );
    assert_eq!(termination_count(&pool, p2p).await?, 0);

    // The point-to-point cap keeps its existing rule: at most two terminations,
    // and a refused third write leaves no partial row.
    for interface in [interface_p2p1, interface_p2p2] {
        let (status, body) = request(
            &harness.app,
            &harness.cookie,
            "POST",
            TERMINATIONS,
            Some(json!({
                "l2vpn_id": p2p.to_string(),
                "assigned_object": {
                    "object_type": "dcim.interface",
                    "object_id": interface.to_string(),
                },
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "p2p fill: {body}");
    }
    let (status, body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        TERMINATIONS,
        Some(json!({
            "l2vpn_id": p2p.to_string(),
            "assigned_object": {
                "object_type": "dcim.interface",
                "object_id": interface_p2p3.to_string(),
            },
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the P2P cap stays a validation refusal: {body}"
    );
    assert_eq!(termination_count(&pool, p2p).await?, 2);

    // Attaching a Tag is its own membership decision: an unreadable tag refuses
    // the write before anything is stored.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{TERMINATIONS}/{plain_term}"),
        Some(json!({"tags": [tag_a.to_string()]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable tag membership is refused"
    );
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 l2tw tags {writer}"),
            &[tag_a, tag_b],
        ),
    )
    .await?;

    // Mutation-only update without any parent/endpoint Read: the row changes and
    // the echo keeps the structural endpoint while withholding its label.
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{TERMINATIONS}/{plain_term}"),
        Some(json!({"tags": [tag_a.to_string()]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update: {updated}");
    assert_eq!(updated["tags"], json!([tag_a.to_string()]));
    assert_eq!(
        updated["assigned_object"]["object_id"],
        json!(interface_extra.to_string())
    );
    assert!(
        updated["assigned_object"]["label"].is_null(),
        "an unread endpoint label stays withheld: {updated}"
    );
    assert_eq!(updated["l2vpn_name"], json!(parent_name.as_str()));

    // An unchanged endpoint needs no fresh Read; a changed unreadable one does.
    let (status, same) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{TERMINATIONS}/{plain_term}"),
        Some(json!({
            "assigned_object": {
                "object_type": "dcim.interface",
                "object_id": interface_extra.to_string(),
            },
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged reference needs no new read: {same}"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{TERMINATIONS}/{plain_term}"),
        Some(json!({
            "assigned_object": {
                "object_type": "virtualization.vminterface",
                "object_id": vm_interface.to_string(),
            },
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a newly attached unreadable endpoint is refused"
    );
    let unchanged_endpoint: Uuid =
        sqlx::query_scalar("SELECT assigned_object_id FROM vpn_l2vpntermination WHERE id = $1")
            .bind(plain_term)
            .fetch_one(&pool)
            .await?;
    assert_eq!(unchanged_endpoint, interface_extra);

    // Delete is its own decision, needs no parent Read, and reports a missing row.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{TERMINATIONS}/{plain_term}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{TERMINATIONS}/{plain_term}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "a missing row is a 404");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{TERMINATIONS}/{admin_term}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");

    // Locked custom fields: the managed secret merges against the stored document
    // and stays masked in the echo; an invalid payload writes nothing and its
    // refusal is the object decision's, not a stored-state hint.
    let public_field = format!("pip368_twpublic_{suffix}");
    let secret_field = format!("pip368_twsecret_{suffix}");
    seed_custom_field(&harness.state, &public_field, false).await?;
    seed_custom_field(&harness.state, &secret_field, true).await?;
    seed_values(&harness.state, admin_term, &public_field, &secret_field).await?;
    let document: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM vpn_l2vpntermination WHERE id = $1")
            .bind(admin_term)
            .fetch_one(&pool)
            .await?;
    let ciphertext: String = sqlx::query_scalar(
        "SELECT ss.encrypted_value FROM secrets_store ss \
         JOIN secret_usage_binding b ON b.secret_id = ss.secret_id \
         WHERE b.consumer_type = 'inventory_custom_field' AND b.consumer_id = $1 \
           AND b.field_key = $2",
    )
    .bind(admin_term)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    let (status, echo) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{TERMINATIONS}/{admin_term}"),
        Some(json!({"custom_fields": {secret_field.clone(): "writer-secret"}})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "locked CF merge: {echo}");
    assert_eq!(echo["custom_fields"][secret_field.as_str()], json!("****"));
    assert_eq!(
        echo["custom_fields"][public_field.as_str()],
        json!("pip368-public-termination"),
        "stored keys the payload does not name are carried over"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{TERMINATIONS}/{admin_term}"),
        Some(json!({"custom_fields": {format!("pip368_twunknown_{suffix}"): "x"}})),
    )
    .await?;
    assert!(status.is_client_error(), "an undeclared field is refused");
    let document_after: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM vpn_l2vpntermination WHERE id = $1")
            .bind(admin_term)
            .fetch_one(&pool)
            .await?;
    assert_eq!(document_after, document);
    let ciphertext_after: String = sqlx::query_scalar(
        "SELECT ss.encrypted_value FROM secrets_store ss \
         JOIN secret_usage_binding b ON b.secret_id = ss.secret_id \
         WHERE b.consumer_type = 'inventory_custom_field' AND b.consumer_id = $1 \
           AND b.field_key = $2",
    )
    .bind(admin_term)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    assert_ne!(
        ciphertext_after, ciphertext,
        "the valid write rotated the secret"
    );
    let (outsider, outsider_username) = seed_restricted_user(&pool, "pip368-l2tw-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_username).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "PATCH",
        &format!("{TERMINATIONS}/{admin_term}"),
        Some(json!({"custom_fields": {format!("pip368_twunknown_{suffix}"): "x"}})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "custom-field validation stays behind the object decision"
    );

    // Two concurrent patches serialize on the row lock and both persist.
    let first_doc = json!({"tags": [tag_b.to_string()]}).to_string();
    let second_doc = json!({"custom_fields": {public_field.clone(): "concurrent"}}).to_string();
    let path = format!("{TERMINATIONS}/{admin_term}");
    let (first, second) = tokio::join!(
        common::request_with_auth(
            &harness.app,
            "PATCH",
            &path,
            Some(first_doc.as_str()),
            Some(&writer_cookie),
            None,
        ),
        common::request_with_auth(
            &harness.app,
            "PATCH",
            &path,
            Some(second_doc.as_str()),
            Some(&writer_cookie),
            None,
        )
    );
    assert_eq!(first?.0, StatusCode::OK);
    assert_eq!(second?.0, StatusCode::OK);
    let stored: (Vec<String>, Value) =
        sqlx::query_as("SELECT tags, custom_field_data FROM vpn_l2vpntermination WHERE id = $1")
            .bind(admin_term)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored.0, vec![tag_b.to_string()]);
    assert_eq!(stored.1[public_field.as_str()], json!("concurrent"));

    // Parent deletion cascades the child and retires its secret binding.
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{L2VPNS}/{parent}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "parent delete");
    let children: i64 =
        sqlx::query_scalar("SELECT count(*) FROM vpn_l2vpntermination WHERE l2vpn_id = $1")
            .bind(parent)
            .fetch_one(&pool)
            .await?;
    assert_eq!(children, 0, "the parent cascade removes its terminations");
    let bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding \
         WHERE consumer_type = 'inventory_custom_field' AND consumer_id = $1",
    )
    .bind(admin_term)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        bindings, 0,
        "the cascaded child's managed secret binding retires with it"
    );

    // Endpoint deletion cascades the termination that references it.
    let (status, endpoint_term) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        TERMINATIONS,
        Some(json!({
            "l2vpn_id": p2p.to_string(),
            "assigned_object": {
                "object_type": "dcim.interface",
                "object_id": interface_p2p3.to_string(),
            },
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the p2p cap still holds: {endpoint_term}"
    );
    let (status, solo_parent) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        L2VPNS,
        Some(json!({
            "name": format!("l2tw-solo-{suffix}"),
            "slug": format!("l2tw-solo-{suffix}"),
            "type": "vpls",
            "status": "active",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let solo_parent = Uuid::parse_str(solo_parent["id"].as_str().ok_or("solo id")?)?;
    let endpoint_term = create_termination(
        &harness.app,
        &harness.cookie,
        solo_parent,
        "dcim.interface",
        interface_p2p3,
    )
    .await?;
    seed_values(&harness.state, endpoint_term, &public_field, &secret_field).await?;
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("/api/v1/inventory/interfaces/{interface_p2p3}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "endpoint delete cascades");
    let endpoint_children: i64 =
        sqlx::query_scalar("SELECT count(*) FROM vpn_l2vpntermination WHERE id = $1")
            .bind(endpoint_term)
            .fetch_one(&pool)
            .await?;
    assert_eq!(endpoint_children, 0);
    let endpoint_bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding \
         WHERE consumer_type = 'inventory_custom_field' AND consumer_id = $1",
    )
    .bind(endpoint_term)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        endpoint_bindings, 0,
        "the endpoint-cascaded child's binding retires"
    );

    // A personal token narrowed while it really waits on the owning lock: the
    // active token loses Update, so the canonical decision refuses and nothing is
    // stored.
    let denied_term = create_termination(
        &harness.app,
        &harness.cookie,
        solo_parent,
        "dcim.interface",
        interface_extra,
    )
    .await?;
    let (status, token_body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 l2tw wait token {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{solo_parent}")},
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{denied_term}")},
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
    let before_document: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM vpn_l2vpntermination WHERE id = $1")
            .bind(denied_term)
            .fetch_one(&pool)
            .await?;
    let mut holder = pool.begin().await?;
    let holder_pid = hold_hardware_graph(&mut holder).await?;
    // A valid write payload, so the request really reaches the owning lock instead
    // of failing validation before the transaction.
    let body = json!({"custom_fields": {public_field.clone(): "must-not-persist"}}).to_string();
    let pending = axum::http::Request::builder()
        .method("PATCH")
        .uri(format!("{TERMINATIONS}/{denied_term}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {waiting_bearer}"))
        .body(axum::body::Body::from(body))
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let app: Router = harness.app.clone();
    let waiting = tokio::spawn(async move { app.oneshot(pending).await });
    await_waiting_on(&pool, holder_pid).await?;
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
        "the active token lost Update and is denied by the adapter: {denial}"
    );
    assert_eq!(
        denial["code"],
        json!("TOKEN_SCOPE_DENIED"),
        "the canonical scope denial, not an auth or validation failure: {denial}"
    );
    let after: (Vec<String>, Value) =
        sqlx::query_as("SELECT tags, custom_field_data FROM vpn_l2vpntermination WHERE id = $1")
            .bind(denied_term)
            .fetch_one(&pool)
            .await?;
    assert!(after.0.is_empty(), "the denied write stored no tags");
    assert_eq!(after.1, before_document);

    isolated_app::shutdown(harness).await?;
    Ok(())
}
