//! Typed Inventory READ behaviour for the Tag and component-template
//! collections.
//!
//! These tests drive the real router and policy service over isolated
//! PostgreSQL databases, so the row predicate is compiled from stored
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
type TestOut<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const TAG_CONTENT_TYPE: &str = "extras.tag";
const CONSOLE_PORT_TEMPLATE_CONTENT_TYPE: &str = "dcim.consoleporttemplate";

async fn insert_policy(
    state: &piping_backend::app::AppState,
    name: &str,
    effect: &str,
    user_id: Uuid,
    constraints: Option<Value>,
) -> TestResult {
    let subject = json!([format!("user:{user_id}")]);
    match constraints {
        Some(constraints) => {
            sqlx::query(
                "INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources, constraints) \
                 VALUES ($1, $2, '[\"READ\"]', '[\"INVENTORY\"]', $3, '[\"*\"]', $4)",
            )
            .bind(name)
            .bind(effect)
            .bind(subject)
            .bind(constraints)
            .execute(&state.db_pool)
            .await?;
        }
        None => {
            sqlx::query(
                "INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources) \
                 VALUES ($1, $2, '[\"READ\"]', '[\"INVENTORY\"]', $3, '[\"*\"]')",
            )
            .bind(name)
            .bind(effect)
            .bind(subject)
            .execute(&state.db_pool)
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

/// Create a personal access token pinned to one inventory resource and return
/// its bearer value.
async fn create_pinned_token(
    app: &axum::Router,
    cookie: &str,
    label: &str,
    resource_id: Uuid,
) -> TestOut<String> {
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(
            &json!({
                "name": label,
                "scopes": [{
                    "action": "read",
                    "resource_type": "inventory",
                    "resource_pattern": format!("inventory:{resource_id}"),
                }],
            })
            .to_string(),
        ),
        Some(cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let value: Value = serde_json::from_slice(&body)?;
    Ok(value["token_value"]
        .as_str()
        .ok_or("token_value missing")?
        .to_owned())
}

async fn insert_tag(
    pool: &sqlx::PgPool,
    id: Uuid,
    name: &str,
    object_types: &[&str],
) -> TestResult {
    sqlx::query(
        "INSERT INTO inventory_tag (id, name, slug, color, description, weight) \
         VALUES ($1, $2, $2, '9e9e9e', '', 0)",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    for token in object_types {
        let (app_label, model) = token
            .split_once('.')
            .ok_or("malformed content type token")?;
        sqlx::query(
            "INSERT INTO inventory_tag_object_type (tag_id, content_type_id) \
             SELECT $1, id FROM inventory_content_type WHERE app_label = $2 AND model = $3",
        )
        .bind(id)
        .bind(app_label)
        .bind(model)
        .execute(pool)
        .await?;
    }
    Ok(())
}

async fn get_json(
    app: &axum::Router,
    path: &str,
    cookie: Option<&str>,
    token: Option<&str>,
) -> TestOut<(StatusCode, Value)> {
    let (status, body) = request_with_auth(app, "GET", path, None, cookie, token).await?;
    let value: Value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).map_err(|error| {
            format!(
                "invalid JSON body {error}: {}",
                String::from_utf8_lossy(&body)
            )
        })?
    };
    Ok((status, value))
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn typed_tag_read_filters_counts_and_hides_detail() -> TestResult {
    let harness = isolated_app::harness("pip367_typed_tags", 9).await?;
    let pool = &harness.state.db_pool;
    let tag_pair = Uuid::now_v7();
    let tag_pair_second = Uuid::now_v7();
    let tag_subset = Uuid::now_v7();
    let tag_tenant_only = Uuid::now_v7();
    insert_tag(
        pool,
        tag_pair,
        "aa-pair",
        &["dcim.device", "tenancy.tenant"],
    )
    .await?;
    insert_tag(
        pool,
        tag_pair_second,
        "bb-pair",
        &["dcim.device", "tenancy.tenant"],
    )
    .await?;
    insert_tag(pool, tag_subset, "cc-subset", &["dcim.device"]).await?;
    insert_tag(pool, tag_tenant_only, "dd-tenant", &["tenancy.tenant"]).await?;

    let (exact_user, exact_cookie) = create_user(pool, &harness.app, "typed-tag-exact").await?;
    insert_policy(
        &harness.state,
        &format!("typed-tag-exact-{exact_user}"),
        "allow",
        exact_user,
        Some(json!({
            "attributes": {
                "object_type": TAG_CONTENT_TYPE,
                "object_types": ["dcim.device", "tenancy.tenant"],
            }
        })),
    )
    .await?;

    // The projection orders `object_types`, so only the exact array matches.
    // A reversed constraint value is the same set in a different order and must
    // not match: the comparison is not set membership.
    let (reversed_user, reversed_cookie) =
        create_user(pool, &harness.app, "typed-tag-reversed").await?;
    insert_policy(
        &harness.state,
        &format!("typed-tag-reversed-{reversed_user}"),
        "allow",
        reversed_user,
        Some(json!({
            "attributes": {
                "object_type": TAG_CONTENT_TYPE,
                "object_types": ["tenancy.tenant", "dcim.device"],
            }
        })),
    )
    .await?;

    let (deny_user, deny_cookie) = create_user(pool, &harness.app, "typed-tag-deny").await?;
    insert_policy(
        &harness.state,
        &format!("typed-tag-deny-allow-{deny_user}"),
        "allow",
        deny_user,
        None,
    )
    .await?;
    insert_policy(
        &harness.state,
        &format!("typed-tag-deny-deny-{deny_user}"),
        "deny",
        deny_user,
        Some(json!({
            "attributes": {
                "object_type": TAG_CONTENT_TYPE,
                "object_types": ["tenancy.tenant"],
            }
        })),
    )
    .await?;

    let (_nogrant_user, nogrant_cookie) = create_user(pool, &harness.app, "typed-tag-none").await?;

    // The count runs before the page: two rows are visible, the second one is
    // only reachable through the offset and the total stays the same.
    let path = "/api/v1/inventory/tags?limit=1";
    let (status, page) = get_json(&harness.app, path, Some(&exact_cookie), None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], json!(2), "allow list total: {page}");
    assert_eq!(page["items"].as_array().ok_or("items")?.len(), 1);
    assert_eq!(page["items"][0]["id"], json!(tag_pair));
    assert_eq!(
        page["items"][0]["object_types"],
        json!(["dcim.device", "tenancy.tenant"]),
        "scope array is returned exactly in persisted order"
    );

    let path = "/api/v1/inventory/tags?limit=1&offset=1";
    let (status, page) = get_json(&harness.app, path, Some(&exact_cookie), None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page["total"],
        json!(2),
        "second page keeps the total: {page}"
    );
    assert_eq!(page["items"].as_array().ok_or("items")?.len(), 1);
    assert_eq!(page["items"][0]["id"], json!(tag_pair_second));

    let path = "/api/v1/inventory/tags?limit=2&offset=9";
    let (status, page) = get_json(&harness.app, path, Some(&exact_cookie), None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page["total"],
        json!(2),
        "empty page keeps the total: {page}"
    );
    assert_eq!(page["items"].as_array().ok_or("items")?.len(), 0);

    let path = "/api/v1/inventory/tags";
    let (status, page) = get_json(&harness.app, path, Some(&reversed_cookie), None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page["total"],
        json!(0),
        "reversed scope array matches no tag: {page}"
    );

    let path = format!(
        "/api/v1/inventory/tags?ids={tag_pair},{tag_pair_second},{tag_subset},{tag_tenant_only}"
    );
    let (status, page) = get_json(&harness.app, &path, Some(&deny_cookie), None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page["total"],
        json!(3),
        "the deny leg removes only the tenant-only tag: {page}"
    );
    let ids: Vec<&str> = page["items"]
        .as_array()
        .ok_or("items")?
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert!(!ids.contains(&tag_tenant_only.to_string().as_str()));
    assert!(ids.contains(&tag_subset.to_string().as_str()));

    for (tag_id, expected) in [
        (tag_pair, StatusCode::OK),
        (tag_subset, StatusCode::NOT_FOUND),
        (tag_tenant_only, StatusCode::NOT_FOUND),
        (Uuid::now_v7(), StatusCode::NOT_FOUND),
    ] {
        let path = format!("/api/v1/inventory/tags/{tag_id}");
        let (status, body) = get_json(&harness.app, &path, Some(&exact_cookie), None).await?;
        assert_eq!(status, expected, "detail for {tag_id}: {body}");
    }

    let path = "/api/v1/inventory/tags";
    let (status, body) = get_json(&harness.app, path, Some(&nogrant_cookie), None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let path = format!("/api/v1/inventory/tags/{tag_pair}");
    let (status, body) = get_json(&harness.app, &path, Some(&nogrant_cookie), None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let path = format!("/api/v1/inventory/tags/{tag_pair}");
    let (status, body) = get_json(&harness.app, &path, Some(&reversed_cookie), None).await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "reversed scope hides the detail: {body}"
    );

    // A personal token's pinned ceiling narrows the same predicate.
    let (pat_user, pat_cookie) = create_user(pool, &harness.app, "typed-tag-pat").await?;
    insert_policy(
        &harness.state,
        &format!("typed-tag-pat-{pat_user}"),
        "allow",
        pat_user,
        None,
    )
    .await?;
    let token = create_pinned_token(
        &harness.app,
        &pat_cookie,
        &format!("typed-tag-pinned-{pat_user}"),
        tag_pair_second,
    )
    .await?;
    let path = "/api/v1/inventory/tags";
    let (status, page) = get_json(&harness.app, path, None, Some(&token)).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], json!(1), "pinned token total: {page}");
    assert_eq!(page["items"][0]["id"], json!(tag_pair_second));
    for (tag_id, expected) in [
        (tag_pair, StatusCode::NOT_FOUND),
        (tag_pair_second, StatusCode::OK),
    ] {
        let path = format!("/api/v1/inventory/tags/{tag_id}");
        let (status, body) = get_json(&harness.app, &path, None, Some(&token)).await?;
        assert_eq!(status, expected, "pinned detail for {tag_id}: {body}");
    }

    isolated_app::shutdown(harness).await?;
    Ok(())
}

async fn seed_manufacturer(pool: &sqlx::PgPool, name: &str) -> TestOut<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_manufacturer (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}', $2, $2, '', '')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_device_type(pool: &sqlx::PgPool, manufacturer: Uuid, model: &str) -> TestOut<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_devicetype (id,custom_field_data,model,slug,part_number,u_height,is_full_depth,subdevice_role,front_image,rear_image,comments,manufacturer_id,description,console_port_template_count,console_server_port_template_count,power_port_template_count,power_outlet_template_count,interface_template_count,front_port_template_count,rear_port_template_count,device_bay_template_count,module_bay_template_count,inventory_item_template_count,exclude_from_utilization,device_count) \
         VALUES ($1,'{}',$2,$2,'',1.0,false,NULL,'','','',$3,'',0,0,0,0,0,0,0,0,0,0,false,0)",
    )
    .bind(id)
    .bind(model)
    .bind(manufacturer)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn insert_console_port_template(
    pool: &sqlx::PgPool,
    id: Uuid,
    name: &str,
    device_type_id: Option<Uuid>,
) -> TestResult {
    sqlx::query(
        "INSERT INTO dcim_consoleporttemplate (id, name, label, description, type, device_type_id, module_type_id) \
         VALUES ($1, $2, '', '', NULL, $3, NULL)",
    )
    .bind(id)
    .bind(name)
    .bind(device_type_id)
    .execute(pool)
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn typed_component_template_read_filters_counts_and_hides_detail() -> TestResult {
    let harness = isolated_app::harness("pip367_typed_templates", 10).await?;
    let pool = &harness.state.db_pool;
    let manufacturer = seed_manufacturer(pool, "typed-template-mfr").await?;
    let device_type_a = seed_device_type(pool, manufacturer, "typed-template-dt-a").await?;
    let device_type_b = seed_device_type(pool, manufacturer, "typed-template-dt-b").await?;

    let template_a = Uuid::now_v7();
    let template_b = Uuid::now_v7();
    let template_denied = Uuid::now_v7();
    let template_no_device_type = Uuid::now_v7();
    insert_console_port_template(pool, template_a, "aa-console", Some(device_type_a)).await?;
    insert_console_port_template(pool, template_b, "bb-console", Some(device_type_a)).await?;
    insert_console_port_template(pool, template_denied, "cc-console", Some(device_type_b)).await?;
    insert_console_port_template(pool, template_no_device_type, "dd-console", None).await?;

    let (deny_user, deny_cookie) = create_user(pool, &harness.app, "typed-template-deny").await?;
    insert_policy(
        &harness.state,
        &format!("typed-template-deny-allow-{deny_user}"),
        "allow",
        deny_user,
        None,
    )
    .await?;
    insert_policy(
        &harness.state,
        &format!("typed-template-deny-deny-{deny_user}"),
        "deny",
        deny_user,
        Some(json!({
            "attributes": {
                "object_type": CONSOLE_PORT_TEMPLATE_CONTENT_TYPE,
                "device_type_id": device_type_b.to_string(),
            }
        })),
    )
    .await?;

    let (exact_user, exact_cookie) =
        create_user(pool, &harness.app, "typed-template-exact").await?;
    insert_policy(
        &harness.state,
        &format!("typed-template-exact-{exact_user}"),
        "allow",
        exact_user,
        Some(json!({
            "attributes": {
                "object_type": CONSOLE_PORT_TEMPLATE_CONTENT_TYPE,
                "device_type_id": device_type_a.to_string(),
            }
        })),
    )
    .await?;

    let (_nogrant_user, nogrant_cookie) =
        create_user(pool, &harness.app, "typed-template-none").await?;

    // Rows with no device type have JSON null for the key, which is distinct
    // from the UUID the deny names: they stay visible.
    let path = "/api/v1/inventory/console-port-templates?limit=1";
    let (status, page) = get_json(&harness.app, path, Some(&deny_cookie), None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], json!(3), "deny list total: {page}");
    assert_eq!(page["items"].as_array().ok_or("items")?.len(), 1);
    assert_eq!(page["items"][0]["id"], json!(template_a));

    let path = "/api/v1/inventory/console-port-templates?limit=1&offset=2";
    let (status, page) = get_json(&harness.app, path, Some(&deny_cookie), None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], json!(3), "offset page keeps total: {page}");
    assert_eq!(page["items"][0]["id"], json!(template_no_device_type));

    let path = "/api/v1/inventory/console-port-templates?limit=2&offset=9";
    let (status, page) = get_json(&harness.app, path, Some(&deny_cookie), None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], json!(3), "empty page keeps total: {page}");
    assert_eq!(page["items"].as_array().ok_or("items")?.len(), 0);

    let path = "/api/v1/inventory/console-port-templates";
    let (status, page) = get_json(&harness.app, path, Some(&exact_cookie), None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page["total"],
        json!(2),
        "the scalar device type equality selects two rows: {page}"
    );
    let ids: Vec<&str> = page["items"]
        .as_array()
        .ok_or("items")?
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert!(ids.contains(&template_a.to_string().as_str()));
    assert!(ids.contains(&template_b.to_string().as_str()));

    for (template_id, expected) in [
        (template_a, StatusCode::OK),
        (template_denied, StatusCode::NOT_FOUND),
        (template_no_device_type, StatusCode::NOT_FOUND),
        (Uuid::now_v7(), StatusCode::NOT_FOUND),
    ] {
        let path = format!("/api/v1/inventory/console-port-templates/{template_id}");
        let (status, body) = get_json(&harness.app, &path, Some(&exact_cookie), None).await?;
        assert_eq!(status, expected, "detail for {template_id}: {body}");
    }
    let path = format!("/api/v1/inventory/console-port-templates/{template_a}");
    let (status, body) = get_json(&harness.app, &path, Some(&deny_cookie), None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["device_type_id"], json!(device_type_a));

    let path = "/api/v1/inventory/console-port-templates";
    let (status, body) = get_json(&harness.app, path, Some(&nogrant_cookie), None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let path = format!("/api/v1/inventory/console-port-templates/{template_a}");
    let (status, body) = get_json(&harness.app, &path, Some(&nogrant_cookie), None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (pat_user, pat_cookie) = create_user(pool, &harness.app, "typed-template-pat").await?;
    insert_policy(
        &harness.state,
        &format!("typed-template-pat-{pat_user}"),
        "allow",
        pat_user,
        None,
    )
    .await?;
    let token = create_pinned_token(
        &harness.app,
        &pat_cookie,
        &format!("typed-template-pinned-{pat_user}"),
        template_b,
    )
    .await?;
    let path = "/api/v1/inventory/console-port-templates";
    let (status, page) = get_json(&harness.app, path, None, Some(&token)).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], json!(1), "pinned token total: {page}");
    assert_eq!(page["items"][0]["id"], json!(template_b));
    for (template_id, expected) in [
        (template_a, StatusCode::NOT_FOUND),
        (template_b, StatusCode::OK),
    ] {
        let path = format!("/api/v1/inventory/console-port-templates/{template_id}");
        let (status, body) = get_json(&harness.app, &path, None, Some(&token)).await?;
        assert_eq!(status, expected, "pinned detail for {template_id}: {body}");
    }

    isolated_app::shutdown(harness).await?;
    Ok(())
}
