//! PIP-367: typed Inventory Read visibility for Device and VirtualMachine.
//!
//! Every read here goes through the real router, the real policy repository and
//! the real evaluator; nothing mocks the policy engine. The fixture seeds the
//! policy rows directly because typed authoring for these two content types is
//! not adopted yet, which is exactly the combination the typed compiler must
//! support: a registered (coarse) row type compiles for read, while authoring
//! stays closed.
//!
//! Covered: tenant- and site-scoped allow/deny, an `object_type`-only grant with
//! the same UUID present in both host tables, a pinned personal-token ceiling, a
//! connection-target-only caller, an Inventory-only caller, and a legacy
//! attribute branch reported by policy id without copying its value.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::http::StatusCode;
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, login_and_get_cookie, request, request_with_auth,
};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// A value that must never appear in a policy diagnostic.
const CANARY: &str = "CANARY-tenant-scope-value";

struct PolicySpec {
    effect: &'static str,
    resource_type: &'static str,
    constraints: Option<Value>,
    resources: Value,
}

fn inventory_allow(constraints: Option<Value>) -> PolicySpec {
    PolicySpec {
        effect: "allow",
        resource_type: "INVENTORY",
        constraints,
        resources: json!(["*"]),
    }
}

fn connection_target_allow() -> PolicySpec {
    PolicySpec {
        effect: "allow",
        resource_type: "CONNECTION_TARGET",
        constraints: None,
        resources: json!(["*"]),
    }
}

async fn insert_policy(
    pool: &sqlx::PgPool,
    user_id: Uuid,
    name: &str,
    spec: &PolicySpec,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy \
         (id, name, effect, actions, resource_types, constraints, subjects, resources, enabled) \
         VALUES ($1, $2, $3, '[\"READ\"]', $4, $5, $6, $7, true)",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(spec.effect)
    .bind(json!([spec.resource_type]))
    .bind(spec.constraints.clone())
    .bind(json!([format!("user:{user_id}")]))
    .bind(spec.resources.clone())
    .execute(pool)
    .await?;
    Ok(())
}

/// Create a local reader that can log in, then attach the given policies.
async fn reader(
    pool: &sqlx::PgPool,
    app: &axum::Router,
    label: &str,
    specs: &[PolicySpec],
) -> TestResult<String> {
    let user_id = Uuid::now_v7();
    let username = format!("{label}-{user_id}");
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) \
         VALUES ($1, $2, $3, 'active', 'local')",
    )
    .bind(user_id)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at) \
         SELECT $1, c.password_hash, now() FROM auth_user_credential c \
         JOIN identity_user u ON u.id = c.user_id WHERE u.username = $2",
    )
    .bind(user_id)
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    for (index, spec) in specs.iter().enumerate() {
        insert_policy(pool, user_id, &format!("{username}-{index}"), spec).await?;
    }
    let cookie = login_and_get_cookie(app, &username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("fixture login failed")?;
    Ok(cookie)
}

async fn get(app: &axum::Router, path: &str, cookie: &str) -> TestResult<(StatusCode, Value)> {
    let (status, body) = request(app, "GET", path, None, Some(cookie)).await?;
    Ok((status, serde_json::from_slice(&body)?))
}

async fn get_ok(app: &axum::Router, path: &str, cookie: &str) -> TestResult<Value> {
    let (status, body) = request(app, "GET", path, None, Some(cookie)).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET {path}: {}",
        String::from_utf8_lossy(&body)
    );
    Ok(serde_json::from_slice(&body)?)
}

async fn bearer_get(
    app: &axum::Router,
    path: &str,
    token: &str,
    expected: StatusCode,
) -> TestResult<Value> {
    let (status, body) = request_with_auth(app, "GET", path, None, None, Some(token)).await?;
    assert_eq!(
        status,
        expected,
        "bearer GET {path}: {}",
        String::from_utf8_lossy(&body)
    );
    Ok(serde_json::from_slice(&body)?)
}

fn item_ids(page: &Value) -> Vec<String> {
    page["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

async fn seed_tenant(pool: &sqlx::PgPool, label: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_tenant (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}', $2, $2, '', '')",
    )
    .bind(id)
    .bind(format!("{label}-{id}"))
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_vm(
    pool: &sqlx::PgPool,
    id: Uuid,
    name: &str,
    site_id: Uuid,
    role_id: Uuid,
    tenant_id: Uuid,
) -> TestResult {
    sqlx::query(
        "INSERT INTO virtualization_virtualmachine \
         (id, custom_field_data, name, status, comments, description, interface_count, \
          virtual_disk_count, serial, start_on_boot, site_id, role_id, tenant_id) \
         VALUES ($1, '{}', $2, 'active', '', '', 0, 0, '', 'inherit', $3, $4, $5)",
    )
    .bind(id)
    .bind(name)
    .bind(site_id)
    .bind(role_id)
    .bind(tenant_id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn issue_token(
    app: &axum::Router,
    admin: &str,
    name: &str,
    scopes: Value,
) -> TestResult<String> {
    let payload = json!({"name": name, "scopes": scopes}).to_string();
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&payload),
        Some(admin),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "token issuance: {}",
        String::from_utf8_lossy(&body)
    );
    let body: Value = serde_json::from_slice(&body)?;
    Ok(body["token_value"]
        .as_str()
        .ok_or("token_value missing")?
        .to_string())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn typed_host_read_visibility_filters_rows_and_details() -> TestResult {
    let harness = isolated_app::harness("pip367_hosts", 5).await?;
    let pool = harness.state.db_pool.clone();
    let app = harness.app.clone();
    let admin = harness.cookie.clone();
    let prefix = format!("pip367-host-{}", common::unique_suffix());

    let (device_a, _) = common::seed_device(&pool, &prefix).await?;
    let (device_b, _) = common::seed_device(&pool, &prefix).await?;
    let (site_a, role_a): (Uuid, Uuid) =
        sqlx::query_as("SELECT site_id, role_id FROM dcim_device WHERE id = $1")
            .bind(device_a)
            .fetch_one(&pool)
            .await?;
    let (site_b, role_b): (Uuid, Uuid) =
        sqlx::query_as("SELECT site_id, role_id FROM dcim_device WHERE id = $1")
            .bind(device_b)
            .fetch_one(&pool)
            .await?;
    let tenant_a = seed_tenant(&pool, &format!("{prefix}-a")).await?;
    let tenant_b = seed_tenant(&pool, &format!("{prefix}-b")).await?;
    for (device, tenant) in [(device_a, tenant_a), (device_b, tenant_b)] {
        sqlx::query("UPDATE dcim_device SET tenant_id = $2 WHERE id = $1")
            .bind(device)
            .bind(tenant)
            .execute(&pool)
            .await?;
    }
    // The two virtual machines reuse the device UUIDs so a type-only grant can
    // only be explained by the row's canonical object_type.
    seed_vm(
        &pool,
        device_a,
        &format!("{prefix}-vm-a"),
        site_a,
        role_a,
        tenant_a,
    )
    .await?;
    seed_vm(
        &pool,
        device_b,
        &format!("{prefix}-vm-b"),
        site_b,
        role_b,
        tenant_b,
    )
    .await?;

    let device_list = format!("/api/v1/inventory/devices?search={prefix}");
    let vm_list = format!("/api/v1/inventory/virtual_machines?search={prefix}");
    let device_a_path = format!("/api/v1/inventory/devices/{device_a}");
    let device_b_path = format!("/api/v1/inventory/devices/{device_b}");
    let missing_path = format!("/api/v1/inventory/devices/{}", Uuid::now_v7());
    let vm_a_path = format!("/api/v1/inventory/virtual_machines/{device_a}");

    // Tenant-scoped Inventory grant: only the device in tenant_a is visible,
    // and the same policy grants no virtual machine.
    let tenant_reader = reader(
        &pool,
        &app,
        "typed-tenant",
        &[
            connection_target_allow(),
            inventory_allow(Some(json!({
                "attributes": {"object_type": "dcim.device", "tenant_id": tenant_a}
            }))),
        ],
    )
    .await?;
    let page = get_ok(&app, &device_list, &tenant_reader).await?;
    assert_eq!(page["total"], json!(1));
    assert_eq!(item_ids(&page), vec![device_a.to_string()]);
    let (status, detail) = get(&app, &device_a_path, &tenant_reader).await?;
    assert_eq!(status, StatusCode::OK, "device detail: {detail}");
    for path in [&device_b_path, &missing_path] {
        assert_eq!(
            get(&app, path, &tenant_reader).await?.0,
            StatusCode::NOT_FOUND,
            "hidden and missing device ids must read the same: {path}"
        );
    }
    assert_eq!(
        get_ok(&app, &vm_list, &tenant_reader).await?["total"],
        json!(0)
    );

    // Site-scoped deny removes exactly one row; the rest of the page stays.
    let site_denied = reader(
        &pool,
        &app,
        "typed-site-deny",
        &[
            connection_target_allow(),
            inventory_allow(None),
            PolicySpec {
                effect: "deny",
                resource_type: "INVENTORY",
                constraints: Some(json!({
                    "attributes": {"object_type": "dcim.device", "site_id": site_b}
                })),
                resources: json!(["*"]),
            },
        ],
    )
    .await?;
    let page = get_ok(&app, &device_list, &site_denied).await?;
    assert_eq!(page["total"], json!(1));
    assert_eq!(item_ids(&page), vec![device_a.to_string()]);
    assert_eq!(
        get(&app, &device_b_path, &site_denied).await?.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&app, &device_a_path, &site_denied).await?.0,
        StatusCode::OK
    );

    // Type-only grant: the VM rows are visible, and the device rows that share
    // their UUIDs are not.
    let type_only = reader(
        &pool,
        &app,
        "typed-type-only",
        &[
            connection_target_allow(),
            inventory_allow(Some(json!({
                "attributes": {"object_type": "virtualization.virtualmachine"}
            }))),
        ],
    )
    .await?;
    assert_eq!(
        get_ok(&app, &device_list, &type_only).await?["total"],
        json!(0)
    );
    let page = get_ok(&app, &vm_list, &type_only).await?;
    assert_eq!(page["total"], json!(2));
    assert!(item_ids(&page).contains(&device_a.to_string()));
    assert_eq!(get(&app, &vm_a_path, &type_only).await?.0, StatusCode::OK);

    // A connection-target grant alone does not grant Inventory metadata.
    let ct_only = reader(&pool, &app, "typed-ct-only", &[connection_target_allow()]).await?;
    for path in [&device_list, &vm_list, &device_a_path] {
        assert_eq!(
            get(&app, path, &ct_only).await?.0,
            StatusCode::FORBIDDEN,
            "connection-target rights must not authorize Inventory: {path}"
        );
    }

    // An Inventory grant alone does not authorize a host the caller cannot
    // connect to: the connection-target predicate still applies.
    let inventory_only = reader(
        &pool,
        &app,
        "typed-inventory-only",
        &[inventory_allow(None)],
    )
    .await?;
    assert_eq!(
        get_ok(&app, &device_list, &inventory_only).await?["total"],
        json!(0)
    );
    assert_eq!(
        get_ok(&app, &vm_list, &inventory_only).await?["total"],
        json!(0)
    );
    assert_eq!(
        get(&app, &device_a_path, &inventory_only).await?.0,
        StatusCode::NOT_FOUND
    );

    // A legacy attribute branch without an object_type discriminator is
    // reported with its policy id and keys, never with its value.
    let ambiguous_policy = Uuid::now_v7();
    let ambiguous_user = Uuid::now_v7();
    let ambiguous_name = format!("typed-ambiguous-{ambiguous_user}");
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) \
         VALUES ($1, $2, $3, 'active', 'local')",
    )
    .bind(ambiguous_user)
    .bind(&ambiguous_name)
    .bind(format!("{ambiguous_name}@test.local"))
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at) \
         SELECT $1, c.password_hash, now() FROM auth_user_credential c \
         JOIN identity_user u ON u.id = c.user_id WHERE u.username = $2",
    )
    .bind(ambiguous_user)
    .bind(TEST_ADMIN_USERNAME)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO rbac_policy \
         (id, name, effect, actions, resource_types, constraints, subjects, resources, enabled) \
         VALUES ($1, $2, 'allow', '[\"READ\"]', '[\"CONNECTION_TARGET\"]', NULL, $3, '[\"*\"]', true)",
    )
    .bind(Uuid::now_v7())
    .bind(format!("{ambiguous_name}-ct"))
    .bind(json!([format!("user:{ambiguous_user}")]))
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO rbac_policy \
         (id, name, effect, actions, resource_types, constraints, subjects, resources, enabled) \
         VALUES ($1, $2, 'allow', '[\"READ\"]', '[\"INVENTORY\"]', $3, $4, '[\"*\"]', true)",
    )
    .bind(ambiguous_policy)
    .bind(format!("{ambiguous_name}-inventory"))
    .bind(json!({"attributes": {"site_id": CANARY}}))
    .bind(json!([format!("user:{ambiguous_user}")]))
    .execute(&pool)
    .await?;
    let ambiguous = login_and_get_cookie(&app, &ambiguous_name, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("ambiguous fixture login failed")?;
    let (status, body) = request(&app, "GET", &device_list, None, Some(&ambiguous)).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let message = String::from_utf8(body)?;
    assert!(
        message.contains(&ambiguous_policy.to_string()),
        "the diagnostic must name the policy id: {message}"
    );
    assert!(
        message.contains("site_id"),
        "the diagnostic must name the attribute branch: {message}"
    );
    assert!(
        !message.contains(CANARY),
        "the diagnostic must not copy a constraint value: {message}"
    );

    // A personal token pinned to one Inventory row is a per-row ceiling, not a
    // blanket denial and not the whole estate.
    let pinned = issue_token(
        &app,
        &admin,
        &format!("{prefix}-pinned"),
        json!([
            {"action": "read", "resource_type": "connection_target"},
            {"action": "read", "resource_type": "inventory",
             "resource_pattern": format!("inventory:{device_a}")}
        ]),
    )
    .await?;
    let page = bearer_get(&app, &device_list, &pinned, StatusCode::OK).await?;
    assert_eq!(page["total"], json!(1));
    assert_eq!(item_ids(&page), vec![device_a.to_string()]);
    bearer_get(&app, &device_a_path, &pinned, StatusCode::OK).await?;
    for path in [&device_b_path, &missing_path] {
        bearer_get(&app, path, &pinned, StatusCode::NOT_FOUND).await?;
    }

    // A token without an Inventory scope grants no Inventory metadata.
    let ct_scoped = issue_token(
        &app,
        &admin,
        &format!("{prefix}-ct-scope"),
        json!([{"action": "read", "resource_type": "connection_target"}]),
    )
    .await?;
    bearer_get(&app, &device_list, &ct_scoped, StatusCode::FORBIDDEN).await?;

    isolated_app::shutdown(harness).await?;
    Ok(())
}
