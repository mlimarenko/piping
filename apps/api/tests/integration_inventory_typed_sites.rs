mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, login_and_get_cookie, request};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn typed_site_read_filters_rows_and_totals_and_hides_detail() -> TestResult {
    let harness = isolated_app::harness("pip367_sites", 8).await?;
    let pool = &harness.state.db_pool;
    let visible = Uuid::now_v7();
    let hidden = Uuid::now_v7();
    for (id, status) in [(visible, "active"), (hidden, "planned")] {
        sqlx::query(
            "INSERT INTO dcim_site (id, custom_field_data, name, slug, status, facility, \
             description, physical_address, shipping_address, comments) \
             VALUES ($1, '{}', $2, $2, $3, '', '', '', '', '')",
        )
        .bind(id)
        .bind(format!("typed-site-{id}"))
        .bind(status)
        .execute(pool)
        .await?;
    }
    let user_id = Uuid::now_v7();
    let username = format!("typed-site-reader-{user_id}");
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
    sqlx::query(
        "INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources, constraints) \
         VALUES ($1, 'allow', '[\"READ\"]', '[\"INVENTORY\"]', $2, '[\"*\"]', $3)",
    )
    .bind(format!("typed-site-policy-{user_id}"))
    .bind(json!([format!("user:{user_id}")]))
    .bind(json!({"attributes": {"object_type": "dcim.site", "status": "active"}}))
    .execute(pool)
    .await?;
    let cookie = login_and_get_cookie(&harness.app, &username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("fixture login failed")?;
    let path = format!("/api/v1/inventory/sites?ids={visible},{hidden}&limit=1");
    let (status, body) = request(&harness.app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let page: Value = serde_json::from_slice(&body)?;
    assert_eq!(page["total"], json!(1));
    assert_eq!(page["items"].as_array().ok_or("items")?.len(), 1);
    assert_eq!(page["items"][0]["id"], json!(visible));
    for (id, expected) in [
        (visible, StatusCode::OK),
        (hidden, StatusCode::NOT_FOUND),
        (Uuid::now_v7(), StatusCode::NOT_FOUND),
    ] {
        let (status, body) = request(
            &harness.app,
            "GET",
            &format!("/api/v1/inventory/sites/{id}"),
            None,
            Some(&cookie),
        )
        .await?;
        assert_eq!(status, expected, "{}", String::from_utf8_lossy(&body));
    }
    isolated_app::shutdown(harness).await?;
    Ok(())
}
