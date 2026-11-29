//! Typed Inventory READ behaviour for the Prefix and IP address surfaces.
//!
//! These tests drive the real router and policy service over an isolated
//! PostgreSQL database, so the row predicate is compiled from stored
//! `rbac_policy` rows exactly as production resolves it. They are ignored by
//! default because they need the isolated database and Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::http::StatusCode;
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, login_and_get_cookie, request, request_with_auth,
};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const CONTENT_TYPE_INTERFACE: &str = "dcim.interface";

async fn insert_policy(
    state: &piping_backend::app::AppState,
    name: &str,
    user_id: Uuid,
    constraints: Option<Value>,
) -> TestResult {
    let pool = &state.db_pool;
    let subject = json!([format!("user:{user_id}")]);
    match constraints {
        Some(constraints) => {
            sqlx::query(
                "INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources, constraints) \
                 VALUES ($1, 'allow', '[\"READ\"]', '[\"INVENTORY\"]', $2, '[\"*\"]', $3)",
            )
            .bind(name)
            .bind(subject)
            .bind(constraints)
            .execute(pool)
            .await?;
        }
        None => {
            sqlx::query(
                "INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources) \
                 VALUES ($1, 'allow', '[\"READ\"]', '[\"INVENTORY\"]', $2, '[\"*\"]')",
            )
            .bind(name)
            .bind(subject)
            .execute(pool)
            .await?;
        }
    }
    state
        .services
        .access_control_admin
        .invalidate_policy_cache_for_user(user_id)
        .await?;
    Ok(())
}

/// Create a local user that shares the admin password hash and log in.
async fn create_user(
    pool: &sqlx::PgPool,
    app: &axum::Router,
    label: &str,
) -> Result<(Uuid, String), Box<dyn std::error::Error + Send + Sync>> {
    let id = Uuid::now_v7();
    let username = format!("{label}-{id}");
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) \
         VALUES ($1, $2, $3, 'active', 'local')",
    )
    .bind(id)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at) \
         SELECT $1, c.password_hash, now() FROM auth_user_credential c \
         JOIN identity_user u ON u.id = c.user_id WHERE u.username = $2",
    )
    .bind(id)
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    let cookie = login_and_get_cookie(app, &username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("fixture login failed")?;
    Ok((id, cookie))
}

async fn insert_tenant(pool: &sqlx::PgPool, id: Uuid, name: &str) -> TestResult {
    sqlx::query(
        "INSERT INTO tenancy_tenant (id, custom_field_data, name, slug, description, comments, tags) \
         VALUES ($1, '{}', $2, $2, '', '', '{}')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(())
}

async fn insert_prefix(
    pool: &sqlx::PgPool,
    id: Uuid,
    cidr: &str,
    status: &str,
    tenant_id: Option<Uuid>,
) -> TestResult {
    sqlx::query(
        "INSERT INTO ipam_prefix (id, custom_field_data, prefix, status, is_pool, description, \
         tenant_id, _children, _depth, mark_utilized, comments, tags) \
         VALUES ($1, '{}', $2::cidr, $3, false, '', $4, 0, 0, false, '', '{}')",
    )
    .bind(id)
    .bind(cidr)
    .bind(status)
    .bind(tenant_id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn insert_ip(
    pool: &sqlx::PgPool,
    id: Uuid,
    address: &str,
    status: &str,
    assigned_object: Option<(Uuid, Uuid)>,
) -> TestResult {
    let (assigned_type_id, assigned_object_id) = match assigned_object {
        Some((type_id, object_id)) => (Some(type_id), Some(object_id)),
        None => (None, None),
    };
    sqlx::query(
        "INSERT INTO ipam_ipaddress (id, custom_field_data, address, status, assigned_object_id, \
         assigned_object_type_id, dns_name, description, comments, tags) \
         VALUES ($1, '{}', $2::inet, $3, $4, $5, '', '', '', '{}')",
    )
    .bind(id)
    .bind(address)
    .bind(status)
    .bind(assigned_object_id)
    .bind(assigned_type_id)
    .execute(pool)
    .await?;
    Ok(())
}

fn prefix_constraints(tenant_id: Uuid) -> Value {
    json!({"attributes": {"object_type": "ipam.prefix", "tenant_id": tenant_id.to_string()}})
}

fn ip_constraints(status: &str) -> Value {
    json!({"attributes": {"object_type": "ipam.ipaddress", "status": status}})
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn typed_prefix_read_filters_rows_totals_and_hides_detail() -> TestResult {
    let harness = isolated_app::harness("pip367_ipam_prefix_read", 6).await?;
    let pool = &harness.state.db_pool;
    let visible_tenant = Uuid::now_v7();
    let hidden_tenant = Uuid::now_v7();
    insert_tenant(
        pool,
        visible_tenant,
        &format!("typed-prefix-visible-{visible_tenant}"),
    )
    .await?;
    insert_tenant(
        pool,
        hidden_tenant,
        &format!("typed-prefix-hidden-{hidden_tenant}"),
    )
    .await?;
    let visible = Uuid::now_v7();
    let hidden = Uuid::now_v7();
    insert_prefix(
        pool,
        visible,
        "10.60.0.0/24",
        "active",
        Some(visible_tenant),
    )
    .await?;
    insert_prefix(pool, hidden, "10.61.0.0/24", "active", Some(hidden_tenant)).await?;

    let (user_id, cookie) = create_user(pool, &harness.app, "typed-prefix-reader").await?;
    insert_policy(
        &harness.state,
        &format!("typed-prefix-read-{user_id}"),
        user_id,
        Some(prefix_constraints(visible_tenant)),
    )
    .await?;

    let path = format!("/api/v1/inventory/prefixes?ids={visible},{hidden}&limit=1&offset=0");
    let (status, body) = request(&harness.app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let page: Value = serde_json::from_slice(&body)?;
    assert_eq!(page["total"], json!(1));
    let items = page["items"].as_array().ok_or("items")?;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], json!(visible));
    // Occupancy is withheld from a scoped caller, even though the prefix is
    // visible.
    assert!(items[0]["utilized_addresses"].is_null(), "{items:?}");
    assert!(items[0]["usable_addresses"].is_null(), "{items:?}");
    assert!(items[0]["utilization_percent"].is_null(), "{items:?}");
    let (status, body) = request(
        &harness.app,
        "GET",
        &format!("{path}&sort=utilization"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&body)
    );

    for (id, expected) in [
        (visible, StatusCode::OK),
        (hidden, StatusCode::NOT_FOUND),
        (Uuid::now_v7(), StatusCode::NOT_FOUND),
    ] {
        let (status, body) = request(
            &harness.app,
            "GET",
            &format!("/api/v1/inventory/prefixes/{id}"),
            None,
            Some(&cookie),
        )
        .await?;
        assert_eq!(status, expected, "{}", String::from_utf8_lossy(&body));
    }

    // A caller with no Inventory read grant is refused, not handed an empty page.
    let (_no_grant_id, no_grant_cookie) =
        create_user(pool, &harness.app, "typed-prefix-none").await?;
    let (status, body) = request(
        &harness.app,
        "GET",
        &format!("/api/v1/inventory/prefixes?ids={visible}"),
        None,
        Some(&no_grant_cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let (status, body) = request(
        &harness.app,
        "GET",
        &format!("/api/v1/inventory/prefixes/{visible}"),
        None,
        Some(&no_grant_cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&body)
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn typed_prefix_tree_excludes_hidden_ancestors_and_withholds_occupancy() -> TestResult {
    let harness = isolated_app::harness("pip367_ipam_prefix_tree", 7).await?;
    let pool = &harness.state.db_pool;
    let visible_tenant = Uuid::now_v7();
    let hidden_tenant = Uuid::now_v7();
    insert_tenant(
        pool,
        visible_tenant,
        &format!("typed-tree-visible-{visible_tenant}"),
    )
    .await?;
    insert_tenant(
        pool,
        hidden_tenant,
        &format!("typed-tree-hidden-{hidden_tenant}"),
    )
    .await?;

    let root = Uuid::now_v7();
    let hidden_mid = Uuid::now_v7();
    let leaf = Uuid::now_v7();
    insert_prefix(
        pool,
        root,
        "10.62.0.0/16",
        "container",
        Some(visible_tenant),
    )
    .await?;
    insert_prefix(
        pool,
        hidden_mid,
        "10.62.10.0/24",
        "active",
        Some(hidden_tenant),
    )
    .await?;
    insert_prefix(pool, leaf, "10.62.10.0/25", "active", Some(visible_tenant)).await?;
    insert_ip(pool, Uuid::now_v7(), "10.62.10.5/32", "active", None).await?;

    let (user_id, cookie) = create_user(pool, &harness.app, "typed-tree-reader").await?;
    insert_policy(
        &harness.state,
        &format!("typed-tree-read-{user_id}"),
        user_id,
        Some(prefix_constraints(visible_tenant)),
    )
    .await?;

    let (status, body) = request(
        &harness.app,
        "GET",
        "/api/v1/inventory/prefixes/tree?family=4",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let page: Value = serde_json::from_slice(&body)?;
    assert_eq!(page["total"], json!(2));
    let nodes = page["nodes"].as_array().ok_or("nodes")?;
    assert!(
        nodes.iter().all(|node| node["id"] != json!(hidden_mid)),
        "hidden ancestor id leaked: {nodes:?}"
    );
    let root_node = nodes
        .iter()
        .find(|node| node["id"] == json!(root))
        .ok_or("root node")?;
    let leaf_node = nodes
        .iter()
        .find(|node| node["id"] == json!(leaf))
        .ok_or("leaf node")?;
    // The visible hierarchy skips the hidden ancestor instead of exposing it.
    assert_eq!(root_node["child_count"], json!(1));
    assert_eq!(leaf_node["parent_id"], json!(root));
    assert_eq!(leaf_node["depth"], json!(1));
    assert_eq!(leaf_node["child_count"], json!(0));
    assert_eq!(
        leaf_node["breadcrumbs"],
        json!(["10.62.0.0/16", "10.62.10.0/25"])
    );
    assert!(leaf_node["utilized_addresses"].is_null(), "{leaf_node:?}");
    assert!(leaf_node["usable_addresses"].is_null(), "{leaf_node:?}");
    assert!(leaf_node["utilization_percent"].is_null(), "{leaf_node:?}");

    // A hidden root is reported as missing before any tree query runs.
    let (status, body) = request(
        &harness.app,
        "GET",
        &format!("/api/v1/inventory/prefixes/tree?root_id={hidden_mid}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "{}",
        String::from_utf8_lossy(&body)
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn scoped_availability_is_forbidden_while_full_read_gets_physical_capacity() -> TestResult {
    let harness = isolated_app::harness("pip367_ipam_availability", 5).await?;
    let pool = &harness.state.db_pool;
    let visible_tenant = Uuid::now_v7();
    let hidden_tenant = Uuid::now_v7();
    insert_tenant(
        pool,
        visible_tenant,
        &format!("typed-avail-visible-{visible_tenant}"),
    )
    .await?;
    insert_tenant(
        pool,
        hidden_tenant,
        &format!("typed-avail-hidden-{hidden_tenant}"),
    )
    .await?;

    let parent = Uuid::now_v7();
    let occupied = Uuid::now_v7();
    insert_prefix(
        pool,
        parent,
        "10.63.0.0/24",
        "container",
        Some(visible_tenant),
    )
    .await?;
    insert_prefix(
        pool,
        occupied,
        "10.63.0.0/26",
        "active",
        Some(hidden_tenant),
    )
    .await?;
    insert_ip(pool, Uuid::now_v7(), "10.63.0.5/32", "active", None).await?;

    let (full_id, full_cookie) = create_user(pool, &harness.app, "typed-avail-full").await?;
    insert_policy(
        &harness.state,
        &format!("typed-avail-full-{full_id}"),
        full_id,
        None,
    )
    .await?;
    let (scoped_id, scoped_cookie) = create_user(pool, &harness.app, "typed-avail-scoped").await?;
    insert_policy(
        &harness.state,
        &format!("typed-avail-scoped-{scoped_id}"),
        scoped_id,
        Some(prefix_constraints(visible_tenant)),
    )
    .await?;

    // A scoped caller may see the prefix row but not physical capacity.
    let (status, body) = request(
        &harness.app,
        "GET",
        &format!(
            "/api/v1/inventory/prefixes/{parent}/next-available-prefix/preview?prefix_length=26"
        ),
        None,
        Some(&scoped_cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&body)
    );

    // The full caller sees physical occupancy and the planner skips the occupied
    // /26 instead of proposing it as free.
    let (status, body) = request(
        &harness.app,
        "GET",
        &format!("/api/v1/inventory/prefixes?ids={parent}"),
        None,
        Some(&full_cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let page: Value = serde_json::from_slice(&body)?;
    let item = page["items"]
        .as_array()
        .and_then(|items| items.first())
        .ok_or("item")?;
    assert_eq!(item["utilized_addresses"], json!(1));
    assert_eq!(item["usable_addresses"], json!(254));
    let percent = item["utilization_percent"]
        .as_f64()
        .ok_or("utilization_percent")?;
    assert!((percent - 0.39).abs() < 0.01, "{percent}");

    let (status, body) = request(
        &harness.app,
        "GET",
        &format!(
            "/api/v1/inventory/prefixes/{parent}/next-available-prefix/preview?prefix_length=26"
        ),
        None,
        Some(&full_cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let preview: Value = serde_json::from_slice(&body)?;
    assert_eq!(preview["status"], json!("available"));
    assert_eq!(preview["candidate_prefix"], json!("10.63.0.64/26"));
    assert_ne!(preview["candidate_prefix"], json!("10.63.0.0/26"));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn pinned_pat_scope_sees_only_the_pinned_prefix() -> TestResult {
    let harness = isolated_app::harness("pip367_ipam_pat", 4).await?;
    let pool = &harness.state.db_pool;
    let visible = Uuid::now_v7();
    let hidden = Uuid::now_v7();
    insert_prefix(pool, visible, "10.64.0.0/24", "active", None).await?;
    insert_prefix(pool, hidden, "10.65.0.0/24", "active", None).await?;

    let (user_id, cookie) = create_user(pool, &harness.app, "typed-pat-holder").await?;
    insert_policy(
        &harness.state,
        &format!("typed-pat-allow-{user_id}"),
        user_id,
        None,
    )
    .await?;
    let (status, body) = request(
        &harness.app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(
            &json!({
                "name": format!("pinned-{user_id}"),
                "scopes": [{
                    "action": "read",
                    "resource_type": "inventory",
                    "resource_pattern": format!("inventory:{visible}"),
                }],
            })
            .to_string(),
        ),
        Some(&cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let token: Value = serde_json::from_slice(&body)?;
    let token = token["token_value"]
        .as_str()
        .ok_or("token_value")?
        .to_owned();

    let path = format!("/api/v1/inventory/prefixes?ids={visible},{hidden}");
    let (status, body) =
        request_with_auth(&harness.app, "GET", &path, None, None, Some(&token)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let page: Value = serde_json::from_slice(&body)?;
    assert_eq!(page["total"], json!(1));
    assert_eq!(page["items"][0]["id"], json!(visible));

    let (status, body) = request_with_auth(
        &harness.app,
        "GET",
        &format!("/api/v1/inventory/prefixes/{hidden}"),
        None,
        None,
        Some(&token),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let (status, body) = request_with_auth(
        &harness.app,
        "GET",
        &format!("/api/v1/inventory/prefixes/{visible}"),
        None,
        None,
        Some(&token),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn visible_ip_keeps_assigned_object_identity_but_withholds_denied_label() -> TestResult {
    let harness = isolated_app::harness("pip367_ipam_ip_read", 3).await?;
    let pool = &harness.state.db_pool;
    let interface_id = Uuid::now_v7();
    let visible_ip = Uuid::now_v7();
    let hidden_ip = Uuid::now_v7();

    let interface_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'interface'",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO dcim_interface (id, custom_field_data, name, label, description, \
         mark_connected, enabled, _name, type, mgmt_only, tags) \
         VALUES ($1, '{}', $2, '', '', false, true, $2, 'virtual', false, '{}')",
    )
    .bind(interface_id)
    .bind(format!("eth-{interface_id}"))
    .execute(pool)
    .await?;
    insert_ip(
        pool,
        visible_ip,
        "10.66.0.5/32",
        "active",
        Some((interface_type_id, interface_id)),
    )
    .await?;
    insert_ip(pool, hidden_ip, "10.66.0.6/32", "planned", None).await?;

    let (user_id, cookie) = create_user(pool, &harness.app, "typed-ip-reader").await?;
    insert_policy(
        &harness.state,
        &format!("typed-ip-read-{user_id}"),
        user_id,
        Some(ip_constraints("active")),
    )
    .await?;

    let path = format!("/api/v1/inventory/ip-addresses?ids={visible_ip},{hidden_ip}&limit=1");
    let (status, body) = request(&harness.app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let page: Value = serde_json::from_slice(&body)?;
    assert_eq!(page["total"], json!(1));
    let items = page["items"].as_array().ok_or("items")?;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], json!(visible_ip));
    assert_eq!(
        items[0]["assigned_object"]["object_type"],
        json!(CONTENT_TYPE_INTERFACE)
    );
    assert_eq!(
        items[0]["assigned_object"]["object_id"],
        json!(interface_id)
    );
    assert!(
        items[0]["assigned_object"]["label"].is_null(),
        "denied host label leaked: {:?}",
        items[0]["assigned_object"]
    );

    // The count fallback on an empty page counts only visible rows.
    let path =
        format!("/api/v1/inventory/ip-addresses?ids={visible_ip},{hidden_ip}&limit=1&offset=5");
    let (status, body) = request(&harness.app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let page: Value = serde_json::from_slice(&body)?;
    assert_eq!(page["total"], json!(1));
    assert!(page["items"].as_array().ok_or("items")?.is_empty());

    let (status, body) = request(
        &harness.app,
        "GET",
        &format!("/api/v1/inventory/ip-addresses/{hidden_ip}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "{}",
        String::from_utf8_lossy(&body)
    );

    let (status, body) = request(
        &harness.app,
        "GET",
        &format!("/api/v1/inventory/ip-addresses/{visible_ip}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let detail: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        detail["assigned_object"]["object_type"],
        json!(CONTENT_TYPE_INTERFACE)
    );
    assert_eq!(detail["assigned_object"]["object_id"], json!(interface_id));
    assert!(
        detail["assigned_object"]["label"].is_null(),
        "denied host label leaked: {:?}",
        detail["assigned_object"]
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
