//! Operator websocket admission must enforce the caller's current target grant,
//! not just ownership followed by a delayed five-second revalidation.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::http::StatusCode;
use common::{request, seed_device, unique_suffix};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_tungstenite::tungstenite::{Error as WsError, client::IntoClientRequest};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn websocket_request(
    address: std::net::SocketAddr,
    session_id: Uuid,
    cookie: Option<&str>,
    token: Option<&str>,
) -> TestResult<tokio_tungstenite::tungstenite::http::Request<()>> {
    let mut request = format!("ws://{address}/api/v1/ws/ssh/{session_id}").into_client_request()?;
    if let Some(cookie) = cookie {
        request.headers_mut().insert("cookie", cookie.parse()?);
        request
            .headers_mut()
            .insert("origin", format!("http://{address}").parse()?);
    }
    if let Some(token) = token {
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {token}").parse()?);
    }
    Ok(request)
}

async fn require_denied(request: tokio_tungstenite::tungstenite::http::Request<()>) -> TestResult {
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        tokio_tungstenite::connect_async(request),
    )
    .await?;
    match result {
        Err(WsError::Http(response)) => assert_eq!(response.status(), StatusCode::FORBIDDEN),
        Ok((mut socket, _)) => {
            let _ = socket.close(None).await;
            return Err("an unauthorized operator received a websocket upgrade".into());
        }
        Err(_) => return Err("the request failed before its HTTP authorization response".into()),
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn owned_session_requires_connect_before_upgrade_for_cookie_and_pat() -> TestResult {
    let harness = isolated_app::harness_with("pip637_ws_admission", 12, |settings| {
        settings.server.cors_allowed_origins.clear();
    })
    .await?;
    let actor: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
        .bind(common::TEST_ADMIN_USERNAME)
        .fetch_one(&harness.state.db_pool)
        .await?;
    let (target_id, _) = seed_device(&harness.state.db_pool, "ws-admission").await?;
    let session_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO connections_session \
         (id, target_id, user_id, protocol, status, proxy_id, session_metadata) \
         VALUES ($1, $2, $3, 'ssh', 'active', $1, $4)",
    )
    .bind(session_id)
    .bind(target_id)
    .bind(actor)
    .bind(json!({"_runtime_generation": Uuid::now_v7()}))
    .execute(&harness.state.db_pool)
    .await?;

    let token_body = json!({
        "name": format!("ws-read-only-{}", unique_suffix()),
        "scopes": [{
            "action": "read",
            "resource_type": "connection_session",
            "resource_pattern": "*"
        }]
    })
    .to_string();
    let (status, body) = request(
        &harness.app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&token_body),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let token: Value = serde_json::from_slice(&body)?;
    let token = token["token_value"]
        .as_str()
        .ok_or("missing fixture token")?;

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let router = harness.app.clone();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
    });

    require_denied(websocket_request(address, session_id, None, Some(token))?).await?;
    let denial = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO rbac_policy \
         (id, name, effect, actions, resource_types, subjects, resources, enabled) \
         VALUES ($1, $2, 'deny', '[\"CONNECT\"]', '[\"CONNECTION_TARGET\"]', $3, $4, true)",
    )
    .bind(denial)
    .bind(format!("ws-connect-denied-{denial}"))
    .bind(json!([format!("user:{actor}")]))
    .bind(json!([format!("connection_target:{target_id}")]))
    .execute(&harness.state.db_pool)
    .await?;
    let mut redis = harness.state.redis.clone();
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    require_denied(websocket_request(
        address,
        session_id,
        Some(&harness.cookie),
        None,
    )?)
    .await?;
    let stored_status: String =
        sqlx::query_scalar("SELECT status::text FROM connections_session WHERE id = $1")
            .bind(session_id)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(
        stored_status, "active",
        "denied attempts cannot change the session"
    );

    sqlx::query("DELETE FROM rbac_policy WHERE id = $1")
        .bind(denial)
        .execute(&harness.state.db_pool)
        .await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    let (mut socket, response) = tokio::time::timeout(
        Duration::from_secs(5),
        tokio_tungstenite::connect_async(websocket_request(
            address,
            session_id,
            Some(&harness.cookie),
            None,
        )?),
    )
    .await??;
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    // No proxy node is configured: this test proves admission only and never
    // opens an infrastructure connection.
    let _ = socket.close(None).await;
    let _ = stop.send(());
    let result = tokio::time::timeout(Duration::from_secs(5), server).await?;
    result??;
    isolated_app::shutdown(harness).await
}
