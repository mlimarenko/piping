mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::body::Body;
use axum::http::Request;
use axum::http::StatusCode;
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, login_and_get_cookie, request, unique_suffix,
};
use serde_json::{Value, json};
use std::time::Duration;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn call(
    harness: &isolated_app::Harness,
    cookie: &str,
    method: &str,
    path: &str,
    payload: Option<Value>,
) -> TestResult<(StatusCode, Value)> {
    let payload = payload.map(|payload| payload.to_string());
    let (status, bytes) =
        request(&harness.app, method, path, payload.as_deref(), Some(cookie)).await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, value))
}

async fn restricted_user(harness: &isolated_app::Harness) -> TestResult<(Uuid, String)> {
    let id = Uuid::now_v7();
    let username = format!("tenant-reader-{}", unique_suffix());
    sqlx::query("INSERT INTO identity_user (id,username,email,status,auth_source) VALUES ($1,$2,$3,'active','local')")
        .bind(id).bind(&username).bind(format!("{username}@test.local"))
        .execute(&harness.state.db_pool).await?;
    sqlx::query("INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2")
        .bind(id).bind(TEST_ADMIN_USERNAME).execute(&harness.state.db_pool).await?;
    let cookie = login_and_get_cookie(&harness.app, &username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("restricted user login")?;
    Ok((id, cookie))
}

async fn policy(
    harness: &isolated_app::Harness,
    user: Uuid,
    effect: &str,
    actions: Value,
    resources: Value,
) -> TestResult {
    let (status, body) = call(
        harness,
        &harness.cookie,
        "POST",
        "/api/v1/admin/access-control/policies",
        Some(json!({
            "name": format!("tenant-policy-{}", unique_suffix()), "effect": effect,
            "actions": actions, "resources": resources, "resource_types": ["INVENTORY"],
            "subjects": [format!("user:{user}")], "enabled": true, "constraints": null,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

async fn tag(harness: &isolated_app::Harness) -> TestResult<String> {
    let suffix = unique_suffix();
    let (status, body) = call(
        harness, &harness.cookie, "POST", "/api/v1/inventory/tags",
        Some(json!({"name": format!("local-tag-{suffix}"), "slug": format!("local-tag-{suffix}"), "color": "123abc"})),
    ).await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    Ok(body["id"].as_str().ok_or("tag id")?.to_owned())
}

async fn group(harness: &isolated_app::Harness, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO tenancy_tenantgroup (id,custom_field_data,name,slug,description,lft,rght,tree_id,level,comments,parent_id) VALUES ($1,'{}',$2,$2,'',0,0,0,0,'',NULL)")
        .bind(id).bind(name).execute(&harness.state.db_pool).await?;
    Ok(id)
}

async fn tenant(
    harness: &isolated_app::Harness,
    name: &str,
    group: Option<Uuid>,
) -> TestResult<Uuid> {
    let (status, body) = call(
        harness,
        &harness.cookie,
        "POST",
        "/api/v1/inventory/tenants",
        Some(json!({"name": name, "group_id": group})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    Ok(serde_json::from_value(body["id"].clone())?)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn tenant_scopes_filter_totals_empty_pages_detail_and_parent_labels() -> TestResult {
    let harness = isolated_app::harness("pip368_tenant_reads", 8).await?;
    let suffix = unique_suffix();
    let group_name = format!("hidden-parent-{suffix}");
    let parent = group(&harness, &group_name).await?;
    let allowed = tenant(&harness, &format!("tenant-{suffix}-allowed"), Some(parent)).await?;
    let hidden = tenant(&harness, &format!("tenant-{suffix}-hidden"), Some(parent)).await?;
    let (user, cookie) = restricted_user(&harness).await?;
    policy(
        &harness,
        user,
        "allow",
        json!(["READ"]),
        json!([format!("inventory:{allowed}")]),
    )
    .await?;
    for offset in [0, 1] {
        let (status, body) = call(
            &harness, &cookie, "GET",
            &format!("/api/v1/inventory/tenants?search=tenant-{suffix}&limit=1&offset={offset}&sort=tenant_group"),
            None,
        ).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 1, "{body}");
        let items = body["items"].as_array().ok_or("items")?;
        assert_eq!(items.len(), usize::from(offset == 0));
        assert!(!body.to_string().contains(&group_name));
        if offset == 0 {
            assert_eq!(items[0]["id"], json!(allowed));
            assert!(items[0]["group_name"].is_null());
        }
    }
    let (status, _) = call(
        &harness,
        &cookie,
        "GET",
        &format!("/api/v1/inventory/tenants/{hidden}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = call(
        &harness,
        &cookie,
        "GET",
        &format!("/api/v1/inventory/tenants/{allowed}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    policy(
        &harness,
        user,
        "allow",
        json!(["READ"]),
        json!([format!("inventory:{parent}")]),
    )
    .await?;
    let (status, body) = call(
        &harness,
        &cookie,
        "GET",
        &format!("/api/v1/inventory/tenants?search=tenant-{suffix}&sort=tenant_group"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["group_name"], group_name);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn tenant_writers_check_resource_grants_and_only_changed_group_refs() -> TestResult {
    let harness = isolated_app::harness("pip368_tenant_writes", 8).await?;
    let suffix = unique_suffix();
    let old_group = group(&harness, &format!("old-group-{suffix}")).await?;
    let new_group = group(&harness, &format!("new-group-{suffix}")).await?;
    let allowed = tenant(
        &harness,
        &format!("tenant-{suffix}-allowed"),
        Some(old_group),
    )
    .await?;
    let tag_id = tag(&harness).await?;
    sqlx::query("UPDATE tenancy_tenant SET tags=$2 WHERE id=$1")
        .bind(allowed)
        .bind(vec![tag_id.clone()])
        .execute(&harness.state.db_pool)
        .await?;
    let hidden_name = format!("tenant-{suffix}-hidden");
    let hidden = tenant(&harness, &hidden_name, None).await?;
    let (user, cookie) = restricted_user(&harness).await?;
    policy(
        &harness,
        user,
        "allow",
        json!(["UPDATE", "DELETE"]),
        json!([format!("inventory:{allowed}")]),
    )
    .await?;
    let allowed_path = format!("/api/v1/inventory/tenants/{allowed}");
    let updated = format!("tenant-{suffix}-metadata");
    let (status, body) = call(
        &harness,
        &cookie,
        "PUT",
        &allowed_path,
        Some(json!({"name": updated, "group_id": old_group})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        &harness,
        &cookie,
        "PUT",
        &allowed_path,
        Some(json!({"name": "refused", "group_id": new_group})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let stored: (String, Option<Uuid>, Vec<String>) =
        sqlx::query_as("SELECT name,group_id,tags FROM tenancy_tenant WHERE id=$1")
            .bind(allowed)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(stored, (updated.clone(), Some(old_group), vec![tag_id]));
    for method in ["PUT", "DELETE"] {
        let (status, body) = call(
            &harness,
            &cookie,
            method,
            &format!("/api/v1/inventory/tenants/{hidden}"),
            Some(json!({"name": "refused"})),
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    let name: String = sqlx::query_scalar("SELECT name FROM tenancy_tenant WHERE id=$1")
        .bind(hidden)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(name, hidden_name);
    policy(
        &harness,
        user,
        "allow",
        json!(["READ"]),
        json!([format!("inventory:{new_group}")]),
    )
    .await?;
    let (status, body) = call(
        &harness,
        &cookie,
        "PUT",
        &allowed_path,
        Some(json!({"name": updated, "group_id": new_group})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(&harness, &cookie, "DELETE", &allowed_path, None).await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn tenant_bulk_create_refusal_is_per_item_and_keeps_no_partial_row() -> TestResult {
    let harness = isolated_app::harness("pip368_tenant_bulk", 8).await?;
    let suffix = unique_suffix();
    let hidden_group = group(&harness, &format!("bulk-group-{suffix}")).await?;
    let (user, cookie) = restricted_user(&harness).await?;
    policy(
        &harness,
        user,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
    )
    .await?;
    let rejected = format!("tenant-bulk-rejected-{suffix}");
    let accepted = format!("tenant-bulk-accepted-{suffix}");
    let (status, body) = call(
        &harness,
        &cookie,
        "POST",
        "/api/v1/inventory/tenants/bulk",
        Some(json!({"items": [
            {"name": rejected, "group_id": hidden_group},
            {"name": accepted},
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"].as_array().ok_or("created")?.len(), 1);
    assert_eq!(body["errors"].as_array().ok_or("errors")?.len(), 1);
    let rejected_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM tenancy_tenant WHERE name=$1")
            .bind(rejected)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(rejected_count, 0);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn tenant_group_scope_filters_pages_and_controls_parent_moves() -> TestResult {
    let harness = isolated_app::harness("pip368_tenant_group_scope", 8).await?;
    let suffix = unique_suffix();
    let parent = group(&harness, &format!("group-{suffix}-parent")).await?;
    let next_parent = group(&harness, &format!("group-{suffix}-next")).await?;
    let (status, body) = call(
        &harness,
        &harness.cookie,
        "POST",
        "/api/v1/inventory/tenant_groups",
        Some(json!({"name": format!("group-{suffix}-child"), "parent_id": parent})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let child: Uuid = serde_json::from_value(body["id"].clone())?;
    let tag_id = tag(&harness).await?;
    sqlx::query("UPDATE tenancy_tenantgroup SET tags=$2 WHERE id=$1")
        .bind(child)
        .bind(vec![tag_id.clone()])
        .execute(&harness.state.db_pool)
        .await?;
    let (user, cookie) = restricted_user(&harness).await?;
    policy(
        &harness,
        user,
        "allow",
        json!(["READ", "UPDATE", "DELETE"]),
        json!([format!("inventory:{child}")]),
    )
    .await?;
    for offset in [0, 1] {
        let (status, body) = call(
            &harness,
            &cookie,
            "GET",
            &format!(
                "/api/v1/inventory/tenant_groups?search=group-{suffix}&limit=1&offset={offset}"
            ),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 1);
        assert_eq!(
            body["items"].as_array().ok_or("items")?.len(),
            usize::from(offset == 0)
        );
    }
    let (status, body) = call(
        &harness,
        &cookie,
        "GET",
        "/api/v1/inventory/tenant_groups?search=no-matching-group",
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 0);
    let (status, _) = call(
        &harness,
        &cookie,
        "GET",
        &format!("/api/v1/inventory/tenant_groups/{parent}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let path = format!("/api/v1/inventory/tenant_groups/{child}");
    let (status, body) = call(
        &harness,
        &cookie,
        "PUT",
        &path,
        Some(json!({"name": "group-metadata", "parent_id": parent})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        &harness,
        &cookie,
        "PUT",
        &path,
        Some(json!({"name": "refused", "parent_id": next_parent})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let stored: (String, Option<Uuid>, Vec<String>) =
        sqlx::query_as("SELECT name,parent_id,tags FROM tenancy_tenantgroup WHERE id=$1")
            .bind(child)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(
        stored,
        ("group-metadata".into(), Some(parent), vec![tag_id])
    );
    policy(
        &harness,
        user,
        "allow",
        json!(["READ"]),
        json!([format!("inventory:{next_parent}")]),
    )
    .await?;
    let (status, body) = call(
        &harness,
        &cookie,
        "PUT",
        &path,
        Some(json!({"name": "group-moved", "parent_id": next_parent})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(&harness, &cookie, "DELETE", &path, None).await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn tenant_group_bulk_parent_refusal_does_not_create_a_row() -> TestResult {
    let harness = isolated_app::harness("pip368_tenant_group_bulk", 8).await?;
    let suffix = unique_suffix();
    let hidden_parent = group(&harness, &format!("parent-{suffix}")).await?;
    let (user, cookie) = restricted_user(&harness).await?;
    policy(
        &harness,
        user,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
    )
    .await?;
    let rejected = format!("group-rejected-{suffix}");
    let (status, body) = call(
        &harness,
        &cookie,
        "POST",
        "/api/v1/inventory/tenant_groups/bulk",
        Some(json!({"items": [
            {"name": rejected, "parent_id": hidden_parent},
            {"name": format!("group-accepted-{suffix}")},
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"].as_array().ok_or("created")?.len(), 1);
    assert_eq!(body["errors"].as_array().ok_or("errors")?.len(), 1);
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tenancy_tenantgroup WHERE name=$1")
        .bind(rejected)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(count, 0);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn tenancy_writes_wait_for_tag_catalog_without_holding_hardware_graph() -> TestResult {
    let harness = isolated_app::harness("pip368_tenancy_lock_order", 8).await?;
    let suffix = unique_suffix();
    let tenant_id = tenant(&harness, &format!("tenant-lock-{suffix}"), None).await?;
    let group_id = group(&harness, &format!("group-lock-{suffix}")).await?;
    for (path, name) in [
        (
            format!("/api/v1/inventory/tenants/{tenant_id}"),
            "tenant-lock-updated",
        ),
        (
            format!("/api/v1/inventory/tenant_groups/{group_id}"),
            "group-lock-updated",
        ),
    ] {
        let mut holder = harness.state.db_pool.begin().await?;
        piping_inventory_domain::inventory::infrastructure::persistence::repositories::extras::tag_repository::lock_tag_catalog_for_definition(&mut holder).await?;
        let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *holder)
            .await?;
        let request = Request::builder()
            .method("PUT")
            .uri(path)
            .header("content-type", "application/json")
            .header("cookie", &harness.cookie)
            .body(Body::from(json!({"name": name}).to_string()))?;
        let app = harness.app.clone();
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
        sqlx::query("SET LOCAL lock_timeout = '5s'")
            .execute(&mut *holder)
            .await?;
        // A mixed tag/hardware import takes these locks in this order. A native
        // writer waiting for this catalog must not already own the graph.
        sqlx::query("SELECT dcim_acquire_hardware_graph()")
            .execute(&mut *holder)
            .await?;
        holder.commit().await?;
        let response = tokio::time::timeout(Duration::from_secs(20), writer).await???;
        assert_eq!(response.status(), StatusCode::OK);
    }
    isolated_app::shutdown(harness).await?;
    Ok(())
}
