//! PIP-368 native IP-address mutation authorization.
//!
//! Each case is `#[ignore]`, needs an owned PostgreSQL and Redis fixture, and
//! assumes the documented backend suite command (`--test-threads=1`).
//!
//! Resource-id scoped policies are authored through the public admin API.
//! Conditional typed IP policies are direct SQL seeds because `ipam.ipaddress`
//! mutation scoping is still `ReadOnly`; those seeds are labelled and the policy
//! cache generation is bumped afterwards.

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
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Session {
    user: Uuid,
    role: Uuid,
    cookie: String,
}

async fn seed_session(harness: &isolated_app::Harness) -> TestResult<Session> {
    let pool = &harness.state.db_pool;
    let user = Uuid::now_v7();
    let username = format!("pip368-ips-{}", unique_suffix());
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
        .bind(format!("pip368-ips-{role}"))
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
    Ok(Session { user, role, cookie })
}

async fn add_policy(
    harness: &isolated_app::Harness,
    role: Uuid,
    effect: &str,
    actions: Value,
    resources: Value,
) -> TestResult {
    let (status, body) = json_request(
        harness,
        "POST",
        "/api/v1/admin/access-control/policies",
        json!({
            "name": format!("pip368-ips-{}", unique_suffix()),
            "description": null,
            "effect": effect,
            "actions": actions,
            "resource_types": ["INVENTORY"],
            "resources": resources,
            "constraints": null,
            "subjects": [format!("role:{role}")],
            "enabled": true,
        }),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

/// Direct SQL typed seed (not authorable while the type is `ReadOnly`).
async fn add_typed_policy(
    pool: &PgPool,
    role: Uuid,
    effect: &str,
    actions: Value,
    constraints: Value,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, true)",
    )
    .bind(Uuid::now_v7())
    .bind(format!("pip368-ips-typed-{}", unique_suffix()))
    .bind(effect)
    .bind(actions)
    .bind(json!(["INVENTORY"]))
    .bind(constraints)
    .bind(json!([format!("role:{role}")]))
    .bind(json!(["inventory:*"]))
    .execute(pool)
    .await?;
    Ok(())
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

fn test_address(prefix: &str) -> String {
    let value = Uuid::now_v7().as_u128();
    format!("{prefix}.{}.{}", (value >> 8) % 250 + 2, value % 250 + 2)
}

async fn seed_interface(harness: &isolated_app::Harness, name: &str) -> TestResult<(Uuid, Uuid)> {
    let (device_id, _) = common::seed_device(&harness.state.db_pool, "ip-target").await?;
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_interface (id, custom_field_data, name, label, description, \
         mark_connected, enabled, _name, type, mgmt_only, device_id) \
         VALUES ($1, '{}', $2, $2, '', false, true, $2, 'virtual', false, $3)",
    )
    .bind(id)
    .bind(name)
    .bind(device_id)
    .execute(&harness.state.db_pool)
    .await?;
    let type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label='dcim' AND model='interface'",
    )
    .fetch_one(&harness.state.db_pool)
    .await?;
    Ok((id, type_id))
}

async fn seed_tenant(harness: &isolated_app::Harness, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_tenant (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}', $2, $2, '', '')",
    )
    .bind(id)
    .bind(name)
    .execute(&harness.state.db_pool)
    .await?;
    Ok(id)
}

async fn seed_ip(
    harness: &isolated_app::Harness,
    status: &str,
    target: Option<(Uuid, Uuid)>,
    tenant_id: Option<Uuid>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let address = test_address("10.240");
    sqlx::query(
        "INSERT INTO ipam_ipaddress (id, custom_field_data, address, status, dns_name, \
         description, assigned_object_id, assigned_object_type_id, tenant_id, vrf_id, comments) \
         VALUES ($1, '{}', $2::inet, $3, '', '', $4, $5, $6, NULL, '')",
    )
    .bind(id)
    .bind(format!("{address}/32"))
    .bind(status)
    .bind(target.map(|(object, _)| object))
    .bind(target.map(|(_, type_id)| type_id))
    .bind(tenant_id)
    .execute(&harness.state.db_pool)
    .await?;
    Ok(id)
}

async fn ip_description(harness: &isolated_app::Harness, id: Uuid) -> TestResult<String> {
    Ok(
        sqlx::query_scalar("SELECT description FROM ipam_ipaddress WHERE id=$1")
            .bind(id)
            .fetch_one(&harness.state.db_pool)
            .await?,
    )
}

async fn ip_assignment(
    harness: &isolated_app::Harness,
    id: Uuid,
) -> TestResult<(Option<Uuid>, Option<Uuid>)> {
    Ok(sqlx::query_as(
        "SELECT assigned_object_type_id, assigned_object_id FROM ipam_ipaddress WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&harness.state.db_pool)
    .await?)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ip_crud_records_native_provenance_and_preserves_scoped_denials() -> TestResult {
    async fn correlated_request(
        harness: &isolated_app::Harness,
        method: &str,
        uri: &str,
        body: Value,
        cookie: &str,
        correlation: &str,
    ) -> TestResult<(StatusCode, Value)> {
        let response = harness
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("cookie", cookie)
                    .header("content-type", "application/json")
                    .header("x-request-id", correlation)
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)?
        };
        Ok((status, value))
    }

    let harness = isolated_app::harness("pip752_ip_provenance", 8).await?;
    let pool = &harness.state.db_pool;
    let admin: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username=$1")
        .bind(TEST_ADMIN_USERNAME)
        .fetch_one(pool)
        .await?;
    let session = seed_session(&harness).await?;
    let suffix = unique_suffix();
    let create_correlation = format!("pip752-create-{suffix}");
    let update_correlation = format!("pip752-update-{suffix}");
    let delete_correlation = format!("pip752-delete-{suffix}");
    let (status, body) = correlated_request(
        &harness,
        "POST",
        "/api/v1/inventory/ip-addresses",
        json!({"address": format!("{}/32", test_address("10.242"))}),
        &harness.cookie,
        &create_correlation,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let allowed = Uuid::parse_str(body["id"].as_str().ok_or("created IP id")?)?;
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/ip-addresses",
        json!({"address": format!("{}/32", test_address("10.243"))}),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let denied = Uuid::parse_str(body["id"].as_str().ok_or("control IP id")?)?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["READ", "UPDATE", "DELETE"]),
        json!([format!("inventory:{allowed}")]),
    )
    .await?;

    for method in ["PUT", "DELETE"] {
        let (status, body) = json_request(
            &harness,
            method,
            &format!("/api/v1/inventory/ip-addresses/{denied}"),
            json!({"description": "must not persist"}),
            Some(&session.cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(ip_description(&harness, denied).await?, "");
    }
    let denied_address = format!("{}/32", test_address("10.244"));
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/ip-addresses",
        json!({"address": denied_address}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let denied_creates: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_ipaddress WHERE address=$1::inet")
            .bind(&denied_address)
            .fetch_one(pool)
            .await?;
    assert_eq!(denied_creates, 0);

    let uri = format!("/api/v1/inventory/ip-addresses/{allowed}");
    let (status, body) = correlated_request(
        &harness,
        "PUT",
        &uri,
        json!({"description": "permitted update"}),
        &session.cookie,
        &update_correlation,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(ip_description(&harness, allowed).await?, "permitted update");
    let (status, bytes) = request(&harness.app, "GET", &uri, None, Some(&session.cookie)).await?;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["description"], "permitted update");
    let (status, body) = correlated_request(
        &harness,
        "DELETE",
        &uri,
        Value::Null,
        &session.cookie,
        &delete_correlation,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_ipaddress WHERE id=$1")
        .bind(allowed)
        .fetch_one(pool)
        .await?;
    assert_eq!(remaining, 0);

    let captures: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('operation', operation, 'origin', origin, \
         'actor', actor_id, 'correlation', correlation_id, \
         'before', first_preimage->>'description', 'after', final_state->>'description') \
         FROM sync_captured_change WHERE source_entity='ipam.ip-addresses' AND local_id=$1 \
         ORDER BY transaction_id",
    )
    .bind(allowed)
    .fetch_all(pool)
    .await?;
    assert_eq!(
        captures,
        vec![
            json!({"operation": "insert", "origin": "native", "actor": admin,
                "correlation": create_correlation, "before": null, "after": ""}),
            json!({"operation": "update", "origin": "native", "actor": session.user,
                "correlation": update_correlation, "before": "", "after": "permitted update"}),
            json!({"operation": "delete", "origin": "native", "actor": session.user,
                "correlation": delete_correlation, "before": "permitted update", "after": null}),
        ]
    );
    let denied_captures: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_captured_change WHERE source_entity='ipam.ip-addresses' \
         AND local_id=$1",
    )
    .bind(denied)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        denied_captures, 1,
        "denied writes must not produce captures"
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ip_update_and_delete_authorize_the_persisted_object() -> TestResult {
    let harness = isolated_app::harness("pip368_ip_write", 8).await?;
    let allowed = seed_ip(&harness, "active", None, None).await?;
    let denied = seed_ip(&harness, "active", None, None).await?;
    let session = seed_session(&harness).await?;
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
        &format!("/api/v1/inventory/ip-addresses/{denied}"),
        json!({"description": "denied"}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(ip_description(&harness, denied).await?, "");

    let (status, body) = json_request(
        &harness,
        "DELETE",
        &format!("/api/v1/inventory/ip-addresses/{denied}"),
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/ip-addresses/{allowed}"),
        json!({"description": "allowed"}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(ip_description(&harness, allowed).await?, "allowed");

    let (status, body) = json_request(
        &harness,
        "DELETE",
        &format!("/api/v1/inventory/ip-addresses/{allowed}"),
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let missing = Uuid::now_v7();
    let (status, body) = json_request(
        &harness,
        "DELETE",
        &format!("/api/v1/inventory/ip-addresses/{missing}"),
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ip_update_checks_preimage_postimage_and_current_target() -> TestResult {
    let harness = isolated_app::harness("pip368_ip_write", 8).await?;
    let (interface, type_id) = seed_interface(&harness, "eth0").await?;
    let ip = seed_ip(&harness, "active", Some((interface, type_id)), None).await?;
    let locked = seed_ip(&harness, "locked", None, None).await?;
    let session = seed_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
    )
    .await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{interface}")]),
    )
    .await?;
    for status in ["planned", "locked"] {
        add_typed_policy(
            &harness.state.db_pool,
            session.role,
            "deny",
            json!(["UPDATE"]),
            json!({"attributes": {"object_type": "ipam.ipaddress", "status": status}}),
        )
        .await?;
    }
    bump_policy_cache().await?;

    // Current persisted assignment is authorized even for a metadata-only edit.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/ip-addresses/{ip}"),
        json!({"description": "metadata"}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Effective postimage cannot move into a denied status.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/ip-addresses/{ip}"),
        json!({"status": "planned"}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let status_value: String = sqlx::query_scalar("SELECT status FROM ipam_ipaddress WHERE id=$1")
        .bind(ip)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(status_value, "active");

    // Locked preimage cannot be moved out of a denied status.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/ip-addresses/{locked}"),
        json!({"status": "active"}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ip_metadata_update_requires_current_target_and_hidden_move_is_refused() -> TestResult {
    let harness = isolated_app::harness("pip368_ip_write", 8).await?;
    let (first, type_id) = seed_interface(&harness, "eth0").await?;
    let (hidden, _) = seed_interface(&harness, "eth1").await?;
    let ip = seed_ip(&harness, "active", Some((first, type_id)), None).await?;

    let no_target = seed_session(&harness).await?;
    add_policy(
        &harness,
        no_target.role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{ip}")]),
    )
    .await?;
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/ip-addresses/{ip}"),
        json!({"description": "no current target authority"}),
        Some(&no_target.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(ip_description(&harness, ip).await?, "");

    let mover = seed_session(&harness).await?;
    add_policy(
        &harness,
        mover.role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{ip}")]),
    )
    .await?;
    add_policy(
        &harness,
        mover.role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{first}")]),
    )
    .await?;
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/ip-addresses/{ip}"),
        json!({"assigned_object": {"object_type": "dcim.interface", "object_id": hidden}}),
        Some(&mover.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        ip_assignment(&harness, ip).await?,
        (Some(type_id), Some(first))
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ip_tenant_move_requires_read_and_null_clears() -> TestResult {
    let harness = isolated_app::harness("pip368_ip_write", 8).await?;
    let (interface, type_id) = seed_interface(&harness, "eth0").await?;
    let first = seed_tenant(&harness, &format!("tenant-a-{}", unique_suffix())).await?;
    let second = seed_tenant(&harness, &format!("tenant-b-{}", unique_suffix())).await?;
    let ip = seed_ip(&harness, "active", Some((interface, type_id)), Some(first)).await?;
    let session = seed_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{ip}")]),
    )
    .await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{interface}")]),
    )
    .await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["READ"]),
        json!([format!("inventory:{second}")]),
    )
    .await?;

    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/ip-addresses/{ip}"),
        json!({"tenant_id": second}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Moving back is refused because the old tenant has no current READ.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/ip-addresses/{ip}"),
        json!({"tenant_id": first}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let tenant: Option<Uuid> =
        sqlx::query_scalar("SELECT tenant_id FROM ipam_ipaddress WHERE id=$1")
            .bind(ip)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(tenant, Some(second));

    // Explicit null clears the tenant and uses the nullable postimage attrs.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/ip-addresses/{ip}"),
        json!({"tenant_id": null}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let tenant: Option<Uuid> =
        sqlx::query_scalar("SELECT tenant_id FROM ipam_ipaddress WHERE id=$1")
            .bind(ip)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert!(tenant.is_none());

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ip_create_requires_create_and_target_update() -> TestResult {
    let harness = isolated_app::harness("pip368_ip_write", 8).await?;
    let (interface, _) = seed_interface(&harness, "eth0").await?;
    let session = seed_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
    )
    .await?;
    let address = test_address("10.241");
    let body = json!({
        "address": format!("{address}/32"),
        "assigned_object": {"object_type": "dcim.interface", "object_id": interface},
    });
    let (status, response) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/ip-addresses",
        body.clone(),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{response}");
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM ipam_ipaddress WHERE address=$1::inet")
            .bind(format!("{address}/32"))
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(count, 0);

    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{interface}")]),
    )
    .await?;
    let (status, response) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/ip-addresses",
        body,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{response}");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ip_response_withholds_a_hidden_target_label() -> TestResult {
    let harness = isolated_app::harness("pip368_ip_write", 8).await?;
    let (interface, type_id) = seed_interface(&harness, "eth0").await?;
    let ip = seed_ip(&harness, "active", Some((interface, type_id)), None).await?;
    let session = seed_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{ip}")]),
    )
    .await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{interface}")]),
    )
    .await?;
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/ip-addresses/{ip}"),
        json!({"description": "hidden label"}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["assigned_object"]["object_id"], json!(interface));
    assert_eq!(body["assigned_object"]["object_type"], "dcim.interface");
    assert_eq!(body["assigned_object"]["label"], Value::Null);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ip_waiting_writer_rechecks_a_revoked_token() -> TestResult {
    let harness = isolated_app::harness("pip368_ip_write", 8).await?;
    let ip = seed_ip(&harness, "active", None, None).await?;
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/user/settings/api-tokens",
        json!({
            "name": format!("pip368-ips-{}", unique_suffix()),
            "scopes": [{
                "action": "update",
                "resource_type": "inventory",
                "resource_pattern": format!("inventory:{ip}"),
            }],
        }),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "API token creation status");
    let token = body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let token_id = Uuid::parse_str(token.split('_').nth(1).ok_or("token id")?)?;

    let mut holder = harness.state.db_pool.begin().await?;
    sqlx::query("SELECT id FROM ipam_ipaddress WHERE id=$1 FOR UPDATE")
        .bind(ip)
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let payload = json!({"description": "waiting"}).to_string();
    let request = Request::builder()
        .method("PUT")
        .uri(format!("/api/v1/inventory/ip-addresses/{ip}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(payload))?;
    let app: Router = harness.app.clone();
    let writer = tokio::spawn(async move { app.oneshot(request).await });
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity a \
                 WHERE a.datname = current_database() AND a.wait_event_type = 'Lock' \
                   AND $1 = ANY(pg_blocking_pids(a.pid)))",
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
    assert_eq!(ip_description(&harness, ip).await?, "");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
