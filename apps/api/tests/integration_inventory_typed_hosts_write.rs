//! PIP-368: Device/VirtualMachine mutation authorization and the atomic
//! primary-IP side effect.
//!
//! Every case is `#[ignore]`, needs an owned PostgreSQL and Redis fixture, and
//! assumes the documented backend suite command (`--test-threads=1`).
//!
//! Resource-id scoped policies are created through the public admin API.
//! Conditional typed device/VM policies are injected directly because Device
//! and VirtualMachine mutation scoping is still `ReadOnly`; those seeds are
//! labelled and the policy cache generation is bumped afterwards.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, login_and_get_cookie, request, unique_suffix,
};
use piping_inventory_domain::custom_fields::domain::{
    CustomFieldType, FilterLogic, NewCustomFieldDefinition, UiEditable, UiVisible,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct RestrictedSession {
    role: Uuid,
    cookie: String,
}

async fn seed_restricted_session(harness: &isolated_app::Harness) -> TestResult<RestrictedSession> {
    let pool = &harness.state.db_pool;
    let user = Uuid::now_v7();
    let username = format!("pip368-hosts-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) \
         VALUES ($1, $2, $3, 'active', 'local')",
    )
    .bind(user)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at) \
         SELECT $1, c.password_hash, now() FROM auth_user_credential c \
         JOIN identity_user u ON u.id = c.user_id WHERE u.username = $2",
    )
    .bind(user)
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    let role = Uuid::now_v7();
    sqlx::query("INSERT INTO rbac_role (id, name, description) VALUES ($1, $2, NULL)")
        .bind(role)
        .bind(format!("pip368-hosts-{role}"))
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO rbac_role_assignment (id, user_id, group_id, role_id) \
         VALUES ($1, $2, NULL, $3)",
    )
    .bind(Uuid::now_v7())
    .bind(user)
    .bind(role)
    .execute(pool)
    .await?;
    let cookie = login_and_get_cookie(&harness.app, &username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("restricted login failed")?;
    Ok(RestrictedSession { role, cookie })
}

async fn add_policy(
    harness: &isolated_app::Harness,
    role: Uuid,
    effect: &str,
    actions: Value,
    resources: Value,
) -> TestResult {
    let payload = json!({
        "name": format!("pip368-hosts-{}", unique_suffix()),
        "description": null,
        "effect": effect,
        "actions": actions,
        "resource_types": ["INVENTORY"],
        "resources": resources,
        "constraints": null,
        "subjects": [format!("role:{role}")],
        "enabled": true,
    });
    let (status, body) = json_request(
        harness,
        "POST",
        "/api/v1/admin/access-control/policies",
        payload,
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

/// Direct SQL seed for a typed constraint. Device/VM mutation scoping is still
/// `ReadOnly`, so this policy shape is not authorable through the public API;
/// the caller bumps the cache generation afterwards.
async fn add_typed_policy(
    pool: &PgPool,
    role: Uuid,
    effect: &str,
    actions: Value,
    resources: Value,
    constraints: Value,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, true)",
    )
    .bind(Uuid::now_v7())
    .bind(format!("pip368-hosts-typed-{}", unique_suffix()))
    .bind(effect)
    .bind(actions)
    .bind(json!(["INVENTORY"]))
    .bind(constraints)
    .bind(json!([format!("role:{role}")]))
    .bind(resources)
    .execute(pool)
    .await?;
    Ok(())
}

async fn bump_policy_cache() -> TestResult {
    bump_policy_cache_db(15).await
}

async fn bump_policy_cache_db(db: u8) -> TestResult {
    let client = redis::Client::open(common::redis_url(Some(db))?)?;
    let mut connection = redis::aio::ConnectionManager::new(client).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut connection)
        .await?;
    Ok(())
}

async fn json_request(
    harness: &isolated_app::Harness,
    method: &str,
    path: &str,
    body: Value,
    cookie: Option<&str>,
) -> TestResult<(StatusCode, Value)> {
    let payload = body.to_string();
    let (status, bytes) = request(&harness.app, method, path, Some(&payload), cookie).await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, value))
}

async fn device_refs(harness: &isolated_app::Harness, id: Uuid) -> TestResult<(Uuid, Uuid, Uuid)> {
    Ok(
        sqlx::query_as("SELECT site_id, role_id, device_type_id FROM dcim_device WHERE id = $1")
            .bind(id)
            .fetch_one(&harness.state.db_pool)
            .await?,
    )
}

fn device_payload(
    name: &str,
    site_id: Uuid,
    role_id: Uuid,
    device_type_id: Uuid,
    primary_ip: Option<&str>,
) -> Value {
    let mut payload = json!({
        "name": name,
        "site_id": site_id,
        "role_id": role_id,
        "device_type_id": device_type_id,
    });
    if let Some(address) = primary_ip {
        payload["primary_ip"] = json!(address);
    }
    payload
}

async fn device_name(harness: &isolated_app::Harness, id: Uuid) -> TestResult<String> {
    Ok(
        sqlx::query_scalar("SELECT name FROM dcim_device WHERE id = $1")
            .bind(id)
            .fetch_one(&harness.state.db_pool)
            .await?,
    )
}

async fn count_text(pool: &PgPool, sql: &'static str, value: &str) -> TestResult<i64> {
    Ok(sqlx::query_scalar(sql).bind(value).fetch_one(pool).await?)
}

async fn count_uuid(pool: &PgPool, sql: &'static str, value: Uuid) -> TestResult<i64> {
    Ok(sqlx::query_scalar(sql).bind(value).fetch_one(pool).await?)
}

/// A valid unique-ish IPv4 address for the isolated database.
fn test_address(prefix: &str) -> String {
    let value = Uuid::now_v7().as_u128();
    format!("{prefix}.{}.{}", (value >> 8) % 250 + 2, value % 250 + 2)
}

async fn seed_site(harness: &isolated_app::Harness, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_site (id, custom_field_data, name, slug, status, facility, \
         description, physical_address, shipping_address, comments) \
         VALUES ($1, '{}', $2, $2, 'active', '', '', '', '', '')",
    )
    .bind(id)
    .bind(name)
    .execute(&harness.state.db_pool)
    .await?;
    Ok(id)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_update_and_delete_authorize_the_persisted_object() -> TestResult {
    let harness = isolated_app::harness("pip368_hosts_write", 15).await?;
    let (allowed, _allowed_name) = common::seed_device(&harness.state.db_pool, "allowed").await?;
    let (denied, denied_name) = common::seed_device(&harness.state.db_pool, "denied").await?;
    let (site, role, device_type) = device_refs(&harness, allowed).await?;
    let denied_refs = device_refs(&harness, denied).await?;
    let session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE", "DELETE"]),
        json!([format!("inventory:{allowed}")]),
    )
    .await?;

    let denied_body = device_payload(
        &format!("denied-rename-{}", unique_suffix()),
        denied_refs.0,
        denied_refs.1,
        denied_refs.2,
        None,
    );
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/devices/{denied}"),
        denied_body,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(device_name(&harness, denied).await?, denied_name);

    let (status, body) = json_request(
        &harness,
        "DELETE",
        &format!("/api/v1/inventory/devices/{denied}"),
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        count_uuid(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM dcim_device WHERE id=$1",
            denied
        )
        .await?,
        1
    );

    let allowed_name = format!("allowed-rename-{}", unique_suffix());
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/devices/{allowed}"),
        device_payload(&allowed_name, site, role, device_type, None),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(device_name(&harness, allowed).await?, allowed_name);

    let (status, body) = json_request(
        &harness,
        "DELETE",
        &format!("/api/v1/inventory/devices/{allowed}"),
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_machine_update_and_delete_authorize_the_persisted_object() -> TestResult {
    let harness = isolated_app::harness("pip368_hosts_write", 15).await?;
    let seed = |name: String| {
        let id = Uuid::now_v7();
        (id, name)
    };
    let (allowed, allowed_name) = seed(format!("vm-allowed-{}", unique_suffix()));
    let (denied, denied_name) = seed(format!("vm-denied-{}", unique_suffix()));
    for (id, name) in [(&allowed, &allowed_name), (&denied, &denied_name)] {
        sqlx::query(
            "INSERT INTO virtualization_virtualmachine (id, custom_field_data, name, status, \
             comments, description, serial, start_on_boot, interface_count, virtual_disk_count) \
             VALUES ($1, '{}', $2, 'active', '', '', '', '', 0, 0)",
        )
        .bind(id)
        .bind(name)
        .execute(&harness.state.db_pool)
        .await?;
    }
    let session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE", "DELETE"]),
        json!([format!("inventory:{allowed}")]),
    )
    .await?;

    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/virtual_machines/{denied}"),
        json!({"name": format!("vm-denied-rename-{}", unique_suffix())}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let name: String =
        sqlx::query_scalar("SELECT name FROM virtualization_virtualmachine WHERE id=$1")
            .bind(denied)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(name, denied_name);

    let (status, body) = json_request(
        &harness,
        "DELETE",
        &format!("/api/v1/inventory/virtual_machines/{denied}"),
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let renamed = format!("vm-allowed-rename-{}", unique_suffix());
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/virtual_machines/{allowed}"),
        json!({"name": renamed}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = json_request(
        &harness,
        "DELETE",
        &format!("/api/v1/inventory/virtual_machines/{allowed}"),
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_update_checks_preimage_postimage_and_unchanged_references() -> TestResult {
    let harness = isolated_app::harness("pip368_hosts_write", 15).await?;
    let (device, _original_name) =
        common::seed_device(&harness.state.db_pool, "conditional").await?;
    let (site, role, device_type) = device_refs(&harness, device).await?;
    let other_site = seed_site(&harness, &format!("other-{}", unique_suffix())).await?;
    let session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
    )
    .await?;
    // Direct fixture: typed Device mutation constraints are not authorable yet.
    for status in ["planned", "locked"] {
        add_typed_policy(
            &harness.state.db_pool,
            session.role,
            "deny",
            json!(["UPDATE"]),
            json!(["inventory:*"]),
            json!({"attributes": {"object_type": "dcim.device", "status": status}}),
        )
        .await?;
    }
    bump_policy_cache().await?;

    // Unchanged references do not require READ authority on the parent rows.
    let metadata_name = format!("metadata-{}", unique_suffix());
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/devices/{device}"),
        device_payload(&metadata_name, site, role, device_type, None),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The effective postimage cannot move into a denied status.
    let mut escape = device_payload(
        &format!("escape-{}", unique_suffix()),
        site,
        role,
        device_type,
        None,
    );
    escape["status"] = json!("planned");
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/devices/{device}"),
        escape,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(device_name(&harness, device).await?, metadata_name);

    // The locked preimage cannot be moved out of a denied status.
    let (locked, _) = common::seed_device(&harness.state.db_pool, "locked").await?;
    let locked_refs = device_refs(&harness, locked).await?;
    sqlx::query("UPDATE dcim_device SET status='locked' WHERE id=$1")
        .bind(locked)
        .execute(&harness.state.db_pool)
        .await?;
    let mut unlock = device_payload(
        &format!("unlock-{}", unique_suffix()),
        locked_refs.0,
        locked_refs.1,
        locked_refs.2,
        None,
    );
    unlock["status"] = json!("active");
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/devices/{locked}"),
        unlock,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let persisted_status: String = sqlx::query_scalar("SELECT status FROM dcim_device WHERE id=$1")
        .bind(locked)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(persisted_status, "locked");

    // A moved reference without READ on the target is refused before persistence.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/devices/{device}"),
        device_payload(&metadata_name, other_site, role, device_type, None),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let persisted_site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(device)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(persisted_site, site);

    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["READ"]),
        json!([format!("inventory:{other_site}")]),
    )
    .await?;
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/devices/{device}"),
        device_payload(&metadata_name, other_site, role, device_type, None),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let persisted_site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(device)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(persisted_site, other_site);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_primary_ip_denial_rolls_back_host_and_secret_edits() -> TestResult {
    let harness = isolated_app::harness("pip368_hosts_write", 15).await?;
    let (device, original_name) = common::seed_device(&harness.state.db_pool, "ipi").await?;
    let (site, role, device_type) = device_refs(&harness, device).await?;
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label='dcim' AND model='device'",
    )
    .fetch_one(&harness.state.db_pool)
    .await?;
    let field = format!("pip368_device_secret_{}", unique_suffix());
    harness
        .state
        .services
        .custom_field_definitions
        .create(NewCustomFieldDefinition {
            name: field.clone(),
            label: field.clone(),
            field_type: CustomFieldType::Text,
            description: String::new(),
            group_name: String::new(),
            required: false,
            enforce_unique: false,
            is_secret: true,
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
    let mut set = Map::new();
    set.insert(field.clone(), json!("original-secret"));
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token("dcim.device", &set, Default::default())
        .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(device, outcome.secret_intents)
        .await?;
    let before_fields: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_device WHERE id=$1")
            .bind(device)
            .fetch_one(&harness.state.db_pool)
            .await?;

    let session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{device}")]),
    )
    .await?;

    // No IP/interface CREATE policy: the primary-IP step is refused and the
    // whole host/secret update rolls back.
    let mut changed = Map::new();
    changed.insert(field.clone(), json!("changed-secret"));
    let address = test_address("10.253");
    let mut payload = device_payload(
        &format!("ipi-denied-{}", unique_suffix()),
        site,
        role,
        device_type,
        Some(address.as_str()),
    );
    payload["custom_fields"] = Value::Object(changed);
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/devices/{device}"),
        payload,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(device_name(&harness, device).await?, original_name);
    let after_fields: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_device WHERE id=$1")
            .bind(device)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(after_fields, before_fields);
    assert_eq!(
        harness
            .state
            .services
            .custom_field_values
            .reveal_secret(device, &field)
            .await?,
        Some("original-secret".to_owned())
    );
    assert_eq!(
        count_uuid(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM dcim_interface WHERE device_id=$1",
            device
        )
        .await?,
        0
    );
    assert_eq!(
        count_text(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM ipam_ipaddress WHERE address=$1::inet",
            &format!("{address}/32")
        )
        .await?,
        0
    );

    // Host creation with a primary IP: host CREATE does not imply interface/IP
    // CREATE, so the refused item leaves no orphan rows.
    let create_session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        create_session.role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
    )
    .await?;
    for (action, resource) in [
        ("READ", format!("inventory:{site}")),
        ("READ", format!("inventory:{role}")),
        ("READ", format!("inventory:{device_type}")),
    ] {
        add_policy(
            &harness,
            create_session.role,
            "allow",
            json!([action]),
            json!([resource]),
        )
        .await?;
    }
    // Direct fixture: a typed CREATE deny on the IP class is not authorable yet,
    // but proves the host CREATE grant does not cover the IP create.
    add_typed_policy(
        &harness.state.db_pool,
        create_session.role,
        "deny",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        json!({"attributes": {"object_type": "ipam.ipaddress"}}),
    )
    .await?;
    bump_policy_cache().await?;
    let create_name = format!("ipi-create-{}", unique_suffix());
    let create_address = test_address("10.254");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/devices",
        device_payload(
            &create_name,
            site,
            role,
            device_type,
            Some(create_address.as_str()),
        ),
        Some(&create_session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        count_text(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM dcim_device WHERE name=$1",
            &create_name
        )
        .await?,
        0
    );
    assert_eq!(
        count_text(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM ipam_ipaddress WHERE address=$1::inet",
            &format!("{create_address}/32")
        )
        .await?,
        0
    );
    assert_eq!(
        count_text(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM dcim_interface i LEFT JOIN dcim_device d ON d.id=i.device_id \
             WHERE i.name=$1 AND d.id IS NULL",
            "mgmt0"
        )
        .await?,
        0
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_primary_ip_flow_assigns_interface_and_address() -> TestResult {
    let harness = isolated_app::harness("pip368_hosts_write", 15).await?;
    let (device, _) = common::seed_device(&harness.state.db_pool, "ipflow").await?;
    let (site, role, device_type) = device_refs(&harness, device).await?;
    let address = test_address("10.250");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/devices",
        device_payload(
            &format!("ipflow-{}", unique_suffix()),
            site,
            role,
            device_type,
            Some(address.as_str()),
        ),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["primary_ip"],
        json!(address.split('/').next().unwrap_or(&address))
    );
    let created = Uuid::parse_str(body["id"].as_str().ok_or("device id")?)?;
    let primary_ip4: Option<Uuid> =
        sqlx::query_scalar("SELECT primary_ip4_id FROM dcim_device WHERE id=$1")
            .bind(created)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert!(primary_ip4.is_some());
    assert_eq!(
        count_uuid(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM dcim_interface WHERE device_id=$1 AND mgmt_only=true",
            created
        )
        .await?,
        1
    );
    assert_eq!(
        count_text(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM ipam_ipaddress WHERE address=$1::inet",
            &format!("{address}/32")
        )
        .await?,
        1
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_machine_primary_ip_denial_leaves_no_host_or_orphan() -> TestResult {
    let harness = isolated_app::harness("pip368_hosts_write", 15).await?;
    let live_session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        live_session.role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
    )
    .await?;
    // Direct fixture: a typed CREATE deny on the IP class is not authorable yet.
    add_typed_policy(
        &harness.state.db_pool,
        live_session.role,
        "deny",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        json!({"attributes": {"object_type": "ipam.ipaddress"}}),
    )
    .await?;
    bump_policy_cache().await?;
    let name = format!("vm-denied-{}", unique_suffix());
    let address = test_address("10.251");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/virtual_machines",
        json!({"name": name.clone(), "primary_ip": address.clone()}),
        Some(&live_session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        count_text(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM virtualization_virtualmachine WHERE name=$1",
            &name
        )
        .await?,
        0
    );
    assert_eq!(
        count_text(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM ipam_ipaddress WHERE address=$1::inet",
            &format!("{address}/32")
        )
        .await?,
        0
    );
    assert_eq!(
        count_text(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM virtualization_vminterface i \
             LEFT JOIN virtualization_virtualmachine v ON v.id=i.virtual_machine_id \
             WHERE i.name=$1 AND v.id IS NULL",
            "mgmt0"
        )
        .await?,
        0
    );

    let authorized_name = format!("vm-flow-{}", unique_suffix());
    let authorized_address = test_address("10.252");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/virtual_machines",
        json!({"name": authorized_name.clone(), "primary_ip": authorized_address.clone()}),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let vm_id = Uuid::parse_str(body["id"].as_str().ok_or("vm id")?)?;
    assert_eq!(
        count_uuid(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM virtualization_vminterface WHERE virtual_machine_id=$1",
            vm_id
        )
        .await?,
        1
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn primary_ip_never_reassigns_a_foreign_host_address() -> TestResult {
    let harness = isolated_app::harness("pip368_hosts_write", 15).await?;
    let (first, _) = common::seed_device(&harness.state.db_pool, "owner-a").await?;
    let (site, role, device_type) = device_refs(&harness, first).await?;
    let address = test_address("10.249");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/devices",
        device_payload(
            &format!("owner-a-{}", unique_suffix()),
            site,
            role,
            device_type,
            Some(address.as_str()),
        ),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let first = Uuid::parse_str(body["id"].as_str().ok_or("first id")?)?;
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/devices",
        device_payload(
            &format!("owner-b-{}", unique_suffix()),
            site,
            role,
            device_type,
            Some(address.as_str()),
        ),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let second = Uuid::parse_str(body["id"].as_str().ok_or("second id")?)?;

    assert_eq!(
        count_text(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM ipam_ipaddress WHERE address=$1::inet",
            &format!("{address}/32")
        )
        .await?,
        2,
        "a foreign host's address must not be detached"
    );
    for device in [first, second] {
        let owned: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM ipam_ipaddress i \
             JOIN dcim_interface di ON di.id=i.assigned_object_id \
             WHERE i.address=$1::inet AND di.device_id=$2",
        )
        .bind(format!("{address}/32"))
        .bind(device)
        .fetch_one(&harness.state.db_pool)
        .await?;
        assert_eq!(owned, 1);
    }

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn mutation_response_withholds_a_primary_ip_label_without_read() -> TestResult {
    let harness = isolated_app::harness("pip368_hosts_write", 15).await?;
    let (device, _) = common::seed_device(&harness.state.db_pool, "label").await?;
    let (site, role, device_type) = device_refs(&harness, device).await?;
    let session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{device}")]),
    )
    .await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
    )
    .await?;
    let address = test_address("10.248");
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/devices/{device}"),
        device_payload(
            &format!("label-{}", unique_suffix()),
            site,
            role,
            device_type,
            Some(address.as_str()),
        ),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["primary_ip"],
        Value::Null,
        "a caller without IP read must not receive the address label"
    );
    let assigned: Option<Uuid> =
        sqlx::query_scalar("SELECT primary_ip4_id FROM dcim_device WHERE id=$1")
            .bind(device)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert!(assigned.is_some(), "the write itself still committed");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_waiting_writer_rechecks_a_revoked_token() -> TestResult {
    let harness = isolated_app::harness("pip368_hosts_write", 15).await?;
    let (device, original_name) = common::seed_device(&harness.state.db_pool, "waiting").await?;
    let (site, role, device_type) = device_refs(&harness, device).await?;
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/user/settings/api-tokens",
        json!({
            "name": format!("pip368-hosts-{}", unique_suffix()),
            "scopes": [{
                "action": "update",
                "resource_type": "inventory",
                "resource_pattern": format!("inventory:{device}"),
            }],
        }),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let token_id = Uuid::parse_str(token.split('_').nth(1).ok_or("token id")?)?;

    let mut holder = harness.state.db_pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let renamed = format!("waiting-rename-{}", unique_suffix());
    let payload = device_payload(&renamed, site, role, device_type, None).to_string();
    let request = Request::builder()
        .method("PUT")
        .uri(format!("/api/v1/inventory/devices/{device}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(payload))?;
    let app: Router = harness.app.clone();
    let writer = tokio::spawn(async move { app.oneshot(request).await });
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                 WHERE l.locktype='advisory' AND NOT l.granted \
                   AND $1 = ANY(pg_blocking_pids(l.pid)))",
            )
            .bind(holder_pid)
            .fetch_one(&mut *holder)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    let affected = sqlx::query(
        "UPDATE auth_user_api_token SET status='revoked', revoked_at=now() WHERE id=$1",
    )
    .bind(token_id)
    .execute(&mut *holder)
    .await?
    .rows_affected();
    assert_eq!(affected, 1);
    holder.commit().await?;
    let response = tokio::time::timeout(Duration::from_secs(20), writer).await???;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(device_name(&harness, device).await?, original_name);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn virtual_machine_conditional_create_allows_without_coarse_grant() -> TestResult {
    let harness = isolated_app::harness("pip368_hosts_write", 8).await?;
    let session = seed_restricted_session(&harness).await?;
    // Direct SQL typed mutation policy: Site/VM mutation scoping is still
    // ReadOnly, so this shape cannot be authored through the public API yet.
    add_typed_policy(
        &harness.state.db_pool,
        session.role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        json!({"attributes": {
            "object_type": "virtualization.virtualmachine",
            "status": "active"
        }}),
    )
    .await?;
    bump_policy_cache_db(8).await?;

    let allowed_name = format!("vm-conditional-{}", unique_suffix());
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/virtual_machines",
        json!({"name": allowed_name, "status": "active"}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let denied_name = format!("vm-conditional-denied-{}", unique_suffix());
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/virtual_machines",
        json!({"name": denied_name, "status": "planned"}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        count_text(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM virtualization_virtualmachine WHERE name=$1",
            &denied_name
        )
        .await?,
        0
    );

    let bulk_allowed = format!("vm-bulk-allowed-{}", unique_suffix());
    let bulk_denied = format!("vm-bulk-denied-{}", unique_suffix());
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/virtual_machines/bulk",
        json!({"items": [
            {"name": bulk_allowed, "status": "active"},
            {"name": bulk_denied, "status": "planned"},
        ]}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"].as_array().ok_or("created")?.len(), 1);
    assert_eq!(body["errors"][0]["index"], json!(2));
    assert_eq!(
        count_text(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM virtualization_virtualmachine WHERE name=$1",
            &bulk_denied
        )
        .await?,
        0
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn device_conditional_create_allows_without_coarse_grant() -> TestResult {
    let harness = isolated_app::harness("pip368_hosts_write", 8).await?;
    let (fixture, _) = common::seed_device(&harness.state.db_pool, "conditional-device").await?;
    let (site, role, device_type) = device_refs(&harness, fixture).await?;
    let session = seed_restricted_session(&harness).await?;
    for resource in [
        format!("inventory:{site}"),
        format!("inventory:{role}"),
        format!("inventory:{device_type}"),
    ] {
        add_policy(
            &harness,
            session.role,
            "allow",
            json!(["READ"]),
            json!([resource]),
        )
        .await?;
    }
    add_typed_policy(
        &harness.state.db_pool,
        session.role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        json!({"attributes": {"object_type": "dcim.device", "status": "active"}}),
    )
    .await?;
    bump_policy_cache_db(8).await?;

    let allowed_name = format!("device-conditional-{}", unique_suffix());
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/devices",
        device_payload(&allowed_name, site, role, device_type, None),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // Planned status is outside the stored candidate allow.
    let planned_name = format!("device-conditional-planned-{}", unique_suffix());
    let mut planned = device_payload(&planned_name, site, role, device_type, None);
    planned["status"] = json!("planned");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/devices",
        planned,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        count_text(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM dcim_device WHERE name=$1",
            &planned_name
        )
        .await?,
        0
    );

    let bulk_allowed = format!("device-bulk-allowed-{}", unique_suffix());
    let bulk_denied = format!("device-bulk-denied-{}", unique_suffix());
    let mut bulk_planned = device_payload(&bulk_denied, site, role, device_type, None);
    bulk_planned["status"] = json!("planned");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/devices/bulk",
        json!({"items": [
            device_payload(&bulk_allowed, site, role, device_type, None),
            bulk_planned,
        ]}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"].as_array().ok_or("created")?.len(), 1);
    assert_eq!(body["errors"][0]["index"], json!(2));
    assert_eq!(
        count_text(
            &harness.state.db_pool,
            "SELECT COUNT(*) FROM dcim_device WHERE name=$1",
            &bulk_denied
        )
        .await?,
        0
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
