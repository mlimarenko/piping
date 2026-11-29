//! PIP-368 Region CRUD/bulk/read policy behavior.
//!
//! Each case is `#[ignore]`, needs an owned PostgreSQL and Redis fixture, and
//! assumes the documented backend suite command (`--test-threads=1`).

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::http::StatusCode;
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, login_and_get_cookie, request, unique_suffix,
};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Session {
    role: Uuid,
    cookie: String,
}

async fn seed_session(harness: &isolated_app::Harness) -> TestResult<Session> {
    let pool = &harness.state.db_pool;
    let user = Uuid::now_v7();
    let username = format!("pip368-regions-{}", unique_suffix());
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
        .bind(format!("pip368-regions-{role}"))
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
    Ok(Session { role, cookie })
}

async fn add_policy(
    harness: &isolated_app::Harness,
    role: Uuid,
    actions: Value,
    resources: Value,
) -> TestResult {
    let (status, body) = json_request(
        harness,
        "POST",
        "/api/v1/admin/access-control/policies",
        json!({
            "name": format!("pip368-regions-{}", unique_suffix()),
            "description": null,
            "effect": "allow",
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

async fn seed_region(
    harness: &isolated_app::Harness,
    name: &str,
    parent_id: Option<Uuid>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_region (id, custom_field_data, name, slug, description, lft, rght, \
         tree_id, level, parent_id, comments) \
         VALUES ($1, '{}', $2, $2, '', 0, 0, 0, 0, $3, '')",
    )
    .bind(id)
    .bind(name)
    .bind(parent_id)
    .execute(&harness.state.db_pool)
    .await?;
    Ok(id)
}

async fn region_row(
    harness: &isolated_app::Harness,
    id: Uuid,
) -> TestResult<(String, Option<Uuid>, Vec<String>)> {
    Ok(
        sqlx::query_as("SELECT name, parent_id, tags FROM dcim_region WHERE id=$1")
            .bind(id)
            .fetch_one(&harness.state.db_pool)
            .await?,
    )
}

fn region_body(name: &str, parent: Option<Uuid>) -> Value {
    let mut body = json!({"name": name, "slug": name});
    if let Some(parent) = parent {
        body["parent_id"] = json!(parent);
    }
    body
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn region_read_visibility_filters_page_count_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_regions", 8).await?;
    let visible = seed_region(&harness, &format!("visible-{}", unique_suffix()), None).await?;
    let hidden = seed_region(&harness, &format!("hidden-{}", unique_suffix()), None).await?;
    let session = seed_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        json!(["READ"]),
        json!([format!("inventory:{visible}")]),
    )
    .await?;

    let (status, body) = json_request(
        &harness,
        "GET",
        "/api/v1/inventory/regions?limit=1",
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], json!(1));
    assert_eq!(body["items"].as_array().ok_or("items")?.len(), 1);
    assert_eq!(body["items"][0]["id"], json!(visible));

    let (status, body) = json_request(
        &harness,
        "GET",
        "/api/v1/inventory/regions?offset=100",
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], json!(1));
    assert_eq!(body["items"].as_array().ok_or("items")?.len(), 0);

    let (status, body) = json_request(
        &harness,
        "GET",
        &format!("/api/v1/inventory/regions?search=hidden-"),
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], json!(0));

    for (id, expected) in [(visible, StatusCode::OK), (hidden, StatusCode::NOT_FOUND)] {
        let (status, body) = json_request(
            &harness,
            "GET",
            &format!("/api/v1/inventory/regions/{id}"),
            Value::Null,
            Some(&session.cookie),
        )
        .await?;
        assert_eq!(status, expected, "{body}");
    }
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn region_update_and_delete_authorize_the_persisted_object() -> TestResult {
    let harness = isolated_app::harness("pip368_regions", 8).await?;
    let allowed = seed_region(&harness, &format!("allowed-{}", unique_suffix()), None).await?;
    let denied = seed_region(&harness, &format!("denied-{}", unique_suffix()), None).await?;
    let session = seed_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        json!(["UPDATE", "DELETE"]),
        json!([format!("inventory:{allowed}")]),
    )
    .await?;

    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/regions/{denied}"),
        region_body("denied-rename", None),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (name, _, _) = region_row(&harness, denied).await?;
    assert!(!name.starts_with("denied-rename"));

    let (status, body) = json_request(
        &harness,
        "DELETE",
        &format!("/api/v1/inventory/regions/{denied}"),
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let allowed_name = format!("allowed-rename-{}", unique_suffix());
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/regions/{allowed}"),
        region_body(&allowed_name, None),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (name, _, _) = region_row(&harness, allowed).await?;
    assert_eq!(name, allowed_name);

    let (status, body) = json_request(
        &harness,
        "DELETE",
        &format!("/api/v1/inventory/regions/{allowed}"),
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
async fn region_parent_move_requires_current_parent_read() -> TestResult {
    let harness = isolated_app::harness("pip368_regions", 8).await?;
    let parent = seed_region(&harness, &format!("parent-{}", unique_suffix()), None).await?;
    let other = seed_region(&harness, &format!("other-{}", unique_suffix()), None).await?;
    let region = seed_region(
        &harness,
        &format!("child-{}", unique_suffix()),
        Some(parent),
    )
    .await?;
    let session = seed_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        json!(["UPDATE"]),
        json!([format!("inventory:{region}")]),
    )
    .await?;

    // Unchanged parent: metadata edit needs no parent READ.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/regions/{region}"),
        region_body(&format!("child-meta-{}", unique_suffix()), Some(parent)),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Moved to an unreadable parent: refused, parent unchanged.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/regions/{region}"),
        region_body(&format!("child-moved-{}", unique_suffix()), Some(other)),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (_, persisted_parent, _) = region_row(&harness, region).await?;
    assert_eq!(persisted_parent, Some(parent));

    add_policy(
        &harness,
        session.role,
        json!(["READ"]),
        json!([format!("inventory:{other}")]),
    )
    .await?;
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/regions/{region}"),
        region_body(&format!("child-moved-{}", unique_suffix()), Some(other)),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn region_bulk_denies_per_item_unreadable_parent_and_preserves_tags() -> TestResult {
    let harness = isolated_app::harness("pip368_regions", 8).await?;
    let parent = seed_region(&harness, &format!("bulk-parent-{}", unique_suffix()), None).await?;
    let session = seed_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        json!(["CREATE"]),
        json!(["inventory:*"]),
    )
    .await?;
    let ok_name = format!("bulk-ok-{}", unique_suffix());
    let denied_name = format!("bulk-denied-{}", unique_suffix());
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/regions/bulk",
        json!({"items": [
            {"name": ok_name, "slug": ok_name},
            {"name": denied_name, "slug": denied_name, "parent_id": parent},
        ]}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"].as_array().ok_or("created")?.len(), 1);
    assert_eq!(body["errors"][0]["index"], json!(2));
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dcim_region WHERE name=$1")
        .bind(&denied_name)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(count, 0);

    // The DTO has no tags field: a metadata update must not clear stored tags.
    let tag_suffix = unique_suffix();
    let (status, tag_body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/tags",
        json!({
            "name": format!("region-tag-{tag_suffix}"),
            "slug": format!("region-tag-{tag_suffix}"),
            "color": "123abc",
        }),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{tag_body}");
    let tag_id = tag_body["id"].as_str().ok_or("tag id")?.to_owned();
    let tagged = seed_region(&harness, &format!("tagged-{}", unique_suffix()), None).await?;
    sqlx::query("UPDATE dcim_region SET tags=ARRAY[$2]::text[] WHERE id=$1")
        .bind(tagged)
        .bind(&tag_id)
        .execute(&harness.state.db_pool)
        .await?;
    add_policy(
        &harness,
        session.role,
        json!(["UPDATE"]),
        json!([format!("inventory:{tagged}")]),
    )
    .await?;
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/regions/{tagged}"),
        region_body(&format!("tagged-meta-{}", unique_suffix()), None),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, _, tags) = region_row(&harness, tagged).await?;
    assert_eq!(tags, vec![tag_id]);
    isolated_app::shutdown(harness).await?;
    Ok(())
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn region_parent_label_is_hidden_in_sql_before_page_and_sort() -> TestResult {
    let harness = isolated_app::harness("pip368_regions", 8).await?;
    let visible_parent = seed_region(
        &harness,
        &format!("visible-parent-{}", unique_suffix()),
        None,
    )
    .await?;
    let hidden_parent = seed_region(
        &harness,
        &format!("hidden-parent-{}", unique_suffix()),
        None,
    )
    .await?;
    let visible_child = seed_region(
        &harness,
        &format!("parented-child-visible-{}", unique_suffix()),
        Some(visible_parent),
    )
    .await?;
    let hidden_child = seed_region(
        &harness,
        &format!("parented-child-hidden-{}", unique_suffix()),
        Some(hidden_parent),
    )
    .await?;
    let session = seed_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        json!(["READ"]),
        json!([
            format!("inventory:{visible_parent}"),
            format!("inventory:{visible_child}"),
            format!("inventory:{hidden_child}"),
        ]),
    )
    .await?;

    let (status, body) = json_request(
        &harness,
        "GET",
        "/api/v1/inventory/regions?search=parented-child-&sort=parent&order=asc",
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["items"].as_array().ok_or("items")?;
    assert_eq!(items.len(), 2);
    let visible = items
        .iter()
        .find(|item| item["id"] == json!(visible_child))
        .ok_or("visible child")?;
    let hidden = items
        .iter()
        .find(|item| item["id"] == json!(hidden_child))
        .ok_or("hidden child")?;
    assert!(visible["parent_name"].is_string());
    assert_eq!(hidden["parent_name"], Value::Null);
    assert!(!body.to_string().contains("hidden-parent-"));
    isolated_app::shutdown(harness).await?;
    Ok(())
}
