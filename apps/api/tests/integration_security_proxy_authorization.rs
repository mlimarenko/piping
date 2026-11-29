mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::http::StatusCode;
use common::{request, seed_device, unique_suffix};
use isolated_app::{harness, shutdown};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn proxy_destinations_and_routing_require_secret_authority() -> TestResult {
    let h = harness("pip637_proxy", 4).await?;
    let result: TestResult = async {
        let suffix = unique_suffix();
        let node_body = json!({
            "name": format!("security-proxy-{suffix}"),
            "slug": format!("security-proxy-{suffix}"),
            "base_url": "https://original-proxy.invalid",
            "enabled": true
        });
        let (status, body) = request(
            &h.app,
            "POST",
            "/api/v1/admin/proxy-nodes",
            Some(&node_body.to_string()),
            Some(&h.cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        let response: Value = serde_json::from_slice(&body)?;
        let node_id = Uuid::parse_str(response["node"]["id"].as_str().ok_or("node id")?)?;
        let (target_id, _) = seed_device(&h.state.db_pool, "proxy-authority").await?;
        let policy_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO rbac_policy \
             (id, name, effect, actions, resource_types, subjects, resources, enabled) \
             VALUES ($1, $2, 'deny', '[\"SECRET\"]', '[\"SECRET_VARIABLE\"]', \
             '[\"user:00000000-0000-7000-8000-000000000001\"]', '[]', true)",
        )
        .bind(policy_id)
        .bind(format!("proxy-no-secret-{suffix}"))
        .execute(&h.state.db_pool)
        .await?;
        let mut redis = h.state.redis.clone();
        let _: i64 = redis::cmd("INCR")
            .arg("access_control:policies:version")
            .query_async(&mut redis)
            .await?;

        let node_path = format!("/api/v1/admin/proxy-nodes/{node_id}");
        let target_path = format!("/api/v1/inventory/targets/{target_id}/proxy-assignment");
        let mut redirected = node_body.clone();
        redirected["base_url"] = json!("https://replacement-proxy.invalid");
        let requests = [
            (
                "POST",
                "/api/v1/admin/proxy-nodes".to_string(),
                Some(node_body),
            ),
            ("PUT", node_path.clone(), Some(redirected.clone())),
            ("DELETE", node_path.clone(), None),
            ("POST", format!("{node_path}/rotate-secret"), None),
            (
                "POST",
                "/api/v1/admin/proxy-node-assignments".to_string(),
                Some(json!({"proxy_node_id":node_id,"scope_type":"global"})),
            ),
            (
                "PUT",
                format!("/api/v1/admin/proxy-node-assignments/{}", Uuid::now_v7()),
                Some(json!({"proxy_node_id":node_id})),
            ),
            (
                "DELETE",
                format!("/api/v1/admin/proxy-node-assignments/{}", Uuid::now_v7()),
                None,
            ),
            (
                "PUT",
                target_path.clone(),
                Some(json!({"proxy_node_id":node_id})),
            ),
            ("DELETE", target_path.clone(), None),
        ];
        for (method, uri, payload) in requests {
            let body = payload.map(|value| value.to_string());
            let (status, _) =
                request(&h.app, method, &uri, body.as_deref(), Some(&h.cookie)).await?;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        }
        let stored_url: String =
            sqlx::query_scalar("SELECT base_url FROM connections_proxy_node WHERE id = $1")
                .bind(node_id)
                .fetch_one(&h.state.db_pool)
                .await?;
        assert_eq!(stored_url, "https://original-proxy.invalid");

        sqlx::query("DELETE FROM rbac_policy WHERE id = $1")
            .bind(policy_id)
            .execute(&h.state.db_pool)
            .await?;
        let _: i64 = redis::cmd("INCR")
            .arg("access_control:policies:version")
            .query_async(&mut redis)
            .await?;
        let (status, _) = request(
            &h.app,
            "PUT",
            &node_path,
            Some(&redirected.to_string()),
            Some(&h.cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = request(
            &h.app,
            "PUT",
            &target_path,
            Some(&json!({"proxy_node_id":node_id}).to_string()),
            Some(&h.cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        Ok(())
    }
    .await;
    shutdown(h).await?;
    result
}
