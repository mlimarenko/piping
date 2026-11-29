mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::http::StatusCode;
use common::{TEST_ADMIN_USERNAME, request, unique_suffix};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn call(
    harness: &isolated_app::Harness,
    method: &str,
    path: &str,
    payload: Value,
) -> TestResult<(StatusCode, Value)> {
    let payload = payload.to_string();
    let (status, bytes) = request(
        &harness.app,
        method,
        path,
        Some(&payload),
        Some(&harness.cookie),
    )
    .await?;
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, body))
}

async fn admin_id(harness: &isolated_app::Harness) -> TestResult<Uuid> {
    Ok(
        sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
            .bind(TEST_ADMIN_USERNAME)
            .fetch_one(&harness.state.db_pool)
            .await?,
    )
}

async fn deny(harness: &isolated_app::Harness, actions: Value, resources: Value) -> TestResult {
    let (status, body) = call(
        harness,
        "POST",
        "/api/v1/admin/access-control/policies",
        json!({
            "name": format!("prefix-deny-{}", unique_suffix()),
            "effect": "deny", "actions": actions, "resource_types": ["INVENTORY"],
            "resources": resources, "constraints": null,
            "subjects": [format!("user:{}", admin_id(harness).await?)], "enabled": true,
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

async fn tenant(harness: &isolated_app::Harness) -> TestResult<Uuid> {
    let name = format!("prefix-tenant-{}", unique_suffix());
    let (status, body) = call(
        harness,
        "POST",
        "/api/v1/inventory/tenants",
        json!({"name": name, "slug": name}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    Ok(serde_json::from_value(body["id"].clone())?)
}

async fn prefix(
    harness: &isolated_app::Harness,
    cidr: &str,
    tenant: Option<Uuid>,
) -> TestResult<Uuid> {
    let (status, body) = call(
        harness,
        "POST",
        "/api/v1/inventory/prefixes",
        json!({"prefix": cidr, "tenant_id": tenant, "description": "original"}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    Ok(serde_json::from_value(body["id"].clone())?)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn prefix_resource_denies_apply_to_update_delete_and_changed_references() -> TestResult {
    let harness = isolated_app::harness("pip368_prefix_mutations", 8).await?;
    let old_tenant = tenant(&harness).await?;
    let hidden_tenant = tenant(&harness).await?;
    let protected = prefix(&harness, "198.18.0.0/24", Some(old_tenant)).await?;
    let permitted = prefix(&harness, "198.18.1.0/24", Some(old_tenant)).await?;
    deny(
        &harness,
        json!(["UPDATE", "DELETE"]),
        json!([format!("inventory:{protected}")]),
    )
    .await?;
    deny(
        &harness,
        json!(["READ"]),
        json!([
            format!("inventory:{old_tenant}"),
            format!("inventory:{hidden_tenant}")
        ]),
    )
    .await?;
    let protected_path = format!("/api/v1/inventory/prefixes/{protected}");
    for method in ["PUT", "DELETE"] {
        let (status, body) = call(
            &harness,
            method,
            &protected_path,
            json!({"description": "forbidden"}),
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    let permitted_path = format!("/api/v1/inventory/prefixes/{permitted}");
    let (status, body) = call(
        &harness,
        "PUT",
        &permitted_path,
        json!({"description": "metadata-only"}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        &harness,
        "PUT",
        &permitted_path,
        json!({"tenant_id": hidden_tenant}),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let stored: (Option<Uuid>, String) =
        sqlx::query_as("SELECT tenant_id, description FROM ipam_prefix WHERE id = $1")
            .bind(permitted)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(stored, (Some(old_tenant), "metadata-only".into()));
    let (status, body) = call(
        &harness,
        "POST",
        "/api/v1/inventory/prefixes/bulk",
        json!({"items": [
            {"prefix": "198.18.2.0/24", "tenant_id": hidden_tenant},
            {"prefix": "198.18.3.0/24"},
        ]}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"].as_array().ok_or("created")?.len(), 1);
    assert_eq!(body["errors"].as_array().ok_or("errors")?.len(), 1);
    let rejected: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM ipam_prefix WHERE prefix = '198.18.2.0/24'::cidr")
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(rejected, 0);
    let (status, body) = call(&harness, "DELETE", &permitted_path, Value::Null).await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn prefix_mutation_checks_typed_preimage_and_postimage_before_commit() -> TestResult {
    let harness = isolated_app::harness("pip368_prefix_images", 8).await?;
    let original = tenant(&harness).await?;
    let blocked = tenant(&harness).await?;
    let from_allowed = prefix(&harness, "198.19.0.0/24", Some(original)).await?;
    let from_blocked = prefix(&harness, "198.19.1.0/24", Some(blocked)).await?;
    // Prefix mutation authoring is still ReadOnly until all writers are adopted.
    // This stored-policy fixture proves the transaction evaluator, not capability
    // advertisement by the public policy endpoint.
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, subjects, resources, enabled)
         VALUES ($1, $2, 'deny', $3, $4, $5, $6, $7, true)",
    )
    .bind(Uuid::now_v7()).bind(format!("prefix-images-{}", unique_suffix()))
    .bind(json!(["CREATE", "UPDATE", "DELETE"])).bind(json!(["INVENTORY"]))
    .bind(json!({"attributes": {"object_type": "ipam.prefix", "tenant_id": blocked}}))
    .bind(json!([format!("user:{}", admin_id(&harness).await?)]))
    .bind(json!(["inventory:*"])).execute(&harness.state.db_pool).await?;
    for (id, destination, expected) in [
        (from_allowed, blocked, original),
        (from_blocked, original, blocked),
    ] {
        let path = format!("/api/v1/inventory/prefixes/{id}");
        let (status, body) = call(
            &harness,
            "PUT",
            &path,
            json!({"tenant_id": destination, "description": "escape"}),
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let stored: (Option<Uuid>, String) =
            sqlx::query_as("SELECT tenant_id, description FROM ipam_prefix WHERE id = $1")
                .bind(id)
                .fetch_one(&harness.state.db_pool)
                .await?;
        assert_eq!(stored, (Some(expected), "original".into()));
    }
    let (status, body) = call(
        &harness,
        "POST",
        "/api/v1/inventory/prefixes",
        json!({"prefix": "198.19.2.0/24", "tenant_id": blocked}),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let stored: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM ipam_prefix WHERE prefix = '198.19.2.0/24'::cidr")
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(stored, 0);
    isolated_app::shutdown(harness).await?;
    Ok(())
}
