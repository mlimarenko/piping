//! PIP-637: an object-scoped RBAC grant must not become collection authority.
//!
//! `evaluate_policies_with_metadata(..., None)` is a collection-wide check. An
//! `UPDATE inventory:<A>` grant is a capability on A, not authority over the
//! inventory collection, so a route that names no object must refuse it rather
//! than mutate B (single or bulk).
//!
//! The device update/bulk routes currently perform that collection-wide check.
//! This test pins both halves of the fix: they deny a scoped-only principal and
//! leave the database untouched, and an unscoped admin policy still succeeds.
//! The same principal is also refused for its own device while the route does
//! not name the object — the explicit compatibility boundary of the central fix
//! (fail closed instead of guessing an object).

mod common;

#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, request, seed_device, unique_suffix};
use serde_json::{Value, json};
use uuid::Uuid;

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type TestResult = Result<(), BoxError>;

const DEVICES: &str = "/api/v1/inventory/devices";

async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    payload: Option<Value>,
    cookie: &str,
) -> Result<(StatusCode, Value), BoxError> {
    let payload = payload.map(|value| value.to_string());
    let (status, bytes) = request(app, method, path, payload.as_deref(), Some(cookie)).await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, value))
}

async fn device_name(pool: &sqlx::PgPool, id: Uuid) -> Result<String, BoxError> {
    Ok(
        sqlx::query_scalar("SELECT name FROM dcim_device WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

async fn device_count_named(pool: &sqlx::PgPool, name: &str) -> Result<i64, BoxError> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM dcim_device WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

async fn device_refs(pool: &sqlx::PgPool, id: Uuid) -> Result<(Uuid, Uuid, Uuid), BoxError> {
    Ok(
        sqlx::query_as("SELECT site_id, role_id, device_type_id FROM dcim_device WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

fn device_payload(name: &str, refs: (Uuid, Uuid, Uuid)) -> Value {
    let (site_id, role_id, device_type_id) = refs;
    json!({
        "name": name,
        "site_id": site_id,
        "role_id": role_id,
        "device_type_id": device_type_id,
    })
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn object_scoped_grant_cannot_authorize_inventory_collection_mutations() -> TestResult {
    let harness = isolated_app::harness("pip637_scope", 5).await?;
    let pool = harness.state.db_pool.clone();
    let app = harness.app.clone();
    let admin = harness.cookie.clone();

    let (device_a, name_a) = seed_device(&pool, "pip637-a").await?;
    let (device_b, name_b) = seed_device(&pool, "pip637-b").await?;
    let refs_a = device_refs(&pool, device_a).await?;
    let refs_b = device_refs(&pool, device_b).await?;

    // Scoped-only principal: UPDATE and CREATE are granted exactly on device A.
    let role = Uuid::now_v7();
    let user = Uuid::now_v7();
    let username = format!("pip637-scoped-{}", unique_suffix());
    sqlx::query("INSERT INTO rbac_role (id, name, description) VALUES ($1, $2, NULL)")
        .bind(role)
        .bind(&username)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) \
         VALUES ($1, $2, $3, 'active', 'local')",
    )
    .bind(user)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at) \
         SELECT $1, c.password_hash, now() FROM auth_user_credential c \
         JOIN identity_user u ON u.id = c.user_id WHERE u.username = $2",
    )
    .bind(user)
    .bind(TEST_ADMIN_USERNAME)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO rbac_role_assignment (id, user_id, group_id, role_id) \
         VALUES ($1, $2, NULL, $3)",
    )
    .bind(Uuid::now_v7())
    .bind(user)
    .bind(role)
    .execute(&pool)
    .await?;

    for action in ["UPDATE", "CREATE"] {
        let (status, body) = call(
            &app,
            "POST",
            "/api/v1/admin/access-control/policies",
            Some(json!({
                "name": format!("pip637-{}-{}", action.to_lowercase(), unique_suffix()),
                "description": null,
                "effect": "allow",
                "actions": [action],
                "resource_types": ["INVENTORY"],
                "constraints": null,
                "subjects": [format!("role:{role}")],
                "resources": [format!("inventory:{device_a}")],
                "enabled": true,
            })),
            &admin,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let scoped = common::login_and_get_cookie(&app, &username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("scoped login")?;

    // 1. Single mutation of a different object: the reported escalation.
    let target_b = format!("pip637-taken-{}", unique_suffix());
    let (status, body) = call(
        &app,
        "PUT",
        &format!("{DEVICES}/{device_b}"),
        Some(device_payload(&target_b, refs_b)),
        &scoped,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "UPDATE on device A must not authorize device B: {body}"
    );
    assert_eq!(device_name(&pool, device_b).await?, name_b);
    assert_eq!(device_count_named(&pool, &target_b).await?, 0);

    // 2. Same object through a route that names no object: refused, not
    //    promoted. This is the compatibility boundary of the central fix.
    let target_a = format!("pip637-self-{}", unique_suffix());
    let (status, body) = call(
        &app,
        "PUT",
        &format!("{DEVICES}/{device_a}"),
        Some(device_payload(&target_a, refs_a)),
        &scoped,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a collection-wide route must refuse an object-scoped grant rather than guess the object: {body}"
    );
    assert_eq!(device_name(&pool, device_a).await?, name_a);
    assert_eq!(device_count_named(&pool, &target_a).await?, 0);

    // 3. Bulk create: a scoped CREATE must not authorize collection creation.
    let bulk_name = format!("pip637-bulk-{}", unique_suffix());
    let (status, body) = call(
        &app,
        "POST",
        &format!("{DEVICES}/bulk"),
        Some(json!({
            "items": [device_payload(&bulk_name, refs_a)],
        })),
        &scoped,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "scoped CREATE must not authorize bulk creation: {body}"
    );
    assert_eq!(device_count_named(&pool, &bulk_name).await?, 0);

    // 4. Global admin policy still works: the fix must not break unscoped grants.
    let admin_target = format!("pip637-admin-{}", unique_suffix());
    let (status, body) = call(
        &app,
        "PUT",
        &format!("{DEVICES}/{device_b}"),
        Some(device_payload(&admin_target, refs_b)),
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(device_name(&pool, device_b).await?, admin_target);

    let admin_bulk_name = format!("pip637-admin-bulk-{}", unique_suffix());
    let (status, body) = call(
        &app,
        "POST",
        &format!("{DEVICES}/bulk"),
        Some(json!({
            "items": [device_payload(&admin_bulk_name, refs_a)],
        })),
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["created"].as_array().map(|items| items.len()),
        Some(1),
        "{body}"
    );
    assert_eq!(device_count_named(&pool, &admin_bulk_name).await?, 1);

    isolated_app::shutdown(harness).await
}
