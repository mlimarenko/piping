//! PIP-368 SiteGroup CRUD/bulk/read policy behavior.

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
    let username = format!("pip368-sitegroups-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) VALUES ($1,$2,$3,'active','local')",
    )
    .bind(user)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) \
         SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2",
    )
    .bind(user)
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    let role = Uuid::now_v7();
    sqlx::query("INSERT INTO rbac_role (id,name,description) VALUES ($1,$2,NULL)")
        .bind(role)
        .bind(format!("pip368-sitegroups-{role}"))
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO rbac_role_assignment (id,user_id,group_id,role_id) VALUES ($1,$2,NULL,$3)",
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
            "name": format!("pip368-sitegroups-{}", unique_suffix()),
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

async fn seed_group(
    harness: &isolated_app::Harness,
    name: &str,
    parent_id: Option<Uuid>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_sitegroup (id,custom_field_data,name,slug,description,lft,rght,tree_id,level,parent_id,comments) \
         VALUES ($1,'{}',$2,$2,'',0,0,0,0,$3,'')",
    )
    .bind(id)
    .bind(name)
    .bind(parent_id)
    .execute(&harness.state.db_pool)
    .await?;
    Ok(id)
}

async fn group_row(
    harness: &isolated_app::Harness,
    id: Uuid,
) -> TestResult<(String, Option<Uuid>, Vec<String>)> {
    Ok(
        sqlx::query_as("SELECT name, parent_id, tags FROM dcim_sitegroup WHERE id=$1")
            .bind(id)
            .fetch_one(&harness.state.db_pool)
            .await?,
    )
}

fn group_body(name: &str, parent: Option<Uuid>) -> Value {
    let mut body = json!({"name": name, "slug": name});
    if let Some(parent) = parent {
        body["parent_id"] = json!(parent);
    }
    body
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_group_read_visibility_filters_page_count_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_sitegroups", 8).await?;
    let visible = seed_group(&harness, &format!("visible-{}", unique_suffix()), None).await?;
    let hidden = seed_group(&harness, &format!("hidden-{}", unique_suffix()), None).await?;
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
        "/api/v1/inventory/site_groups?limit=1",
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], json!(1));
    assert_eq!(body["items"][0]["id"], json!(visible));
    let (status, body) = json_request(
        &harness,
        "GET",
        "/api/v1/inventory/site_groups?offset=100",
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], json!(1));
    assert_eq!(body["items"].as_array().ok_or("items")?.len(), 0);
    for (id, expected) in [(visible, StatusCode::OK), (hidden, StatusCode::NOT_FOUND)] {
        let (status, body) = json_request(
            &harness,
            "GET",
            &format!("/api/v1/inventory/site_groups/{id}"),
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
async fn site_group_update_delete_and_parent_move_require_current_authority() -> TestResult {
    let harness = isolated_app::harness("pip368_sitegroups", 8).await?;
    let parent = seed_group(&harness, &format!("parent-{}", unique_suffix()), None).await?;
    let other = seed_group(&harness, &format!("other-{}", unique_suffix()), None).await?;
    let group = seed_group(
        &harness,
        &format!("child-{}", unique_suffix()),
        Some(parent),
    )
    .await?;
    let denied = seed_group(&harness, &format!("denied-{}", unique_suffix()), None).await?;
    let session = seed_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        json!(["UPDATE", "DELETE"]),
        json!([format!("inventory:{group}")]),
    )
    .await?;

    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/site_groups/{denied}"),
        group_body("denied-rename", None),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = json_request(
        &harness,
        "DELETE",
        &format!("/api/v1/inventory/site_groups/{denied}"),
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Unchanged parent metadata needs no parent READ.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/site_groups/{group}"),
        group_body(&format!("child-meta-{}", unique_suffix()), Some(parent)),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/site_groups/{group}"),
        group_body(&format!("child-moved-{}", unique_suffix()), Some(other)),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (_, persisted_parent, _) = group_row(&harness, group).await?;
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
        &format!("/api/v1/inventory/site_groups/{group}"),
        group_body(&format!("child-moved-{}", unique_suffix()), Some(other)),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = json_request(
        &harness,
        "DELETE",
        &format!("/api/v1/inventory/site_groups/{group}"),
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
async fn site_group_bulk_denies_parent_and_preserves_real_tag() -> TestResult {
    let harness = isolated_app::harness("pip368_sitegroups", 8).await?;
    let parent = seed_group(&harness, &format!("bulk-parent-{}", unique_suffix()), None).await?;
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
        "/api/v1/inventory/site_groups/bulk",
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
    let denied_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dcim_sitegroup WHERE name=$1")
        .bind(&denied_name)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(denied_rows, 0);

    let suffix = unique_suffix();
    let (status, tag_body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/tags",
        json!({
            "name": format!("sitegroup-tag-{suffix}"),
            "slug": format!("sitegroup-tag-{suffix}"),
            "color": "123abc",
        }),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{tag_body}");
    let tag_id = tag_body["id"].as_str().ok_or("tag id")?.to_owned();
    let tagged = seed_group(&harness, &format!("tagged-{}", unique_suffix()), None).await?;
    sqlx::query(
        "UPDATE dcim_sitegroup SET tags=ARRAY[$2]::text[], custom_field_data='{\"fixture\":\"kept\"}'::jsonb,          external_id=4242, piping_synced_at='2024-01-01T00:00:00Z'::timestamptz WHERE id=$1",
    )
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
        &format!("/api/v1/inventory/site_groups/{tagged}"),
        group_body(&format!("tagged-meta-{}", unique_suffix()), None),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, _, tags) = group_row(&harness, tagged).await?;
    assert_eq!(tags, vec![tag_id.clone()]);
    assert_eq!(body["tags"], json!([tag_id]));
    assert_eq!(body["custom_fields"], json!({"fixture": "kept"}));
    assert_eq!(body["external_id"], 4242);
    let (custom_fields, external_id, piping_synced_at): (
        Value,
        Option<i64>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT custom_field_data, external_id, piping_synced_at FROM dcim_sitegroup WHERE id=$1",
    )
    .bind(tagged)
    .fetch_one(&harness.state.db_pool)
    .await?;
    assert_eq!(custom_fields, json!({"fixture": "kept"}));
    assert_eq!(external_id, Some(4242));
    assert!(piping_synced_at.is_some());
    assert_eq!(
        serde_json::from_value::<Option<chrono::DateTime<chrono::Utc>>>(
            body["piping_synced_at"].clone(),
        )?,
        piping_synced_at,
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}
