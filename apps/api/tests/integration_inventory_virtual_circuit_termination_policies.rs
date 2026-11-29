//! PIP-368: virtual circuit terminations (`circuits.virtualcircuittermination`)
//! are read through the caller's typed Inventory row predicate, and the two
//! hydrated labels — the parent virtual circuit's `cid` and the interface's
//! `name` — are each decided by their own class read. The interface belongs to a
//! Device, so its label additionally needs the canonical Device Inventory read
//! ANDed with the `Read × CONNECTION_TARGET` ceiling the host lists apply; an
//! interface with no host would need only its own class read.
//!
//! The route mount is `/api/v1/inventory/virtual-circuit-terminations`. The class
//! is a registered coarse public type, so the fixtures below use ordinary
//! resource- and object-scoped policies; the matrix is unchanged.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const TERMINATIONS: &str = "/api/v1/inventory/virtual-circuit-terminations";
const CIRCUITS: &str = "/api/v1/inventory/virtual-circuits";
const PROVIDERS: &str = "/api/v1/inventory/providers";
const NETWORKS: &str = "/api/v1/inventory/provider-networks";
const TYPES: &str = "/api/v1/inventory/virtual-circuit-types";
const INTERFACES: &str = "/api/v1/inventory/interfaces";
const DEVICES: &str = "/api/v1/inventory/devices";
const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// The exact single-object surface: the row id, the two structural reference ids,
/// the two scoped labels, the payload columns and the canonical masked
/// custom-field view. No field is added or dropped.
const TERMINATION_KEYS: [&str; 11] = [
    "created",
    "custom_fields",
    "description",
    "id",
    "interface_id",
    "interface_name",
    "last_updated",
    "role",
    "tags",
    "virtual_circuit_id",
    "virtual_circuit_name",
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

/// One `Read` policy for `user` over the given resource types and resource
/// patterns, with optional attribute constraints.
fn read_policy(
    user: Uuid,
    name: &str,
    effect: &str,
    resource_types: &[&str],
    resources: Vec<String>,
    constraints: Option<Value>,
) -> Value {
    let mut body = json!({
        "name": name,
        "effect": effect,
        "actions": ["READ"],
        "resource_types": resource_types,
        "resources": resources,
        "subjects": [format!("user:{user}")],
        "enabled": true
    });
    if let Some(constraints) = constraints {
        body["constraints"] = constraints;
    }
    body
}

fn object_allow(user: Uuid, name: &str, id: Uuid) -> Value {
    read_policy(
        user,
        name,
        "allow",
        &["inventory"],
        vec![format!("inventory:{id}")],
        None,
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

async fn create_virtual_circuit(app: &Router, cookie: &str, suffix: &str) -> TestResult<Uuid> {
    let provider = request(
        app,
        cookie,
        "POST",
        PROVIDERS,
        Some(json!({"name": format!("vct-p-{suffix}"), "slug": format!("vct-p-{suffix}")})),
    )
    .await?;
    if provider.0 != StatusCode::CREATED {
        return Err(format!("provider create answered {}: {}", provider.0, provider.1).into());
    }
    let provider_id = Uuid::parse_str(provider.1["id"].as_str().ok_or("provider id")?)?;
    let network = request(
        app,
        cookie,
        "POST",
        NETWORKS,
        Some(json!({
            "provider_id": provider_id.to_string(),
            "name": format!("vct-net-{suffix}")
        })),
    )
    .await?;
    if network.0 != StatusCode::CREATED {
        return Err(format!("network create answered {}: {}", network.0, network.1).into());
    }
    let network_id = Uuid::parse_str(network.1["id"].as_str().ok_or("network id")?)?;
    let kind = request(
        app,
        cookie,
        "POST",
        TYPES,
        Some(json!({"name": format!("vct-t-{suffix}"), "slug": format!("vct-t-{suffix}")})),
    )
    .await?;
    if kind.0 != StatusCode::CREATED {
        return Err(format!("type create answered {}: {}", kind.0, kind.1).into());
    }
    let type_id = Uuid::parse_str(kind.1["id"].as_str().ok_or("type id")?)?;
    let circuit = request(
        app,
        cookie,
        "POST",
        CIRCUITS,
        Some(json!({
            "cid": format!("vct-cid-{suffix}"),
            "status": "active",
            "provider_network_id": network_id.to_string(),
            "type_id": type_id.to_string()
        })),
    )
    .await?;
    if circuit.0 != StatusCode::CREATED {
        return Err(format!("circuit create answered {}: {}", circuit.0, circuit.1).into());
    }
    Ok(Uuid::parse_str(
        circuit.1["id"].as_str().ok_or("circuit id")?,
    )?)
}

/// A real Device on a real Site that sits in a real Region, plus one virtual
/// interface created through the interface route on that device.
async fn real_interface(
    pool: &sqlx::PgPool,
    app: &Router,
    cookie: &str,
    prefix: &str,
) -> TestResult<(Uuid, Uuid, Uuid, Uuid, String)> {
    let (device, _) = common::seed_device(pool, prefix).await?;
    let region = Uuid::now_v7();
    let region_name = format!("{prefix}-region-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_region (id, custom_field_data, name, slug, description, lft, rght, \
         tree_id, level, comments) VALUES ($1, '{}'::jsonb, $2, $3, '', 1, 2, 1, 0, '')",
    )
    .bind(region)
    .bind(&region_name)
    .bind(&region_name)
    .execute(pool)
    .await?;
    let site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(device)
        .fetch_one(pool)
        .await?;
    sqlx::query("UPDATE dcim_site SET region_id=$2 WHERE id=$1")
        .bind(site)
        .bind(region)
        .execute(pool)
        .await?;

    let name = format!("{prefix}-if-{}", unique_suffix());
    let (status, interface) = request(
        app,
        cookie,
        "POST",
        INTERFACES,
        Some(json!({"device_id": device.to_string(), "name": name, "type": "virtual"})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("interface create answered {status}: {interface}").into());
    }
    let interface_id = Uuid::parse_str(interface["id"].as_str().ok_or("interface id")?)?;
    // Database anchors: the interface is really attached to that device, its type
    // is the canonical virtual kind, the device really is on that site and the
    // site really carries the region.
    let anchor: (Option<Uuid>, String, Uuid, Option<Uuid>) = sqlx::query_as(
        "SELECT i.device_id, i.type, d.site_id, s.region_id FROM dcim_interface i \
         JOIN dcim_device d ON d.id = i.device_id JOIN dcim_site s ON s.id = d.site_id \
         WHERE i.id = $1",
    )
    .bind(interface_id)
    .fetch_one(pool)
    .await?;
    if anchor.0 != Some(device) || anchor.1 != "virtual" || anchor.3 != Some(region) {
        return Err(format!("interface fixture anchor mismatch: {anchor:?}").into());
    }
    Ok((device, interface_id, site, region, name))
}

async fn create_termination(
    app: &Router,
    cookie: &str,
    circuit: Uuid,
    interface: Uuid,
    role: &str,
    description: &str,
) -> TestResult<Uuid> {
    let (status, created) = request(
        app,
        cookie,
        "POST",
        TERMINATIONS,
        Some(json!({
            "virtual_circuit_id": circuit.to_string(),
            "interface_id": interface.to_string(),
            "role": role,
            "description": description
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

/// The row predicate decides which terminations exist for the caller, and one
/// object-scoped `inventory:<termination>` grant is a positive single-object read
/// with no collection veto. A reference the caller may not read keeps its
/// structural id and contributes `null`.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_circuit_termination_row_scope_and_object_read() -> TestResult {
    let harness = isolated_app::harness("pip368_vcterm_read", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let circuit = create_virtual_circuit(&harness.app, &harness.cookie, &suffix).await?;
    let (device, interface, _site, _region, _interface_name) =
        real_interface(&pool, &harness.app, &harness.cookie, "vcterm").await?;
    let visible = create_termination(
        &harness.app,
        &harness.cookie,
        circuit,
        interface,
        "peer",
        "shown",
    )
    .await?;
    let second_interface = {
        let name = format!("vcterm-if2-{suffix}");
        let (status, body) = request(
            &harness.app,
            &harness.cookie,
            "POST",
            INTERFACES,
            Some(json!({"device_id": device.to_string(), "name": name, "type": "virtual"})),
        )
        .await?;
        if status != StatusCode::CREATED {
            return Err(format!("second interface answered {status}: {body}").into());
        }
        Uuid::parse_str(body["id"].as_str().ok_or("interface id")?)?
    };
    let denied = create_termination(
        &harness.app,
        &harness.cookie,
        circuit,
        second_interface,
        "hub",
        "hidden",
    )
    .await?;

    // The collection and the detail require authentication before any row
    // predicate: an anonymous caller is refused, never answered with a page or a
    // hidden-row 404.
    for path in [
        TERMINATIONS.to_string(),
        format!("{TERMINATIONS}/{visible}"),
    ] {
        let (status, _) = common::request(&harness.app, "GET", &path, None, None).await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "anonymous read refused: {path}"
        );
    }

    // A resource-level read plus one object deny: only the denied row disappears.
    let (reader, reader_username) = seed_restricted_user(&pool, "pip368-vct-read").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &read_policy(
            reader,
            &format!("pip368 vct read {reader}"),
            "allow",
            &["inventory"],
            vec!["inventory:*".into()],
            None,
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &read_policy(
            reader,
            &format!("pip368 vct row deny {reader}"),
            "deny",
            &["inventory"],
            vec![format!("inventory:{denied}")],
            None,
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;

    let page = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&page), 1, "the denied row is hidden from the total");
    assert_eq!(item_ids(&page), vec![visible.to_string()]);
    let row = item(&page, visible);
    assert_eq!(response_keys(&row), TERMINATION_KEYS.to_vec(), "{row}");
    assert_eq!(
        row["virtual_circuit_name"],
        json!(format!("vct-cid-{suffix}")),
        "an unrestricted class read keeps the parent label: {row}"
    );
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{visible}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response_keys(&detail),
        TERMINATION_KEYS.to_vec(),
        "{detail}"
    );
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{denied}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a hidden row reads as missing"
    );

    // One exact object-scoped grant is a positive read on its own: the list holds
    // only that row and no collection-level veto is applied.
    let (scoped, scoped_username) = seed_restricted_user(&pool, "pip368-vct-scoped").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &object_allow(scoped, &format!("pip368 vct object read {scoped}"), visible),
    )
    .await?;
    let scoped_cookie = login(&harness.app, &scoped_username).await?;
    let scoped_page = request(
        &harness.app,
        &scoped_cookie,
        "GET",
        &format!("{TERMINATIONS}?limit=100&offset=0"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&scoped_page), 1);
    assert_eq!(item_ids(&scoped_page), vec![visible.to_string()]);
    let (status, scoped_detail) = request(
        &harness.app,
        &scoped_cookie,
        "GET",
        &format!("{TERMINATIONS}/{visible}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the object grant is a positive read"
    );
    assert_eq!(scoped_detail["id"], json!(visible.to_string()));
    assert!(
        scoped_detail["virtual_circuit_name"].is_null()
            && scoped_detail["interface_name"].is_null(),
        "a grant for the termination is not a grant for its references: {scoped_detail}"
    );
    assert_eq!(
        scoped_detail["virtual_circuit_id"],
        json!(circuit.to_string()),
        "the structural parent id stays visible"
    );
    assert_eq!(
        scoped_detail["interface_id"],
        json!(interface.to_string()),
        "the structural interface id stays visible"
    );
    let (status, _) = request(
        &harness.app,
        &scoped_cookie,
        "GET",
        &format!("{TERMINATIONS}/{denied}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // No applicable Inventory read grant is refused outright, on the collection
    // and on the single object alike — not answered as an empty page or a hidden
    // row.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-vct-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{TERMINATIONS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no read grant is refused");
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{TERMINATIONS}/{visible}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a no-grant detail is refused, not hidden"
    );
    Ok(())
}

/// Each label is decided by its own reference class, and the interface label is
/// additionally gated by its Device: Inventory read alone withholds it, a
/// connection-target grant restores it, and an object/region deny hides it again
/// while the termination row and the structural ids stay.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_circuit_termination_labels_and_host_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_vcterm_labels", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let circuit = create_virtual_circuit(&harness.app, &harness.cookie, &suffix).await?;
    let (device, interface, _site, region, interface_name) =
        real_interface(&pool, &harness.app, &harness.cookie, "vcterm-lab").await?;
    let termination = create_termination(
        &harness.app,
        &harness.cookie,
        circuit,
        interface,
        "spoke",
        "labelled",
    )
    .await?;

    let (reader, reader_username) = seed_restricted_user(&pool, "pip368-vct-labels").await?;
    for (name, id) in [
        ("termination", termination),
        ("parent circuit", circuit),
        ("interface", interface),
        ("device", device),
    ] {
        publish_policy(
            &harness.app,
            &harness.cookie,
            &object_allow(reader, &format!("pip368 vct {name} read {reader}"), id),
        )
        .await?;
    }
    let reader_cookie = login(&harness.app, &reader_username).await?;

    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{termination}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        detail["virtual_circuit_name"],
        json!(format!("vct-cid-{suffix}")),
        "the parent circuit is read independently: {detail}"
    );
    assert!(
        detail["interface_name"].is_null(),
        "Inventory read on the Device without a connection-target grant withholds the \
         interface label: {detail}"
    );
    assert_eq!(
        detail["interface_id"],
        json!(interface.to_string()),
        "the termination and its interface identity stay visible"
    );

    // The canonical connection-target grant restores the interface label.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &read_policy(
            reader,
            &format!("pip368 vct connection read {reader}"),
            "allow",
            &["connection_target"],
            vec!["*".into()],
            None,
        ),
    )
    .await?;
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{termination}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        detail["interface_name"],
        json!(interface_name),
        "the connection-target grant makes the host readable: {detail}"
    );

    // A region deny on the connection target hides the label again — and the same
    // deny is what the Device detail read applies, so the two agree.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &read_policy(
            reader,
            &format!("pip368 vct region deny {reader}"),
            "deny",
            &["connection_target"],
            vec!["*".into()],
            Some(json!({"attributes": {"region_id": region.to_string()}})),
        ),
    )
    .await?;
    let (status, device_detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{DEVICES}/{device}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the Device read really denies that region: {device_detail}"
    );
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{termination}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the termination row is retained");
    assert!(
        detail["interface_name"].is_null(),
        "a denied host withholds the interface label: {detail}"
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
    assert_eq!(item_ids(&page), vec![termination.to_string()]);
    assert!(item(&page, termination)["interface_name"].is_null());
    Ok(())
}

/// Search and ordering see the projected aliases only, so a withheld label can
/// neither be matched nor used as an oracle, and the page, its total and an empty
/// offset describe the same visible set.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_circuit_termination_search_and_paging_use_projected_labels() -> TestResult {
    let harness = isolated_app::harness("pip368_vcterm_search", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let circuit = create_virtual_circuit(&harness.app, &harness.cookie, &suffix).await?;
    let (_device, interface, _site, _region, interface_name) =
        real_interface(&pool, &harness.app, &harness.cookie, "vcterm-srch").await?;
    let termination = create_termination(
        &harness.app,
        &harness.cookie,
        circuit,
        interface,
        "peer",
        "alpha description",
    )
    .await?;

    let (reader, reader_username) = seed_restricted_user(&pool, "pip368-vct-search").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &object_allow(
            reader,
            &format!("pip368 vct search row {reader}"),
            termination,
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;

    // The withheld interface label is not searchable.
    let hidden = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?search={interface_name}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&hidden),
        0,
        "a withheld label must not be matched: {hidden}"
    );

    // The row's own projected columns still search and sort.
    let searched = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?search=alpha%20description"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&searched), 1);
    assert_eq!(item_ids(&searched), vec![termination.to_string()]);
    let sorted = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?sort=description&order=desc"),
        None,
    )
    .await?
    .1;
    assert_eq!(item_ids(&sorted), vec![termination.to_string()]);
    let empty = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?limit=10&offset=1000"),
        None,
    )
    .await?
    .1;
    assert!(item_ids(&empty).is_empty(), "the empty page stays empty");
    assert_eq!(
        total(&empty),
        1,
        "the empty page reports the same filtered total"
    );
    Ok(())
}

const TERMINATION_TOKEN: &str = "circuits.virtualcircuittermination";

/// One policy for an arbitrary action set and resource types. The subject is the
/// one restricted user, so no other fixture gains authority.
fn action_policy(
    user: Uuid,
    name: &str,
    effect: &str,
    actions: &[&str],
    resource_types: &[&str],
    resources: Vec<String>,
) -> Value {
    json!({
        "name": name,
        "effect": effect,
        "actions": actions,
        "resource_types": resource_types,
        "resources": resources,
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

/// A typed child-Create fixture seeded directly. An `object_type`-discriminated
/// policy is not publicly authorable for this class, so the API is bypassed and
/// the fixture is labelled; the canonical authorizer still decides it.
async fn typed_create_policy(
    pool: &sqlx::PgPool,
    user: Uuid,
    name: &str,
    token: &str,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) \
         VALUES ($1,$2,'allow',$3,'[\"INVENTORY\"]'::jsonb,$4,$5,'[]'::jsonb,true)",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(json!(["CREATE"]))
    .bind(json!({"attributes": {"object_type": token}}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await
}

async fn create_interface(
    app: &Router,
    cookie: &str,
    device: Uuid,
    kind: &str,
    prefix: &str,
) -> TestResult<Uuid> {
    let name = format!("{prefix}-{}", unique_suffix());
    let (status, body) = request(
        app,
        cookie,
        "POST",
        INTERFACES,
        Some(json!({"device_id": device.to_string(), "name": name, "type": kind})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("interface create ({kind}) answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("interface id")?)?)
}

async fn termination_count(pool: &sqlx::PgPool) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM circuits_virtualcircuittermination")
            .fetch_one(pool)
            .await?,
    )
}

async fn secret_binding_count(pool: &sqlx::PgPool, consumer: Uuid, field: &str) -> TestResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding WHERE consumer_id=$1 AND field_key=$2",
    )
    .bind(consumer)
    .bind(field)
    .fetch_one(pool)
    .await?)
}

/// Child Create is decided on the writer connection and every newly attached
/// reference is an independent `Read`: the parent virtual circuit, the interface,
/// the interface's Device Inventory row and that Device's connection-target
/// ceiling. The typed Create fixture is seeded directly and labelled; the coarse
/// public grant is the ordinary resource-level authority.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_circuit_termination_create_needs_child_and_reference_rights() -> TestResult {
    let harness = isolated_app::harness("pip368_vcterm_write", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let circuit = create_virtual_circuit(&harness.app, &harness.cookie, &suffix).await?;
    let (device, interface, _site, _region, _name) =
        real_interface(&pool, &harness.app, &harness.cookie, "vcterm-w").await?;
    let second_interface = create_interface(
        &harness.app,
        &harness.cookie,
        device,
        "virtual",
        "vcterm-w2",
    )
    .await?;
    let physical = create_interface(
        &harness.app,
        &harness.cookie,
        device,
        "1000base-t",
        "vcterm-phys",
    )
    .await?;

    let (writer, writer_username) = seed_restricted_user(&pool, "pip368-vct-writer").await?;
    typed_create_policy(
        &pool,
        writer,
        &format!("pip368 vct typed create {writer}"),
        TERMINATION_TOKEN,
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_username).await?;
    let before = termination_count(&pool).await?;
    let body = json!({"virtual_circuit_id":circuit, "interface_id":interface});

    // Child Create alone cannot attach a parent it may not read.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        TERMINATIONS,
        Some(body.clone()),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "parent reference denied");
    assert_eq!(termination_count(&pool).await?, before);

    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 vct parent read {writer}"),
            "allow",
            &["READ"],
            &["inventory"],
            vec![format!("inventory:{circuit}")],
        ),
    )
    .await?;
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        TERMINATIONS,
        Some(body.clone()),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "interface reference denied");
    assert_eq!(termination_count(&pool).await?, before);

    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 vct interface read {writer}"),
            "allow",
            &["READ"],
            &["inventory"],
            vec![format!("inventory:{interface}")],
        ),
    )
    .await?;
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        TERMINATIONS,
        Some(body.clone()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "device inventory read denied"
    );
    assert_eq!(termination_count(&pool).await?, before);

    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 vct device read {writer}"),
            "allow",
            &["READ"],
            &["inventory"],
            vec![format!("inventory:{device}")],
        ),
    )
    .await?;
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        TERMINATIONS,
        Some(body.clone()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "connection-target ceiling denied"
    );
    assert_eq!(termination_count(&pool).await?, before);

    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 vct connection read {writer}"),
            "allow",
            &["READ"],
            &["connection_target"],
            vec![format!("connection_target:{device}")],
        ),
    )
    .await?;
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        TERMINATIONS,
        Some(body.clone()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "typed child Create with independent references: {created}"
    );
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored: (Uuid, Uuid) = sqlx::query_as(
        "SELECT virtual_circuit_id, interface_id FROM circuits_virtualcircuittermination WHERE id=$1",
    )
    .bind(created_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, (circuit, interface));

    // A missing interface is a validation refusal, not an authority decision.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        TERMINATIONS,
        Some(json!({"virtual_circuit_id":circuit, "interface_id":Uuid::now_v7()})),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "missing interface");
    // The existing virtual/LAG/bridge constraint refuses a physical interface
    // after its own Read authority is granted.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 vct physical read {writer}"),
            "allow",
            &["READ"],
            &["inventory"],
            vec![format!("inventory:{physical}")],
        ),
    )
    .await?;
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        TERMINATIONS,
        Some(json!({"virtual_circuit_id":circuit, "interface_id":physical})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "physical interface refused"
    );
    assert_eq!(
        termination_count(&pool).await?,
        before + 1,
        "only the authorized create persisted"
    );

    // The ordinary resource-level Create grant is the coarse public positive.
    let (public_writer, public_username) = seed_restricted_user(&pool, "pip368-vct-public").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            public_writer,
            &format!("pip368 vct public create {public_writer}"),
            "allow",
            &["CREATE"],
            &["inventory"],
            vec!["*".into()],
        ),
    )
    .await?;
    for (name, id, resource_type, resource) in [
        (
            "parent",
            circuit,
            "inventory",
            format!("inventory:{circuit}"),
        ),
        (
            "interface",
            second_interface,
            "inventory",
            format!("inventory:{second_interface}"),
        ),
        ("device", device, "inventory", format!("inventory:{device}")),
        (
            "connection",
            device,
            "connection_target",
            format!("connection_target:{device}"),
        ),
    ] {
        publish_policy(
            &harness.app,
            &harness.cookie,
            &action_policy(
                public_writer,
                &format!("pip368 vct public {name} read {public_writer} {id}"),
                "allow",
                &["READ"],
                &[resource_type],
                vec![resource],
            ),
        )
        .await?;
    }
    let public_cookie = login(&harness.app, &public_username).await?;
    let (status, public_created) = request(
        &harness.app,
        &public_cookie,
        "POST",
        TERMINATIONS,
        Some(json!({"virtual_circuit_id":circuit, "interface_id":second_interface})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "coarse public create: {public_created}"
    );
    assert_eq!(termination_count(&pool).await?, before + 2);
    Ok(())
}

/// Update/Delete are mutation-only rights on the locked row. A scalar update of
/// an unchanged reference needs no new Read; a changed reference needs its own,
/// and a denied change persists neither the reference nor the scalar beside it.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_circuit_termination_update_delete_authority_and_reference_scope() -> TestResult {
    let harness = isolated_app::harness("pip368_vcterm_mut", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let circuit = create_virtual_circuit(&harness.app, &harness.cookie, &suffix).await?;
    let second_circuit =
        create_virtual_circuit(&harness.app, &harness.cookie, &format!("{suffix}-b")).await?;
    let (device, interface, _site, _region, _name) =
        real_interface(&pool, &harness.app, &harness.cookie, "vcterm-mut").await?;
    let second_interface = create_interface(
        &harness.app,
        &harness.cookie,
        device,
        "virtual",
        "vcterm-mut2",
    )
    .await?;
    let termination = create_termination(
        &harness.app,
        &harness.cookie,
        circuit,
        interface,
        "peer",
        "first",
    )
    .await?;
    let path = format!("{TERMINATIONS}/{termination}");

    let (editor, editor_username) = seed_restricted_user(&pool, "pip368-vct-editor").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            editor,
            &format!("pip368 vct update {editor}"),
            "allow",
            &["UPDATE"],
            &["inventory"],
            vec![format!("inventory:{termination}")],
        ),
    )
    .await?;
    let editor_cookie = login(&harness.app, &editor_username).await?;

    // Unchanged references: a scalar update needs no reference Read, and the echo
    // keeps both labels hidden because the caller has no label scope.
    let (status, updated) = request(
        &harness.app,
        &editor_cookie,
        "PATCH",
        &path,
        Some(json!({"description":"scalar"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "mutation-only scalar update: {updated}"
    );
    assert_eq!(updated["description"], json!("scalar"));
    assert!(
        updated["interface_name"].is_null() && updated["virtual_circuit_name"].is_null(),
        "no reference Read means hidden labels: {updated}"
    );
    assert_eq!(updated["interface_id"], json!(interface.to_string()));

    // A changed interface is denied, and the scalar beside it is not persisted.
    let (status, _) = request(
        &harness.app,
        &editor_cookie,
        "PATCH",
        &path,
        Some(json!({"role":"hub", "interface_id":second_interface})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "changed interface denied");
    let stored: (String, Uuid) = sqlx::query_as(
        "SELECT role, interface_id FROM circuits_virtualcircuittermination WHERE id=$1",
    )
    .bind(termination)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, ("peer".into(), interface), "denial is atomic");

    for (name, resource_type, resource) in [
        (
            "interface",
            "inventory",
            format!("inventory:{second_interface}"),
        ),
        ("device", "inventory", format!("inventory:{device}")),
        (
            "connection",
            "connection_target",
            format!("connection_target:{device}"),
        ),
    ] {
        publish_policy(
            &harness.app,
            &harness.cookie,
            &action_policy(
                editor,
                &format!("pip368 vct editor {name} read {editor}"),
                "allow",
                &["READ"],
                &[resource_type],
                vec![resource],
            ),
        )
        .await?;
    }
    let (status, allowed) = request(
        &harness.app,
        &editor_cookie,
        "PATCH",
        &path,
        Some(json!({"role":"hub", "interface_id":second_interface})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "changed interface allowed: {allowed}"
    );
    assert_eq!(allowed["interface_id"], json!(second_interface.to_string()));
    assert_eq!(allowed["role"], json!("hub"));

    // The parent is an independent reference: denied, then allowed narrowly.
    let (status, _) = request(
        &harness.app,
        &editor_cookie,
        "PATCH",
        &path,
        Some(json!({"virtual_circuit_id":second_circuit})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "changed parent denied");
    let stored: Uuid = sqlx::query_scalar(
        "SELECT virtual_circuit_id FROM circuits_virtualcircuittermination WHERE id=$1",
    )
    .bind(termination)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, circuit, "denied parent change is not persisted");
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            editor,
            &format!("pip368 vct editor parent read {editor}"),
            "allow",
            &["READ"],
            &["inventory"],
            vec![format!("inventory:{second_circuit}")],
        ),
    )
    .await?;
    let (status, allowed) = request(
        &harness.app,
        &editor_cookie,
        "PATCH",
        &path,
        Some(json!({"virtual_circuit_id":second_circuit})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "changed parent allowed: {allowed}");

    // Delete is its own object action, and a missing id keeps the 404 contract.
    let (status, _) = request(&harness.app, &editor_cookie, "DELETE", &path, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "delete authority denied");
    assert_eq!(termination_count(&pool).await?, 1);
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            editor,
            &format!("pip368 vct delete {editor}"),
            "allow",
            &["DELETE"],
            &["inventory"],
            vec![format!("inventory:{termination}")],
        ),
    )
    .await?;
    let (status, _) = request(&harness.app, &editor_cookie, "DELETE", &path, None).await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "delete authority");
    assert_eq!(termination_count(&pool).await?, 0);
    let (status, _) = request(&harness.app, &editor_cookie, "DELETE", &path, None).await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "missing row after delete");
    Ok(())
}

/// Managed custom fields and tags keep their canonical owner: the locked merge
/// preserves omitted and unknown-stored keys, an explicit clear is stored, and a
/// secret only materializes when a non-blank, non-mask value is supplied. Deleting
/// the row retires its own bindings.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_circuit_termination_custom_fields_tags_and_secret_lifecycle() -> TestResult {
    let harness = isolated_app::harness("pip368_vcterm_cf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let circuit = create_virtual_circuit(&harness.app, &harness.cookie, &suffix).await?;
    let (_device, interface, _site, _region, _name) =
        real_interface(&pool, &harness.app, &harness.cookie, "vcterm-cf").await?;
    let content_type: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label='circuits' \
         AND model='virtualcircuittermination'",
    )
    .fetch_one(&pool)
    .await?;
    let plain = format!("vct_plain_{suffix}");
    let secret = format!("vct_secret_{suffix}");
    for (name, is_secret) in [(&plain, false), (&secret, true)] {
        let (status, body) = request(
            &harness.app,
            &harness.cookie,
            "POST",
            "/api/v1/custom-fields",
            Some(json!({
                "name": name,
                "label": name,
                "field_type": "text",
                "is_secret": is_secret,
                "object_types": [content_type.to_string()]
            })),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "custom field definition {name}: {body}"
        );
    }
    let tag_body = json!({
        "name": format!("vct-tag-{suffix}"),
        "slug": format!("vct-tag-{suffix}"),
        "color": "155dfc",
        "weight": 0
    });
    let (status, tag) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        "/api/v1/inventory/tags",
        Some(tag_body),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "tag: {tag}");
    let tag_id = Uuid::parse_str(tag["id"].as_str().ok_or("tag id")?)?;

    let body = json!({
        "virtual_circuit_id": circuit,
        "interface_id": interface,
        "custom_fields": { plain.clone(): "initial", secret.clone(): "cleartext" },
        "tags": [tag_id]
    });
    let (status, created) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        TERMINATIONS,
        Some(body),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "secret create: {created}");
    let id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    assert_eq!(created["custom_fields"][&plain], json!("initial"));
    assert_eq!(created["custom_fields"][&secret], json!("****"));
    assert_eq!(created["tags"], json!([tag_id.to_string()]));
    assert_eq!(secret_binding_count(&pool, id, &secret).await?, 1);

    // Omission keeps everything; an unrelated scalar write creates no new intent.
    let (status, kept) = request(
        &harness.app,
        &harness.cookie,
        "PATCH",
        &format!("{TERMINATIONS}/{id}"),
        Some(json!({"description":"kept"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "omission: {kept}");
    assert_eq!(kept["custom_fields"][&plain], json!("initial"));
    assert_eq!(kept["custom_fields"][&secret], json!("****"));
    assert_eq!(kept["tags"], json!([tag_id.to_string()]));
    assert_eq!(secret_binding_count(&pool, id, &secret).await?, 1);

    // Explicit clear of a plain field is stored as JSON null, not dropped.
    let (status, cleared) = request(
        &harness.app,
        &harness.cookie,
        "PATCH",
        &format!("{TERMINATIONS}/{id}"),
        Some(json!({"custom_fields": { plain.clone(): null }})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "explicit clear: {cleared}");
    let plain_text: Option<String> = sqlx::query_scalar(
        "SELECT custom_field_data->>$1 FROM circuits_virtualcircuittermination WHERE id=$2",
    )
    .bind(&plain)
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(plain_text, None, "an explicit clear is stored as null");

    // An unknown key is refused and changes no stored document.
    let before: Value = sqlx::query_scalar(
        "SELECT custom_field_data FROM circuits_virtualcircuittermination WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "PATCH",
        &format!("{TERMINATIONS}/{id}"),
        Some(json!({"custom_fields": {"unknown_key": 1}})),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unknown key refused");
    let after: Value = sqlx::query_scalar(
        "SELECT custom_field_data FROM circuits_virtualcircuittermination WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(before, after, "a refused key changes nothing");

    // Tags are replaced by the payload, and a blank secret clears its binding.
    let (status, retagged) = request(
        &harness.app,
        &harness.cookie,
        "PATCH",
        &format!("{TERMINATIONS}/{id}"),
        Some(json!({"tags": [], "custom_fields": { secret.clone(): "" }})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "tag clear/secret clear: {retagged}");
    assert_eq!(retagged["tags"], json!([]));
    assert!(retagged["custom_fields"][&secret].is_null());
    assert_eq!(secret_binding_count(&pool, id, &secret).await?, 0);
    // The read mask is not a value: it must not recreate the binding.
    let (status, masked) = request(
        &harness.app,
        &harness.cookie,
        "PATCH",
        &format!("{TERMINATIONS}/{id}"),
        Some(json!({"custom_fields": { secret.clone(): "****" }})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mask echo: {masked}");
    assert_eq!(secret_binding_count(&pool, id, &secret).await?, 0);

    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "PATCH",
        &format!("{TERMINATIONS}/{id}"),
        Some(json!({"custom_fields": { secret.clone(): "replaced" }})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "secret restore");
    assert_eq!(secret_binding_count(&pool, id, &secret).await?, 1);

    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{TERMINATIONS}/{id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "delete retires binding");
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM secret_usage_binding WHERE consumer_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(remaining, 0, "the row owns no binding after delete");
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

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_circuit_termination_current_echo_uses_commit_authority() -> TestResult {
    let harness = isolated_app::harness("pip368_vctca", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let circuit = create_virtual_circuit(&harness.app, &harness.cookie, &suffix).await?;
    let (device, interface, _, _, interface_name) =
        real_interface(&pool, &harness.app, &harness.cookie, "vctca").await?;
    let termination = create_termination(
        &harness.app,
        &harness.cookie,
        circuit,
        interface,
        "hub",
        "before the wait",
    )
    .await?;

    let (writer, writer_username) = seed_restricted_user(&pool, "pip368-vctca").await?;
    let interface_policy = format!("pip368 vctca interface {writer}");
    publish_policy(
        &harness.app,
        &harness.cookie,
        &read_policy(
            writer,
            &interface_policy,
            "allow",
            &["inventory"],
            vec![format!("inventory:{interface}")],
            None,
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &read_policy(
            writer,
            &format!("pip368 vctca device {writer}"),
            "allow",
            &["inventory", "connection_target"],
            vec![
                format!("inventory:{device}"),
                format!("connection_target:{device}"),
            ],
            None,
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 vctca update {writer}"),
            "allow",
            &["UPDATE"],
            &["inventory"],
            vec![format!("inventory:{termination}")],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_username).await?;

    // Ground the pre-wait state: the same caller sees the interface label.
    let (status, before) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{TERMINATIONS}/{termination}"),
        Some(json!({"description": "before the wait"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "pre-wait update: {before}");
    assert_eq!(before["interface_name"], json!(interface_name.as_str()));

    // Park a writer on the owning lock, then revoke ONLY the interface read.
    // `Update` stays granted, so the mutation must succeed and its echo must use
    // the authority current at commit.
    let mut holder = pool.begin().await?;
    let holder_pid = hold_hardware_graph(&mut holder).await?;
    let body = json!({"description": "written while waiting"}).to_string();
    let pending = axum::http::Request::builder()
        .method("PATCH")
        .uri(format!("{TERMINATIONS}/{termination}"))
        .header("content-type", "application/json")
        .header("cookie", writer_cookie.clone())
        .body(axum::body::Body::from(body))
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let app: Router = harness.app.clone();
    let waiting = tokio::spawn(async move { app.oneshot(pending).await });
    await_waiting_on(&pool, holder_pid).await?;
    let revoked = sqlx::query("UPDATE rbac_policy SET enabled = false WHERE name = $1")
        .bind(&interface_policy)
        .execute(&mut *holder)
        .await?
        .rows_affected();
    assert_eq!(revoked, 1, "the interface read is revoked while it waits");
    let client = redis::Client::open(common::redis_url(Some(8))?)?;
    let mut connection = redis::aio::ConnectionManager::new(client).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut connection)
        .await?;
    holder.commit().await?;

    let response = match tokio::time::timeout(std::time::Duration::from_secs(20), waiting).await?? {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let echo: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged interface needs no read right for the update: {echo}"
    );
    assert_eq!(
        echo["interface_id"],
        json!(interface.to_string()),
        "the structural interface id survives"
    );
    assert!(
        echo["interface_name"].is_null(),
        "the echo label must use the Read authority current at commit: {echo}"
    );
    let stored: String = sqlx::query_scalar(
        "SELECT description FROM circuits_virtualcircuittermination WHERE id = $1",
    )
    .bind(termination)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, "written while waiting");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
